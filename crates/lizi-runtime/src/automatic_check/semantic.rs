//! Conservative configuration and literal local-reference checks. No project code runs.
use super::{short_error, stable_read, Check, Status, MAX_SYNTAX_BYTES};
use anyhow::{ensure, Result};
use lizi_sandbox::{file_digest, WorkspaceSearchPolicy};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet},
    fs,
    io::ErrorKind,
    path::{Path, PathBuf},
};

const MAX_REFERENCES: usize = 256;
const MAX_RELATED_MANIFESTS: usize = 32;

fn is_tsconfig(path: &Path) -> bool {
    path.file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|name| {
            (name == "tsconfig.json" || name == "jsconfig.json")
                || ((name.starts_with("tsconfig.") || name.starts_with("jsconfig."))
                    && name.ends_with(".json"))
        })
}

fn is_package(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == "package.json")
}

fn is_cargo(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name == "Cargo.toml")
}

pub(super) fn is_json_config(path: &Path) -> bool {
    is_package(path) || is_tsconfig(path)
}

/// TypeScript accepts JSON comments and trailing commas. Replace those tokens
/// with spaces, preserving the parser's original line and column diagnostics.
fn jsonc(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut output = bytes.to_vec();
    let mut i = 0;
    let mut quoted = false;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if quoted => i += 1,
            b'"' => quoted = !quoted,
            b'/' if !quoted && bytes.get(i + 1) == Some(&b'/') => {
                while i < bytes.len() && !matches!(bytes[i], b'\r' | b'\n') {
                    output[i] = b' ';
                    i += 1;
                }
                continue;
            }
            b'/' if !quoted && bytes.get(i + 1) == Some(&b'*') => {
                output[i..i + 2].fill(b' ');
                i += 2;
                while i + 1 < bytes.len() && &bytes[i..i + 2] != b"*/" {
                    if !matches!(bytes[i], b'\r' | b'\n') {
                        output[i] = b' ';
                    }
                    i += 1;
                }
                ensure!(i + 1 < bytes.len(), "TypeScript 配置存在未闭合的块注释");
                output[i..i + 2].fill(b' ');
                i += 1;
            }
            _ => {}
        }
        i += 1;
    }
    quoted = false;
    i = 0;
    let mut previous_token = None;
    while i < output.len() {
        match output[i] {
            b'\\' if quoted => i += 1,
            b'"' => {
                quoted = !quoted;
                previous_token = Some(b'"');
            }
            b',' if !quoted => {
                let next = output[i + 1..]
                    .iter()
                    .find(|b| !b.is_ascii_whitespace())
                    .copied();
                if matches!(next, Some(b'}' | b']'))
                    && !matches!(previous_token, None | Some(b',' | b'{' | b'[' | b':'))
                {
                    output[i] = b' ';
                }
                previous_token = Some(b',');
            }
            token if !quoted && !token.is_ascii_whitespace() => previous_token = Some(token),
            _ => {}
        }
        i += 1;
    }
    Ok(output)
}

pub(super) fn parse_json(path: &Path, bytes: &[u8]) -> Result<Value> {
    let parsed = if is_tsconfig(path) {
        serde_json::from_slice(&jsonc(bytes)?)
    } else {
        serde_json::from_slice(bytes)
    };
    parsed.map_err(|error| {
        anyhow::anyhow!(
            "JSON 第 {} 行第 {} 列解析失败",
            error.line(),
            error.column()
        )
    })
}

fn strings(value: &Value) -> bool {
    value
        .as_array()
        .is_some_and(|items| items.iter().all(Value::is_string))
}

fn string_map(value: &Value) -> bool {
    value
        .as_object()
        .is_some_and(|items| items.values().all(Value::is_string))
}

pub(super) fn validate_json_config(path: &Path, value: &Value) -> Result<()> {
    if !is_json_config(path) {
        return Ok(());
    }
    ensure!(value.is_object(), "项目配置的根节点应为对象");
    if is_package(path) {
        for field in ["name", "version", "main", "types", "typings", "module"] {
            ensure!(
                value.get(field).is_none_or(Value::is_string),
                "package.json 的 {field} 应为字符串"
            );
        }
        for field in [
            "scripts",
            "dependencies",
            "devDependencies",
            "peerDependencies",
            "optionalDependencies",
        ] {
            ensure!(
                value.get(field).is_none_or(string_map),
                "package.json 的 {field} 应为字符串值的对象"
            );
        }
        ensure!(
            value
                .get("bin")
                .is_none_or(|v| v.is_string() || string_map(v)),
            "package.json 的 bin 应为字符串或字符串值的对象"
        );
        ensure!(
            value
                .get("workspaces")
                .is_none_or(|v| strings(v) || v.get("packages").is_some_and(strings)),
            "package.json 的 workspaces 应列出工作区路径"
        );
        ensure!(
            value.get("private").is_none_or(Value::is_boolean),
            "package.json 的 private 应为布尔值"
        );
    } else {
        for field in ["files", "include", "exclude"] {
            ensure!(
                value.get(field).is_none_or(strings),
                "TypeScript 配置的 {field} 应为字符串数组"
            );
        }
        ensure!(
            value.get("compilerOptions").is_none_or(Value::is_object),
            "TypeScript 配置的 compilerOptions 应为对象"
        );
        ensure!(
            value
                .get("extends")
                .is_none_or(|v| v.is_string() || strings(v)),
            "TypeScript 配置的 extends 应为字符串或字符串数组"
        );
        ensure!(
            value
                .get("references")
                .is_none_or(|v| v.as_array().is_some_and(|items| items
                    .iter()
                    .all(|item| item.get("path").is_some_and(Value::is_string)))),
            "TypeScript 配置的 references 应为含 path 字符串的对象数组"
        );
    }
    Ok(())
}

pub(super) fn validate_toml_config(path: &Path, table: &toml::Table) -> Result<()> {
    if !is_cargo(path) {
        return Ok(());
    }
    for field in [
        "package",
        "workspace",
        "lib",
        "dependencies",
        "dev-dependencies",
        "build-dependencies",
        "target",
    ] {
        ensure!(
            table.get(field).is_none_or(toml::Value::is_table),
            "Cargo.toml 的 {field} 应为表"
        );
    }
    if let Some(package) = table.get("package") {
        ensure!(
            package
                .get("name")
                .and_then(toml::Value::as_str)
                .is_some_and(|name| !name.is_empty()),
            "Cargo.toml 的 [package] 缺少有效 name"
        );
    }
    for field in ["bin", "test", "example", "bench"] {
        ensure!(
            table.get(field).is_none_or(|v| v
                .as_array()
                .is_some_and(|items| items.iter().all(toml::Value::is_table))),
            "Cargo.toml 的 {field} 应为目标表数组"
        );
    }
    Ok(())
}

#[derive(Clone, Copy)]
enum Target {
    File,
    Any,
    CargoManifest,
    PackageManifest,
    TsProject,
}

struct Reference {
    value: String,
    field: &'static str,
    target: Target,
    // JS package entrypoints and similar paths may be produced by a build.
    missing: Status,
}

impl Reference {
    fn required(value: &str, field: &'static str, target: Target) -> Self {
        Self {
            value: value.to_owned(),
            field,
            target,
            missing: Status::Failed,
        }
    }

    fn generated(value: &str, field: &'static str, target: Target) -> Self {
        Self {
            value: value.to_owned(),
            field,
            target,
            missing: Status::Incomplete,
        }
    }
}

fn json_references(path: &Path, value: &Value) -> Vec<Reference> {
    let mut refs = Vec::new();
    if is_tsconfig(path) {
        for file in value["files"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
        {
            refs.push(Reference::required(file, "TypeScript files", Target::File));
        }
        for reference in value["references"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|v| v["path"].as_str())
        {
            refs.push(Reference::required(
                reference,
                "TypeScript references.path",
                Target::TsProject,
            ));
        }
    } else if is_package(path) {
        for field in ["main", "types", "typings", "module"] {
            if let Some(file) = value[field].as_str() {
                refs.push(Reference::generated(file, field, Target::Any));
            }
        }
        for file in value["bin"].as_str().into_iter().chain(
            value["bin"]
                .as_object()
                .into_iter()
                .flat_map(|object| object.values().filter_map(Value::as_str)),
        ) {
            refs.push(Reference::generated(file, "package.json bin", Target::File));
        }
        let members = value["workspaces"]
            .as_array()
            .or_else(|| value["workspaces"]["packages"].as_array());
        for member in members.into_iter().flatten().filter_map(Value::as_str) {
            refs.push(Reference::required(
                member,
                "package.json workspaces",
                Target::PackageManifest,
            ));
        }
    }
    refs
}

fn cargo_references(table: &toml::Table) -> Vec<Reference> {
    let mut refs = Vec::new();
    if let Some(path) = table
        .get("package")
        .and_then(|v| v.get("build"))
        .and_then(toml::Value::as_str)
    {
        refs.push(Reference::required(
            path,
            "Cargo package.build",
            Target::File,
        ));
    }
    if let Some(path) = table
        .get("lib")
        .and_then(|v| v.get("path"))
        .and_then(toml::Value::as_str)
    {
        refs.push(Reference::required(path, "Cargo lib.path", Target::File));
    }
    for field in ["bin", "test", "example", "bench"] {
        for path in table
            .get(field)
            .and_then(toml::Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|v| v.get("path").and_then(toml::Value::as_str))
        {
            refs.push(Reference::required(path, "Cargo target.path", Target::File));
        }
    }
    if let Some(workspace) = table.get("workspace").and_then(toml::Value::as_table) {
        for field in ["members", "default-members"] {
            for path in workspace
                .get(field)
                .and_then(toml::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(toml::Value::as_str)
            {
                refs.push(Reference::required(
                    path,
                    "Cargo workspace member",
                    Target::CargoManifest,
                ));
            }
        }
    }
    let tables = std::iter::once(table)
        .chain(table.get("workspace").and_then(toml::Value::as_table))
        .chain(
            table
                .get("target")
                .and_then(toml::Value::as_table)
                .into_iter()
                .flat_map(|target| target.values().filter_map(toml::Value::as_table)),
        );
    for table in tables {
        for field in ["dependencies", "dev-dependencies", "build-dependencies"] {
            for path in table
                .get(field)
                .and_then(toml::Value::as_table)
                .into_iter()
                .flat_map(|deps| deps.values())
                .filter_map(|v| v.get("path").and_then(toml::Value::as_str))
            {
                refs.push(Reference::required(
                    path,
                    "Cargo dependency.path",
                    Target::CargoManifest,
                ));
            }
        }
    }
    refs
}

/// Only literal relative URL paths. Root-relative URLs, dynamic expressions,
/// external URLs and URL-encoded paths have deployment/decoding semantics.
fn local_url(value: &str) -> Option<&str> {
    let path = value.split(['?', '#']).next()?.trim();
    (!path.is_empty()
        && !path.starts_with(['/', '#', '~'])
        && !path.contains([':', '\\', '%', '{', '}', '$', '<', '>', '*', '&']))
    .then_some(path)
}

fn generated_path(path: &str) -> bool {
    path.split('/').any(|part| {
        matches!(
            part,
            "dist" | "build" | "out" | "target" | ".next" | "_site"
        )
    })
}

fn html_attributes(mut input: &str) -> BTreeMap<String, &str> {
    let mut attrs = BTreeMap::new();
    while !input.is_empty() {
        input = input.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '/');
        let end = input
            .find(|c: char| c.is_ascii_whitespace() || matches!(c, '=' | '/'))
            .unwrap_or(input.len());
        if end == 0 {
            break;
        }
        let name = input[..end].to_ascii_lowercase();
        input = input[end..].trim_start();
        let value = if let Some(body) = input.strip_prefix('=') {
            let body = body.trim_start();
            if let Some(quote @ ('"' | '\'')) = body.chars().next() {
                let Some(end) = body[1..].find(quote) else {
                    break;
                };
                input = &body[end + 2..];
                &body[1..end + 1]
            } else {
                let end = body.find(char::is_whitespace).unwrap_or(body.len());
                input = &body[end..];
                &body[..end]
            }
        } else {
            ""
        };
        attrs.entry(name).or_insert(value);
    }
    attrs
}

fn html_references(source: &str) -> Vec<Reference> {
    let mut refs = Vec::new();
    let mut has_base = false;
    if super::scan_html_tags(source, |tag, attrs| {
        let attrs = html_attributes(attrs);
        has_base |= tag == "base" && attrs.contains_key("href");
        let attribute = match tag {
            "script" | "img" => Some("src"),
            "link"
                if attrs.get("rel").is_some_and(|v| {
                    v.split_ascii_whitespace()
                        .any(|word| word.eq_ignore_ascii_case("stylesheet"))
                }) =>
            {
                Some("href")
            }
            _ => None,
        };
        if let Some(path) = attribute
            .and_then(|attribute| attrs.get(attribute))
            .and_then(|v| local_url(v))
        {
            // HTML entrypoints in web frameworks can reference generated assets.
            // Explicit file-relative URLs are stronger evidence than bare routes.
            let reference =
                if (path.starts_with("./") || path.starts_with("../")) && !generated_path(path) {
                    Reference::required(path, "HTML 本地资源", Target::File)
                } else {
                    Reference::generated(path, "HTML 本地资源", Target::File)
                };
            refs.push(reference);
        }
    })
    .is_err()
        || has_base
    {
        return Vec::new();
    }
    refs
}

fn markdown_references(source: &str) -> Vec<Reference> {
    let mut refs = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    let mut inline_ticks = 0;
    let mut comment = false;
    for line in source.lines() {
        let trimmed = line.trim_start();
        // Skip entire comment lines conservatively, including multiline comments.
        if comment || (fence.is_none() && line.contains("<!--")) {
            comment = !line.contains("-->");
            continue;
        }
        if let Some(marker @ ('`' | '~')) = trimmed.chars().next() {
            let width = trimmed.chars().take_while(|&c| c == marker).count();
            if width >= 3 && inline_ticks == 0 {
                if fence.is_some_and(|(m, w)| {
                    m == marker && width >= w && trimmed[width..].trim().is_empty()
                }) {
                    fence = None;
                } else if fence.is_none() {
                    fence = Some((marker, width));
                }
                continue;
            }
        }
        if fence.is_some()
            || line.starts_with("    ")
            || line.starts_with('\t')
            || trimmed.starts_with('>')
        {
            continue;
        }
        let bytes = line.as_bytes();
        let mut i = 0;
        let mut bracket = false;
        while i < bytes.len() {
            match bytes[i] {
                b'\\' => i += 1,
                b'`' => {
                    let count = bytes[i..].iter().take_while(|&&b| b == b'`').count();
                    if inline_ticks == 0 {
                        inline_ticks = count;
                    } else if inline_ticks == count {
                        inline_ticks = 0;
                    }
                    i += count;
                    continue;
                }
                b'[' if inline_ticks == 0 => bracket = true,
                b']' if inline_ticks == 0 && bracket && bytes.get(i + 1) == Some(&b'(') => {
                    bracket = false;
                    let tail = &line[i + 2..];
                    let path = if let Some(angle) = tail.strip_prefix('<') {
                        angle
                            .split_once('>')
                            .filter(|(_, rest)| rest.trim_start().starts_with(')'))
                            .map(|(path, _)| path)
                    } else {
                        tail.split_once(')').map(|(path, _)| path).filter(|path| {
                            !path.contains(char::is_whitespace) && !path.contains('(')
                        })
                    };
                    if let Some(path) = path.and_then(local_url) {
                        // Explicit relative destinations have well-defined local
                        // semantics. Site-relative/generated routes are excluded.
                        if (path.starts_with("./") || path.starts_with("../"))
                            && !generated_path(path)
                        {
                            refs.push(Reference::required(path, "Markdown 本地链接", Target::Any));
                        } else if Path::new(path)
                            .extension()
                            .and_then(|ext| ext.to_str())
                            .is_some_and(|ext| {
                                matches!(
                                    ext.to_ascii_lowercase().as_str(),
                                    "md" | "markdown"
                                        | "txt"
                                        | "pdf"
                                        | "docx"
                                        | "xlsx"
                                        | "pptx"
                                        | "png"
                                        | "jpg"
                                        | "jpeg"
                                        | "svg"
                                        | "webp"
                                )
                            })
                        {
                            refs.push(Reference::generated(path, "Markdown 本地链接", Target::Any));
                        }
                    }
                }
                _ => {}
            }
            i += 1;
        }
        if line.trim().is_empty() {
            inline_ticks = 0;
        }
    }
    refs
}

fn references(path: &Path, bytes: &[u8]) -> Vec<Reference> {
    let bytes = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes);
    if bytes.len() > MAX_SYNTAX_BYTES {
        return Vec::new();
    }
    if is_json_config(path) {
        return parse_json(path, bytes)
            .ok()
            .map(|value| json_references(path, &value))
            .unwrap_or_default();
    }
    let Ok(source) = std::str::from_utf8(bytes) else {
        return Vec::new();
    };
    if is_cargo(path) {
        return source
            .parse::<toml::Table>()
            .ok()
            .map(|table| cargo_references(&table))
            .unwrap_or_default();
    }
    match path
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("html" | "htm") => html_references(source),
        Some("md" | "markdown") => markdown_references(source),
        _ => Vec::new(),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Presence {
    File,
    Dir,
    Missing,
    Other,
}

#[derive(Debug, PartialEq, Eq)]
struct Observation {
    resolved: PathBuf,
    presence: Presence,
}

fn observe(search: &WorkspaceSearchPolicy, candidate: &Path) -> Result<Observation> {
    let resolved = search.resolve_path(candidate)?;
    let presence = match fs::symlink_metadata(&resolved) {
        Ok(meta) if super::regular(&meta) => Presence::File,
        Ok(meta) if meta.is_dir() && !meta.file_type().is_symlink() => Presence::Dir,
        Ok(_) => Presence::Other,
        Err(error) if error.kind() == ErrorKind::NotFound => Presence::Missing,
        Err(error) => return Err(error.into()),
    };
    Ok(Observation { resolved, presence })
}

#[derive(Default)]
pub(super) struct Evidence {
    observations: BTreeMap<PathBuf, Observation>,
    manifests: BTreeMap<PathBuf, String>,
    reference_count: usize,
}

impl Evidence {
    fn observe(&mut self, search: &WorkspaceSearchPolicy, path: &Path) -> Result<&Observation> {
        if !self.observations.contains_key(path) {
            let value = observe(search, path)?;
            self.observations.insert(path.to_path_buf(), value);
        }
        Ok(&self.observations[path])
    }

    fn check_reference(
        &mut self,
        search: &WorkspaceSearchPolicy,
        folder: &Path,
        reference: &Reference,
    ) -> Result<bool> {
        let candidate = folder.join(&reference.value);
        let observed = self.observe(search, &candidate)?;
        let present = match reference.target {
            Target::Any => matches!(observed.presence, Presence::File | Presence::Dir),
            Target::File => observed.presence == Presence::File,
            Target::CargoManifest => {
                self.observe(search, &candidate.join("Cargo.toml"))?
                    .presence
                    == Presence::File
            }
            Target::PackageManifest => {
                self.observe(search, &candidate.join("package.json"))?
                    .presence
                    == Presence::File
            }
            Target::TsProject => {
                observed.presence == Presence::File
                    || self
                        .observe(search, &candidate.join("tsconfig.json"))?
                        .presence
                        == Presence::File
            }
        };
        Ok(present)
    }

    fn matches_deleted(
        search: &WorkspaceSearchPolicy,
        folder: &Path,
        reference: &Reference,
        deleted: &BTreeSet<PathBuf>,
    ) -> bool {
        let candidate = folder.join(&reference.value);
        let manifest = match reference.target {
            Target::CargoManifest => Some(candidate.join("Cargo.toml")),
            Target::PackageManifest => Some(candidate.join("package.json")),
            Target::TsProject => Some(candidate.join("tsconfig.json")),
            _ => None,
        };
        std::iter::once(candidate).chain(manifest).any(|path| {
            search
                .resolve_path(&path)
                .is_ok_and(|resolved| deleted.iter().any(|path| resolved.starts_with(path)))
        })
    }

    fn check_references(
        &mut self,
        search: &WorkspaceSearchPolicy,
        path: &Path,
        label: &str,
        refs: Vec<Reference>,
        deleted: Option<&BTreeSet<PathBuf>>,
        checks: &mut Vec<Check>,
    ) {
        let Some(folder) = path.parent() else { return };
        let mut count = 0;
        let mut failures = Vec::new();
        let mut incomplete = Vec::new();
        for reference in refs {
            if self.reference_count >= MAX_REFERENCES {
                incomplete.push("超出项目本地引用检查上限".to_owned());
                break;
            }
            self.reference_count += 1;
            if deleted
                .is_some_and(|deleted| !Self::matches_deleted(search, folder, &reference, deleted))
            {
                continue;
            }
            let value = &reference.value;
            if value.contains(['*', '?', '[', ']', '{', '}']) || value.starts_with('!') {
                incomplete.push(format!("{} 包含通配路径，未展开", reference.field));
                continue;
            }
            match self.check_reference(search, folder, &reference) {
                Ok(true) => count += 1,
                Ok(false) => {
                    let detail = format!(
                        "{} 指向的本地路径不存在或类型不符：{}",
                        reference.field,
                        super::super::truncate_chars(value, 160)
                    );
                    if reference.missing == Status::Failed {
                        failures.push(detail)
                    } else {
                        incomplete.push(detail)
                    }
                }
                Err(error) => incomplete.push(format!(
                    "{} 的路径无法安全确认：{}",
                    reference.field,
                    short_error(&error)
                )),
            }
        }
        if count == 0 && failures.is_empty() && incomplete.is_empty() {
            return;
        }
        let kind = if is_cargo(path) || is_json_config(path) {
            "project_config"
        } else {
            "local_reference"
        };
        let status = if !failures.is_empty() {
            Status::Failed
        } else if !incomplete.is_empty() {
            Status::Incomplete
        } else {
            Status::Passed
        };
        let detail = std::iter::once(format!("确认 {count} 个明确的本地引用存在"))
            .chain(failures.into_iter().take(5))
            .chain(incomplete.into_iter().take(3))
            .collect::<Vec<_>>()
            .join("；");
        checks.push(Check::new(label, kind, status, detail));
    }

    pub(super) fn check_changed(
        &mut self,
        search: &WorkspaceSearchPolicy,
        path: &Path,
        label: &str,
        bytes: &[u8],
        checks: &mut Vec<Check>,
    ) {
        let markdown = path
            .extension()
            .and_then(|value| value.to_str())
            .is_some_and(|ext| {
                ext.eq_ignore_ascii_case("md") || ext.eq_ignore_ascii_case("markdown")
            });
        if markdown && (bytes.len() > MAX_SYNTAX_BYTES || std::str::from_utf8(bytes).is_err()) {
            checks.push(Check::new(
                label,
                "local_reference",
                Status::Incomplete,
                "Markdown 超出本地链接检查上限或不是 UTF-8",
            ));
            return;
        }
        self.check_references(search, path, label, references(path, bytes), None, checks);
    }

    /// Deleting a source file can invalidate a manifest even when the manifest
    /// itself wasn't edited. Look only in its ancestors and only at references
    /// that target a deletion recorded in this turn.
    pub(super) fn check_deletions(
        &mut self,
        search: &WorkspaceSearchPolicy,
        root: &Path,
        deleted: &BTreeSet<PathBuf>,
        changed: &BTreeSet<PathBuf>,
        checks: &mut Vec<Check>,
    ) {
        let mut candidates = BTreeSet::new();
        for path in deleted {
            for folder in path
                .ancestors()
                .skip(1)
                .take_while(|folder| folder.starts_with(root))
            {
                for name in [
                    "Cargo.toml",
                    "package.json",
                    "tsconfig.json",
                    "jsconfig.json",
                ] {
                    candidates.insert(folder.join(name));
                }
            }
        }
        let mut examined = 0;
        for candidate in candidates {
            if changed.contains(&candidate) {
                continue;
            }
            let Ok(path) = search.resolve_path(&candidate) else {
                continue;
            };
            if !path.is_file() || changed.contains(&path) {
                continue;
            }
            examined += 1;
            if examined > MAX_RELATED_MANIFESTS {
                checks.push(Check::new(
                    "项目",
                    "coverage",
                    Status::Incomplete,
                    "被删除路径的关联清单数量超出检查上限",
                ));
                break;
            }
            let Ok(bytes) = stable_read(&path, MAX_SYNTAX_BYTES as u64) else {
                checks.push(Check::new(
                    "项目",
                    "coverage",
                    Status::Incomplete,
                    "被删除路径的关联清单无法安全回读",
                ));
                continue;
            };
            let label = path.strip_prefix(root).unwrap_or(&path).to_string_lossy();
            self.check_references(
                search,
                &path,
                &label,
                references(&path, &bytes),
                Some(deleted),
                checks,
            );
            self.manifests.insert(path, file_digest(&bytes));
        }
    }

    pub(super) fn recheck(&self, search: &WorkspaceSearchPolicy, checks: &mut Vec<Check>) {
        let stable = self.observations.iter().all(|(candidate, previous)| {
            observe(search, candidate).is_ok_and(|current| current == *previous)
        }) && self.manifests.iter().all(|(path, digest)| {
            search
                .resolve_path(path)
                .is_ok_and(|resolved| resolved == *path)
                && stable_read(path, MAX_SYNTAX_BYTES as u64)
                    .is_ok_and(|bytes| file_digest(&bytes) == *digest)
        });
        if !stable {
            for check in checks
                .iter_mut()
                .filter(|check| matches!(check.kind, "local_reference" | "project_config"))
            {
                check.status = Status::Stale;
                check
                    .detail
                    .push_str("；关联版本在检查期间改变，以上结果需要重新确认");
            }
            checks.push(Check::new(
                "项目",
                "project_config",
                Status::Stale,
                "关联清单或本地引用在检查期间改变，结果已失效",
            ));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jsonc_preserves_strings_and_checks_trailing_commas() {
        let path = Path::new("tsconfig.json");
        let value = parse_json(
            path,
            br#"{"files": ["http://example/*foo*/",], /*comment*/ "compilerOptions": {},}"#,
        )
        .unwrap();
        assert_eq!(value["files"][0], "http://example/*foo*/");
        for invalid in [b"{,}".as_slice(), b"[1,,]", b"{} /*unterminated"] {
            assert!(parse_json(path, invalid).is_err());
        }
        assert!(parse_json(Path::new("package.json"), b"{ /*comment*/ }").is_err());
    }

    #[test]
    fn literal_links_skip_examples_and_external_urls() {
        let refs = markdown_references("[real](./file.md)\n`[sample](./no.md)`\n```md\n[sample](./no.md)\n```\n[web](https://example.com)\n[route](/about)");
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].value, "./file.md");
        let refs = html_references("<!-- <script src='./no.js'></script> --><script src='./App.js?cache=1'></script><script>const x = '<img src=./no.png>';</script><link rel='stylesheet' href='./style.css'>");
        assert_eq!(
            refs.iter().map(|r| r.value.as_str()).collect::<Vec<_>>(),
            ["./App.js", "./style.css"]
        );
        assert!(html_references("<base href='/app/'><img src='./image.png'>").is_empty());
    }
}

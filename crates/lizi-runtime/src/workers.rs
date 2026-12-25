use super::*;
use anyhow::{anyhow, bail, ensure, Context};
use lizi_sandbox::{file_digest, has_multiple_links, LocalGuardedSandbox};
use std::collections::BTreeMap;
use std::fs;
use std::io::{ErrorKind, Read};
use std::path::{Component, Path};

const MAX_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_PROJECT_BYTES: u64 = 128 * 1024 * 1024;
const MAX_PROJECT_FILES: usize = 20_000;
pub(super) const MAX_ISOLATED_WORKERS: usize = 8;

/// A real independent copy, including current uncommitted/untracked source files.
/// Neither a Git repository nor a hard-link copy is required.
pub(super) struct WorkspaceSnapshot {
    area: TemporaryDirectory,
    host: PathBuf,
    files: BTreeMap<PathBuf, String>,
    pub skipped: usize,
}

struct TemporaryDirectory(PathBuf);

impl TemporaryDirectory {
    fn new(parent: &Path, prefix: &str) -> Result<Self> {
        let path = parent.join(new_id(prefix));
        let builder = fs::DirBuilder::new();
        #[cfg(unix)]
        let builder = {
            use std::os::unix::fs::DirBuilderExt;
            let mut builder = builder;
            builder.mode(0o700);
            builder
        };
        builder.create(&path)?;
        Ok(Self(path))
    }
}

impl Drop for TemporaryDirectory {
    fn drop(&mut self) {
        // The directory must still be the owned physical path; never follow a link
        // or delete a substituted directory tree at a different location.
        if fs::symlink_metadata(&self.0).is_ok_and(|m| m.is_dir() && !is_link(&m))
            && self
                .0
                .canonicalize()
                .is_ok_and(|resolved| resolved == self.0)
        {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

fn is_link(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0 || metadata.file_type().is_symlink()
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn excluded_name(name: &str) -> bool {
    let name = name.trim_end_matches([' ', '.']).to_ascii_lowercase();
    matches!(
        name.as_str(),
        ".git"
            | ".lizi"
            | ".ssh"
            | ".aws"
            | ".gnupg"
            | ".npmrc"
            | ".pypirc"
            | ".netrc"
            | ".git-credentials"
            | "node_modules"
            | "target"
            | "dist"
            | "build"
            | "vendor"
            | "outputs"
            | ".cache"
            | ".venv"
            | "venv"
            | "__pycache__"
            | ".next"
            | ".turbo"
            | "coverage"
            | ".env"
            | "credentials.json"
            | "secrets.json"
            | "token.json"
            | "id_rsa"
            | "id_ed25519"
            | "desktop.ini"
            | ".envrc"
            | ".htpasswd"
            | ".docker"
            | ".secrets"
            | "private_key"
            | "api_keys.json"
            | "api-key.txt"
            | "api_key.txt"
    ) || name.starts_with(".env.")
        || name.starts_with("secrets.")
        || name.starts_with("credentials.")
        || name.ends_with(".pem")
        || name.ends_with(".key")
        || name.ends_with(".pfx")
        || name.ends_with(".p12")
        || name.ends_with(".kdbx")
        || name.ends_with(".lnk")
}

fn relative_path(value: &Path) -> Result<PathBuf> {
    let mut relative = PathBuf::new();
    for component in value.components() {
        let Component::Normal(name) = component else {
            bail!("worker paths must be relative, without traversal or aliases");
        };
        let name = name.to_str().context("worker path must be valid Unicode")?;
        ensure!(
            !name.contains([':', '\\', '\n', '\r']) && !name.ends_with([' ', '.']),
            "worker path contains an ambiguous name"
        );
        ensure!(!excluded_name(name), "worker path is excluded: {name}");
        if cfg!(windows) {
            let stem = name.split('.').next().unwrap_or(name).to_ascii_lowercase();
            ensure!(
                !matches!(stem.as_str(), "con" | "prn" | "aux" | "nul")
                    && !(stem.len() == 4
                        && (stem.starts_with("com") || stem.starts_with("lpt"))
                        && stem.as_bytes()[3].is_ascii_digit()),
                "reserved device name in worker path"
            );
        }
        relative.push(name);
    }
    ensure!(
        !relative.as_os_str().is_empty(),
        "worker path cannot be empty"
    );
    Ok(relative)
}

fn path_key(path: &Path) -> String {
    let path = path.to_string_lossy().replace('\\', "/");
    if cfg!(any(windows, target_os = "macos")) {
        path.to_lowercase()
    } else {
        path
    }
}

pub(super) fn writable_paths(call: &ToolCall) -> Result<Vec<PathBuf>> {
    let Some(paths) = call.arguments.get("writable_paths") else {
        return Ok(Vec::new());
    };
    let paths = paths
        .as_array()
        .context("writable_paths must be an array of relative paths")?;
    paths
        .iter()
        .map(|path| {
            let path = path
                .as_str()
                .context("each writable path must be a string")?;
            relative_path(Path::new(path))
        })
        .collect()
}

fn within_scope(path: &Path, scope: &[PathBuf]) -> bool {
    if scope.is_empty() {
        return true;
    }
    let path = path_key(path);
    scope.iter().any(|allowed| {
        let allowed = path_key(allowed);
        path == allowed
            || path
                .strip_prefix(&allowed)
                .is_some_and(|rest| rest.starts_with('/'))
    })
}

/// Reject links at every existing ancestor; a non-existent path is allowed for
/// creating a regular file but a substituted parent directory is not.
fn inspect_path(root: &Path, relative: &Path) -> Result<PathBuf> {
    ensure!(root.canonicalize()? == root, "workspace root has changed");
    let relative = relative_path(relative)?;
    let mut path = root.to_path_buf();
    for component in relative.components() {
        path.push(component);
        match fs::symlink_metadata(&path) {
            Ok(metadata) => {
                ensure!(
                    !is_link(&metadata),
                    "linked path is excluded: {}",
                    path.display()
                );
                if metadata.is_file() {
                    ensure!(
                        !has_multiple_links(&path)?,
                        "hard-linked path is excluded: {}",
                        path.display()
                    );
                }
            }
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(path)
}

fn read_regular(path: &Path) -> Result<Vec<u8>> {
    let before = fs::symlink_metadata(path)?;
    ensure!(
        before.is_file() && !is_link(&before),
        "expected a regular file"
    );
    ensure!(!has_multiple_links(path)?, "hard-linked file is excluded");
    ensure!(
        before.len() <= MAX_FILE_BYTES,
        "file exceeds the worker file size limit"
    );
    let mut file = fs::File::open(path)?;
    let opened = file.metadata()?;
    ensure!(
        opened.is_file()
            && opened.len() == before.len()
            && opened.modified()? == before.modified()?,
        "file changed before being opened"
    );
    let mut bytes = Vec::with_capacity(opened.len() as usize);
    file.by_ref()
        .take(MAX_FILE_BYTES + 1)
        .read_to_end(&mut bytes)?;
    let opened_after = file.metadata()?;
    let after = fs::symlink_metadata(path)?;
    ensure!(
        after.is_file()
            && !is_link(&after)
            && !has_multiple_links(path)?
            && after.len() == bytes.len() as u64
            && after.len() == before.len()
            && after.modified()? == before.modified()?
            && opened_after.len() == opened.len()
            && opened_after.modified()? == opened.modified()?,
        "file changed while snapshotting"
    );
    Ok(bytes)
}

impl WorkspaceSnapshot {
    pub fn capture(host: &Path, store_root: &Path) -> Result<Self> {
        let host = host.canonicalize()?;
        let store_root = store_root.canonicalize()?;
        ensure!(
            host != store_root,
            "project root is also the private store; isolation unavailable"
        );
        let temp = std::env::temp_dir().canonicalize()?;
        ensure!(
            !temp.starts_with(&host),
            "temporary directory must be outside the project"
        );
        let area = TemporaryDirectory::new(&temp, "lizi_worker_batch")?;
        let baseline = area.0.join("baseline");
        fs::create_dir(&baseline)?;
        let mut files = BTreeMap::new();
        let mut skipped = 0;
        let mut total = 0u64;
        let mut visited = 0usize;
        let mut pending = vec![PathBuf::new()];
        while let Some(directory) = pending.pop() {
            for entry in fs::read_dir(host.join(&directory))? {
                let entry = entry?;
                visited += 1;
                ensure!(
                    visited <= MAX_PROJECT_FILES * 2,
                    "project has too many entries for an isolated snapshot"
                );
                let relative = directory.join(entry.file_name());
                if entry.path() == store_root || relative_path(&relative).is_err() {
                    skipped += 1;
                    continue;
                }
                let metadata = fs::symlink_metadata(entry.path())?;
                if is_link(&metadata) {
                    skipped += 1;
                } else if metadata.is_dir() {
                    // Recheck the physical path before traversing a directory.
                    inspect_path(&host, &relative)?;
                    pending.push(relative);
                } else if metadata.is_file()
                    && metadata.len() <= MAX_FILE_BYTES
                    && !has_multiple_links(&entry.path())?
                {
                    let source = inspect_path(&host, &relative)?;
                    let bytes = read_regular(&source)?;
                    total += bytes.len() as u64;
                    ensure!(total <= MAX_PROJECT_BYTES && files.len() < MAX_PROJECT_FILES,
                        "project exceeds the isolated worker snapshot limit (128 MiB / 20,000 files)");
                    let destination = baseline.join(&relative);
                    fs::create_dir_all(destination.parent().context("invalid snapshot target")?)?;
                    fs::write(destination, &bytes)?;
                    files.insert(relative, file_digest(&bytes));
                } else {
                    skipped += 1;
                }
            }
        }
        Ok(Self {
            area,
            host,
            files,
            skipped,
        })
    }

    pub fn create_worker(self: &Arc<Self>, scope: Vec<PathBuf>) -> Result<WorkerWorkspace> {
        let area = TemporaryDirectory::new(&self.area.0, "worker")?;
        for path in self.files.keys() {
            let target = area.0.join(path);
            fs::create_dir_all(target.parent().context("invalid worker target")?)?;
            fs::copy(self.area.0.join("baseline").join(path), target)?;
        }
        Ok(WorkerWorkspace {
            area,
            snapshot: self.clone(),
            scope,
        })
    }
}

pub(super) struct WorkerWorkspace {
    area: TemporaryDirectory,
    snapshot: Arc<WorkspaceSnapshot>,
    pub scope: Vec<PathBuf>,
}

pub(super) struct ProposedChange {
    pub path: PathBuf,
    pub expected: Option<String>,
    pub content: Option<String>,
    pub conflict: Option<String>,
}

impl WorkerWorkspace {
    pub fn root(&self) -> &Path {
        &self.area.0
    }

    pub fn copied_files(&self) -> usize {
        self.snapshot.files.len()
    }

    pub fn sandbox(&self, parent: &dyn SandboxBackend) -> Arc<dyn SandboxBackend> {
        // Commands, host/background processes and extensions are never dispatched
        // to these workers. The filesystem tool policy uses only the copy's root.
        let mut policy = parent.policy().clone();
        policy.workspace_root = self.root().to_owned();
        policy.allow_shell = false;
        Arc::new(LocalGuardedSandbox::new(policy))
    }

    pub fn collect_changes(&self) -> Result<Vec<ProposedChange>> {
        let mut result = Vec::new();
        let mut seen = HashSet::new();
        let mut pending = vec![PathBuf::new()];
        let mut total = 0u64;
        while let Some(directory) = pending.pop() {
            for entry in fs::read_dir(self.root().join(&directory))? {
                let entry = entry?;
                let path = directory.join(entry.file_name());
                let metadata = fs::symlink_metadata(entry.path())?;
                let expected = self.snapshot.files.get(&path).cloned();
                seen.insert(path.clone());
                if relative_path(&path).is_err()
                    || is_link(&metadata)
                    || (metadata.is_file() && has_multiple_links(&entry.path())?)
                {
                    result.push(ProposedChange {
                        path,
                        expected,
                        content: None,
                        conflict: Some("路径不安全或在排除范围内，已阻止合并".into()),
                    });
                    continue;
                }
                if metadata.is_dir() {
                    inspect_path(self.root(), &path)?;
                    if expected.is_some() {
                        result.push(ProposedChange {
                            path: path.clone(),
                            expected,
                            content: None,
                            conflict: Some("原文件已被换成目录，已阻止合并".into()),
                        });
                    }
                    pending.push(path);
                    continue;
                }
                ensure!(
                    seen.len() <= MAX_PROJECT_FILES + MAX_PROJECT_FILES,
                    "worker produced too many files to review"
                );
                if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
                    result.push(ProposedChange {
                        path,
                        expected,
                        content: None,
                        conflict: Some("文件类型不支持或超出大小限制，已阻止合并".into()),
                    });
                    continue;
                }
                let bytes = read_regular(&inspect_path(self.root(), &path)?)?;
                if expected.as_deref() == Some(file_digest(&bytes).as_str()) {
                    continue;
                }
                total += bytes.len() as u64;
                ensure!(
                    total <= MAX_PROJECT_BYTES,
                    "worker output exceeds the review size limit"
                );
                let text = String::from_utf8(bytes)
                    .ok()
                    .filter(|text| !text.contains('\0'));
                let conflict = if !within_scope(&path, &self.scope) {
                    Some("outside delegated writable_paths".into())
                } else if text.is_none() {
                    Some("二进制文件无法按文本合并".into())
                } else {
                    None
                };
                result.push(ProposedChange {
                    path,
                    expected,
                    content: text,
                    conflict,
                });
            }
        }
        for (path, digest) in &self.snapshot.files {
            if !seen.contains(path) {
                result.push(ProposedChange {
                    path: path.clone(),
                    expected: Some(digest.clone()),
                    content: None,
                    conflict: Some("删除文件需要另行人工确认".into()),
                });
            }
        }
        result.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(result)
    }

    pub fn host_conflict(&self, change: &ProposedChange) -> Result<()> {
        let path = inspect_path(&self.snapshot.host, &change.path)?;
        let actual = match fs::symlink_metadata(&path) {
            Ok(_) => Some(file_digest(&read_regular(&path)?)),
            Err(error) if error.kind() == ErrorKind::NotFound => None,
            Err(error) => return Err(error.into()),
        };
        ensure!(
            actual == change.expected,
            "原文件已在分工后改变，已阻止覆盖"
        );
        Ok(())
    }

    pub fn review_artifact(&self, changes: &[ProposedChange]) -> Result<String> {
        let mut output =
            String::from("子任务原始方案。以下保留完整建议内容，实际是否写入请以合并结果为准。\n");
        for change in changes {
            output.push_str(&format!(
                "\n=== {} ===\n原文件 SHA-256  {}\n{}\n",
                change.path.display(),
                change.expected.as_deref().unwrap_or("（新文件）"),
                change.conflict.as_deref().unwrap_or("可单独审核并合并")
            ));
            if let Some(content) = &change.content {
                let baseline =
                    fs::read_to_string(self.snapshot.area.0.join("baseline").join(&change.path))
                        .unwrap_or_default();
                output.push_str(&format!(
                    "建议版本 SHA-256  {}\n{}\n",
                    file_digest(content.as_bytes()),
                    text_diff(&baseline, content)
                ));
                output.push_str("──── 建议的完整内容 ────\n");
                output.push_str(content);
                output.push_str("\n──── 内容结束 ────\n");
            }
        }
        Ok(output)
    }
}

/// A contiguous line hunk including all changed lines. Artifacts also hold the
/// exact complete candidate so users can review and recover any withheld edit.
fn text_diff(before: &str, after: &str) -> String {
    let before: Vec<_> = before.split_inclusive('\n').collect();
    let after: Vec<_> = after.split_inclusive('\n').collect();
    let prefix = before
        .iter()
        .zip(&after)
        .take_while(|(a, b)| a == b)
        .count();
    let suffix = before[prefix..]
        .iter()
        .rev()
        .zip(after[prefix..].iter().rev())
        .take_while(|(a, b)| a == b)
        .count();
    let mut output = format!(
        "@@ -{},{} +{},{} @@\n",
        prefix + 1,
        before.len() - prefix - suffix,
        prefix + 1,
        after.len() - prefix - suffix
    );
    for line in &before[prefix..before.len() - suffix] {
        output.push('-');
        output.push_str(line);
        if !line.ends_with('\n') {
            output.push('\n');
        }
    }
    for line in &after[prefix..after.len() - suffix] {
        output.push('+');
        output.push_str(line);
        if !line.ends_with('\n') {
            output.push('\n');
        }
    }
    output
}

/// Same-file and file/descendant conflicts are deliberately withheld rather
/// than resolved by worker completion order.
pub(super) fn overlapping_paths(changes: &[Vec<ProposedChange>]) -> HashSet<String> {
    let mut paths = BTreeMap::<String, Vec<usize>>::new();
    for (worker, changes) in changes.iter().enumerate() {
        for change in changes {
            paths
                .entry(path_key(&change.path))
                .or_default()
                .push(worker);
        }
    }
    let mut conflicts = HashSet::new();
    for (path, workers) in &paths {
        if workers.len() > 1 {
            conflicts.insert(path.clone());
        }
        for (separator, _) in path.match_indices('/') {
            let ancestor = &path[..separator];
            if let Some(other_workers) = paths.get(ancestor) {
                // A file and one of its descendants cannot coexist, even if
                // produced inside the same copy by an external process.
                conflicts.insert(path.clone());
                conflicts.insert(ancestor.to_owned());
                debug_assert!(!other_workers.is_empty());
            }
        }
    }
    conflicts
}

pub(super) fn mark_overlapping(changes: &mut [ProposedChange], overlaps: &HashSet<String>) {
    for change in changes {
        if overlaps.contains(&path_key(&change.path)) {
            change.conflict = Some("其他子任务也改动了同一文件或重叠路径，已保留各自方案".into());
        }
    }
}

impl LiziRuntime {
    pub(crate) fn isolated_tool_denial(&self, call: &ToolCall) -> Option<String> {
        if !self.isolated_worker {
            return None;
        }
        match call.name.as_str() {
            "read_artifact" | "search_files" => None,
            "read_file" | "apply_patch" => {
                let checked = (|| -> Result<()> {
                    let raw = call.arguments["path"].as_str().context("missing worker path")?;
                    let path = relative_path(Path::new(raw))?;
                    if call.name == "apply_patch" {
                        ensure!(within_scope(&path, &self.isolated_writable_paths), "path is outside delegated writable_paths");
                        ensure!(call.arguments.get("merge_source").is_none() && call.arguments.get("raw_content").is_none(),
                            "worker cannot invoke the parent merge operation");
                    }
                    let target = inspect_path(&self.sandbox.policy().workspace_root, &path)?;
                    if call.name == "apply_patch" {
                        let current_size = fs::metadata(&target).map_or(0, |metadata| metadata.len());
                        let requested_size = if let Some(content) = call.arguments["full_content"].as_str() {
                            content.len() as u64
                        } else {
                            // Existing text plus all arguments is a conservative
                            // upper bound on the resulting edited text size.
                            current_size.saturating_add(call.arguments.to_string().len() as u64)
                        };
                        ensure!(requested_size <= MAX_FILE_BYTES, "worker edit exceeds 8 MiB; delegate smaller text files");
                    }
                    Ok(())
                })();
                checked.err().map(|error| format!("Isolated worker path blocked: {error}"))
            }
            _ => Some(format!("Isolated worker blocks '{}'; use workspace file tools. Host commands and external effects are reserved for the parent.", call.name)),
        }
    }

    pub(super) fn worker_snapshot(&self) -> Result<Arc<WorkspaceSnapshot>> {
        let session = self.store.session_dir(&self.session_id);
        let store = session
            .parent()
            .and_then(Path::parent)
            .ok_or_else(|| anyhow!("could not locate private session store"))?;
        WorkspaceSnapshot::capture(&self.sandbox.policy().workspace_root, store).map(Arc::new)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn isolated_worker_snapshot_omits_private_generated_and_linked_files() {
        let temp = std::env::temp_dir().canonicalize().unwrap();
        let host = TemporaryDirectory::new(&temp, "lizi_worker_snapshot_test").unwrap();
        let store = host.0.join("custom-store");
        fs::create_dir(&store).unwrap();
        fs::write(store.join("storage.txt"), "private store").unwrap();
        fs::create_dir(host.0.join(".lizi")).unwrap();
        fs::write(host.0.join(".lizi/config.json"), "synthetic secret").unwrap();
        fs::create_dir(host.0.join("target")).unwrap();
        fs::write(host.0.join("target/generated.bin"), "generated").unwrap();
        fs::write(host.0.join(".env"), "secret=synthetic").unwrap();
        fs::write(host.0.join("source.txt"), "manual modification").unwrap();
        fs::hard_link(host.0.join(".lizi/config.json"), host.0.join("alias.txt")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(host.0.join(".env"), host.0.join("linked.txt")).unwrap();
        let snapshot = Arc::new(WorkspaceSnapshot::capture(&host.0, &store).unwrap());
        assert_eq!(snapshot.files.len(), 1);
        assert!(snapshot.skipped >= 5);
        let worker1 = snapshot.create_worker(Vec::new()).unwrap();
        let worker2 = snapshot.create_worker(Vec::new()).unwrap();
        assert_ne!(worker1.root(), worker2.root());
        for worker in [&worker1, &worker2] {
            assert_eq!(
                fs::read_to_string(worker.root().join("source.txt")).unwrap(),
                "manual modification"
            );
            for excluded in [
                "custom-store",
                ".lizi",
                "target",
                ".env",
                "alias.txt",
                "linked.txt",
            ] {
                assert!(!worker.root().join(excluded).exists());
            }
        }
        fs::write(worker1.root().join("source.txt"), "worker 1 edit").unwrap();
        assert_eq!(
            fs::read_to_string(worker2.root().join("source.txt")).unwrap(),
            "manual modification"
        );
        assert_eq!(
            fs::read_to_string(host.0.join("source.txt")).unwrap(),
            "manual modification"
        );
        assert_eq!(worker1.collect_changes().unwrap().len(), 1);
        assert!(worker2.collect_changes().unwrap().is_empty());
        let worker1_path = worker1.root().to_owned();
        drop(worker1);
        assert!(!worker1_path.exists());
    }

    #[test]
    fn isolated_worker_relative_path_policy_rejects_aliases_and_secrets() {
        for path in [
            "../outside",
            "nested/../../outside",
            ".lizi/file",
            "x/.env.local",
            "target/artifact",
            "a:stream",
            "secret.pem",
        ] {
            assert!(
                relative_path(Path::new(path)).is_err(),
                "unexpected allowed path: {path}"
            );
        }
        assert!(relative_path(Path::new("src/new.rs")).is_ok());
        let scope = vec![PathBuf::from("src/modules")];
        assert!(within_scope(Path::new("src/modules/lib.rs"), &scope));
        assert!(!within_scope(Path::new("src/modules_extra/lib.rs"), &scope));
    }
}

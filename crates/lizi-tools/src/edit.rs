use crate::{Tool, ToolContext};
use anyhow::{anyhow, bail, ensure, Context, Result};
use async_trait::async_trait;
use lizi_protocol::{new_id, ToolSpec};
use lizi_sandbox::{file_digest, with_path_lock};
use lizi_store::EventStore;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use similar::TextDiff;
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Read, Write};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{SystemTime, UNIX_EPOCH};

const UTF8_BOM: &[u8] = b"\xef\xbb\xbf";
const CONTEXT_LINES: usize = 8;
const CONTEXT_WIDTH: usize = 120;

mod approval;
pub use approval::prepare_patch_preview;

/// Last file versions observed by a session, shared by its tool calls.
#[derive(Clone, Default)]
pub struct FileVersionTracker(Arc<VersionState>);

#[derive(Default)]
struct VersionState {
    path: Option<PathBuf>,
    files: Mutex<BTreeMap<String, FileVersion>>,
    locks: Mutex<HashMap<String, Weak<Mutex<()>>>>,
}

#[derive(Serialize, Deserialize)]
struct FileVersion {
    digest: String,
    modified: Option<(u64, u32)>,
    first_line: usize,
    preview: String,
}

impl FileVersionTracker {
    /// Resume the protection for an existing session, even when its runtime is recreated.
    pub fn for_session(store: &EventStore, session_id: &str) -> Result<Self> {
        ensure!(
            !session_id.is_empty()
                && session_id != "."
                && !session_id.contains("..")
                && !session_id.ends_with(['.', ' '])
                && !session_id.contains(['/', '\\', ':']),
            "invalid session ID for file version tracking"
        );
        static SESSIONS: OnceLock<Mutex<HashMap<String, Weak<VersionState>>>> = OnceLock::new();
        let session_dir = canonical_if_present(&store.session_dir(session_id))?;
        let path = session_dir.join("file_versions.json");
        let key = path_key(&path);
        let mut sessions = SESSIONS
            .get_or_init(Mutex::default)
            .lock()
            .map_err(|_| anyhow!("session file tracker registry is unavailable"))?;
        if let Some(state) = sessions.get(&key).and_then(Weak::upgrade) {
            return Ok(Self(state));
        }
        sessions.retain(|_, state| state.strong_count() != 0);
        if let Ok(metadata) = fs::symlink_metadata(&path) {
            ensure!(
                metadata.is_file(),
                "session file version index must be a regular file"
            );
        }
        let files = match fs::read(&path) {
            Ok(bytes) => serde_json::from_slice(&bytes).context("invalid session file versions")?,
            Err(error) if error.kind() == ErrorKind::NotFound => BTreeMap::new(),
            Err(error) => return Err(error).context("failed to read session file versions"),
        };
        let state = Arc::new(VersionState {
            path: Some(path),
            files: Mutex::new(files),
            ..VersionState::default()
        });
        sessions.insert(key, Arc::downgrade(&state));
        Ok(Self(state))
    }

    pub(crate) fn with_file<T>(&self, path: &Path, f: impl FnOnce(&str) -> Result<T>) -> Result<T> {
        let key = path_key(path);
        let lock = {
            let mut locks = self
                .0
                .locks
                .lock()
                .map_err(|_| anyhow!("file tracker locks are unavailable"))?;
            if let Some(lock) = locks.get(&key).and_then(Weak::upgrade) {
                lock
            } else {
                locks.retain(|_, lock| lock.strong_count() != 0);
                let lock = Arc::new(Mutex::new(()));
                locks.insert(key.clone(), Arc::downgrade(&lock));
                lock
            }
        };
        let _guard = lock
            .lock()
            .map_err(|_| anyhow!("file tracker lock is unavailable"))?;
        f(&key)
    }

    pub(crate) fn check(&self, key: &str, label: &str, current: Option<&Snapshot>) -> Result<()> {
        let versions = self
            .0
            .files
            .lock()
            .map_err(|_| anyhow!("tracked file versions are unavailable"))?;
        let Some(previous) = versions.get(key) else {
            return Ok(());
        };
        let digest = current.map(|file| file_digest(&file.bytes));
        if digest.as_deref() == Some(previous.digest.as_str()) {
            return Ok(());
        }

        let mut message = format!(
            "file version conflict for {label:?}; it changed since this session last read or edited it. Re-read the file before editing.\nPrevious digest: {}. Current digest: {}.",
            previous.digest,
            digest.as_deref().unwrap_or("missing")
        );
        if let Some(current) = current {
            let changed = TextFile::decode(&current.bytes)
                .ok()
                .map(|file| preview(file.content, previous.first_line));
            if let Some(changed) = changed.filter(|text| *text != previous.preview) {
                let diff = TextDiff::from_lines(&previous.preview, &changed)
                    .unified_diff()
                    .header("previous observation", "current file")
                    .to_string();
                message.push_str(&format!(
                    "\nObserved context from line {}:\n{diff}",
                    previous.first_line
                ));
            }
        }
        bail!("{message}");
    }

    pub(crate) fn record(
        &self,
        key: &str,
        bytes: &[u8],
        modified: Option<SystemTime>,
        content: &str,
        first_line: usize,
    ) -> Result<()> {
        let modified = modified
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|time| (time.as_secs(), time.subsec_nanos()));
        let version = FileVersion {
            digest: file_digest(bytes),
            modified,
            first_line,
            preview: preview(content, first_line),
        };
        let mut files = self
            .0
            .files
            .lock()
            .map_err(|_| anyhow!("tracked file versions are unavailable"))?;
        files.insert(key.to_owned(), version);
        if let Some(path) = &self.0.path {
            persist_versions(path, &files)?;
        }
        Ok(())
    }
}

fn persist_versions(path: &Path, versions: &BTreeMap<String, FileVersion>) -> Result<()> {
    let temp = path.with_file_name(new_id("file_versions_tmp"));
    let mut out = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&temp)?;
    let contents = serde_json::to_vec(versions).map_err(std::io::Error::other);
    let written = contents.and_then(|bytes| out.write_all(&bytes));
    drop(out);
    let result = written.and_then(|()| fs::rename(&temp, path));
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result.context("failed to persist session file versions")
}

fn path_key(path: &Path) -> String {
    let key = path.to_string_lossy();
    if cfg!(windows) {
        key.to_lowercase()
    } else {
        key.into_owned()
    }
}

fn canonical_if_present(path: &Path) -> Result<PathBuf> {
    match path.canonicalize() {
        Ok(path) => Ok(path),
        Err(error) if error.kind() == ErrorKind::NotFound => {
            if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
                if !parent.as_os_str().is_empty() {
                    return Ok(canonical_if_present(parent)?.join(name));
                }
            }
            Ok(std::env::current_dir()?.join(path))
        }
        Err(error) => Err(error).with_context(|| format!("failed to resolve {path:?}")),
    }
}

fn edit_path(ctx: &ToolContext, label: &str) -> Result<PathBuf> {
    ctx.sandbox.policy().resolve_workspace_path(label)
}

pub(crate) struct Snapshot {
    pub(crate) bytes: Vec<u8>,
    pub(crate) modified: Option<SystemTime>,
}

fn load_snapshot(path: &Path) -> Result<Option<Snapshot>> {
    with_path_lock(path, || {
        let metadata = match fs::metadata(path) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        ensure!(metadata.is_file(), "expected a regular file");
        let mut file = File::open(path)?;
        let before = file.metadata()?;
        let mut bytes = Vec::new();
        file.read_to_end(&mut bytes)?;
        let after = file.metadata()?;
        let modified = after.modified().ok();
        ensure!(
            before.len() == bytes.len() as u64
                && after.len() == before.len()
                && before.modified().ok() == modified,
            "file changed while being read; retry the read before editing"
        );
        Ok(Some(Snapshot { bytes, modified }))
    })
}

fn preview(content: &str, start: usize) -> String {
    let mut result = String::new();
    for line in content
        .lines()
        .skip(start.saturating_sub(1))
        .take(CONTEXT_LINES)
    {
        let mut chars = line.chars();
        result.extend(chars.by_ref().take(CONTEXT_WIDTH));
        if chars.next().is_some() {
            result.push('…');
        }
        result.push('\n');
    }
    result
}

pub(crate) struct ReadFileTool;

#[async_trait]
impl Tool for ReadFileTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_file".into(),
            description:
                "Read a workspace file with line numbers and optional line window (start_line..end_line)."
                    .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Relative path inside workspace" },
                    "start_line": { "type": "integer", "description": "1-based start line (default 1)" },
                    "end_line": { "type": "integer", "description": "1-based inclusive end line (default start_line + 200)" }
                },
                "required": ["path"]
            }),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<String> {
        let label = args["path"].as_str().context("missing 'path'")?;
        let path = ctx.sandbox.policy().resolve_workspace_read_path(label)?;
        ctx.versions.with_file(&path, |key| {
            let snapshot = load_snapshot(&path)
                .with_context(|| format!("failed to read {label:?}"))?
                .with_context(|| format!("file {label:?} does not exist"))?;
            let file = TextFile::decode(&snapshot.bytes)?;
            let lines: Vec<_> = file.content.lines().collect();
            let total = lines.len();
            let start = line_number(&args["start_line"]).unwrap_or(1).max(1);
            let end = line_number(&args["end_line"])
                .unwrap_or(start.saturating_add(200))
                .min(total);

            let mut output = if start > total && total > 0 {
                format!("File '{label}' has only {total} lines.")
            } else {
                let mut output = format!("File: {label} (lines {start}-{end} of {total})\n");
                for (index, line) in lines.iter().enumerate().take(end).skip(start - 1) {
                    output.push_str(&format!("{:>5} | {line}\n", index + 1));
                }
                output
            };
            add_version_warning(
                &mut output,
                ctx.versions.record(
                    key,
                    &snapshot.bytes,
                    snapshot.modified,
                    file.content,
                    start.min(total.max(1)),
                ),
            );
            Ok(output)
        })
    }
}

fn line_number(value: &Value) -> Option<usize> {
    value
        .as_u64()
        .map(|value| usize::try_from(value).unwrap_or(usize::MAX))
}

pub(crate) struct ApplyPatchTool;

#[async_trait]
impl Tool for ApplyPatchTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "apply_patch".into(),
            description: "Edit or create a workspace file with an automatic pre-write checkpoint. Use a unique target and replacement, an array of non-overlapping edits, or full_content.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": { "type": "string", "description": "Relative path inside workspace" },
                    "target": { "type": "string", "description": "Unique existing text to replace" },
                    "replacement": { "type": "string", "description": "Replacement text" },
                    "full_content": { "type": "string", "description": "Full file content when creating or overwriting" },
                    "edits": {
                        "type": "array",
                        "minItems": 1,
                        "items": {
                            "type": "object",
                            "properties": {
                                "target": { "type": "string" },
                                "replacement": { "type": "string" }
                            },
                            "required": ["target", "replacement"]
                        }
                    }
                },
                "required": ["path"]
            }),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<String> {
        let label = args["path"].as_str().context("missing 'path'")?;
        let path = edit_path(ctx, label)?;
        let (checkpoint, output) = ctx.versions.with_file(&path, |key| {
            let PreparedPatch {
                snapshot,
                new_bytes,
                first_line,
            } = prepare_patch(&args, ctx, &path, key, label)?;
            let old_bytes = snapshot.as_ref().map(|file| file.bytes.as_slice());
            let before = TextFile::decode(old_bytes.unwrap_or_default())?;
            let after = TextFile::decode(&new_bytes)?;
            let checkpoint = ctx.checkpoints.write_checked(
                &path,
                old_bytes,
                &new_bytes,
                &format!("apply_patch {label}"),
            )?;
            let diff = TextDiff::from_lines(before.content, after.content)
                .unified_diff()
                .header(&format!("a/{label}"), &format!("b/{label}"))
                .to_string();
            let mut output =
                format!("Patched '{label}' successfully (checkpoint: {checkpoint}).\n{diff}");
            let modified = fs::metadata(&path).and_then(|meta| meta.modified()).ok();
            add_version_warning(
                &mut output,
                ctx.versions
                    .record(key, &new_bytes, modified, after.content, first_line),
            );
            Ok((checkpoint, output))
        })?;
        if let Some(callback) = &ctx.on_checkpoint {
            callback(checkpoint, label.to_owned(), "before apply_patch".into());
        }
        Ok(output)
    }
}

struct PreparedPatch {
    snapshot: Option<Snapshot>,
    new_bytes: Vec<u8>,
    first_line: usize,
}

/// Used by both the read-only approval preview and the actual write. No
/// checkpoints or tracker entries are created until write_checked succeeds.
fn prepare_patch(
    args: &Value,
    ctx: &ToolContext,
    path: &Path,
    key: &str,
    label: &str,
) -> Result<PreparedPatch> {
    let patch = PatchRequest::parse(args)?;
    if let Some(expected) = args.get("expected_resolved_path") {
        let expected = expected
            .as_str()
            .context("'expected_resolved_path' must be a string")?;
        ensure!(
            key == path_key(Path::new(expected)),
            "file path conflict for {label:?}; its resolved location has changed since approval"
        );
    }
    let snapshot = load_snapshot(path)?;
    if let Some(expected) = args.get("expected_sha256") {
        let expected = match expected {
            Value::Null => None,
            Value::String(digest)
                if digest.len() == 64 && digest.bytes().all(|byte| byte.is_ascii_hexdigit()) =>
            {
                Some(digest.to_ascii_lowercase())
            }
            _ => bail!("'expected_sha256' must be a SHA-256 hex string or null for a new file"),
        };
        let current = snapshot.as_ref().map(|file| file_digest(&file.bytes));
        ensure!(
            expected == current,
            "file version conflict for {label:?}; it changed since preview or merge. Expected digest: {}. Current digest: {}. Re-read the file before editing.",
            expected.as_deref().unwrap_or("missing"),
            current.as_deref().unwrap_or("missing")
        );
    }
    ctx.versions.check(key, label, snapshot.as_ref())?;
    let old_bytes = snapshot.as_ref().map(|file| file.bytes.as_slice());
    let before = TextFile::decode(old_bytes.unwrap_or_default())?;
    let (new_bytes, first_line) = patch.apply(label, &before, old_bytes.is_some())?;
    Ok(PreparedPatch {
        snapshot,
        new_bytes,
        first_line,
    })
}

fn add_version_warning(output: &mut String, result: Result<()>) {
    if let Err(error) = result {
        output.push_str(&format!(
            "\nWarning: {error:#}. The version is tracked in this runtime only."
        ));
    }
}

enum PatchRequest<'a> {
    Full(&'a str),
    Edits(Vec<Edit<'a>>),
    Exact(&'a str),
}

struct Edit<'a> {
    target: &'a str,
    replacement: &'a str,
}

impl<'a> Edit<'a> {
    fn parse(value: &'a Value) -> Result<Self> {
        Ok(Self {
            target: value["target"].as_str().context("missing 'target'")?,
            replacement: value["replacement"]
                .as_str()
                .context("missing 'replacement'")?,
        })
    }
}

impl<'a> PatchRequest<'a> {
    fn parse(args: &'a Value) -> Result<Self> {
        if let Some(raw) = args.get("raw_content") {
            ensure!(
                args.get("expected_sha256").is_some()
                    && args["merge_source"]
                        .as_str()
                        .is_some_and(|source| !source.trim().is_empty()),
                "raw_content requires merge_source and expected_sha256"
            );
            ensure!(
                ["target", "replacement", "full_content", "edits"]
                    .iter()
                    .all(|key| args[*key].is_null()),
                "provide 'raw_content' without 'target', 'replacement', 'full_content' or 'edits'"
            );
            return Ok(Self::Exact(
                raw.as_str().context("'raw_content' must be a string")?,
            ));
        }
        if !args["edits"].is_null() {
            ensure!(
                ["target", "replacement", "full_content"]
                    .iter()
                    .all(|key| args[*key].is_null()),
                "provide 'edits' without 'target', 'replacement' or 'full_content'"
            );
            let edits = args["edits"]
                .as_array()
                .context("'edits' must be an array")?;
            ensure!(!edits.is_empty(), "'edits' must contain at least one edit");
            let edits = edits
                .iter()
                .enumerate()
                .map(|(index, edit)| {
                    Edit::parse(edit).with_context(|| format!("invalid edit {}", index + 1))
                })
                .collect::<Result<Vec<_>>>()?;
            return Ok(Self::Edits(edits));
        }
        if let Some(full) = args["full_content"].as_str() {
            return Ok(Self::Full(full));
        }
        Ok(Self::Edits(vec![Edit::parse(args)?]))
    }

    fn apply(&self, label: &str, before: &TextFile, exists: bool) -> Result<(Vec<u8>, usize)> {
        let normalized = NormalizedText::new(before.content);
        let endings = normalized.endings();
        let edits = match self {
            Self::Exact(content) => return Ok((content.as_bytes().to_vec(), 1)),
            Self::Full(content) => {
                let supplied = TextFile::decode(content.as_bytes())?;
                let converted = endings.convert(supplied.content);
                let bom = if exists { before.bom } else { supplied.bom };
                return Ok((encode(&converted, bom), 1));
            }
            Self::Edits(edits) => edits,
        };
        let line_starts = LineStarts::new(&normalized.text);
        let mut replacements = Vec::with_capacity(edits.len());
        for (index, edit) in edits.iter().enumerate() {
            let target = if before.bom {
                edit.target.strip_prefix('\u{feff}').unwrap_or(edit.target)
            } else {
                edit.target
            };
            let target = normalize(target);
            let range = find_unique(&normalized.text, &target, &line_starts, label, index + 1)?;
            let replacement =
                if range.start == 0 && before.bom && edit.target.starts_with('\u{feff}') {
                    edit.replacement
                        .strip_prefix('\u{feff}')
                        .unwrap_or(edit.replacement)
                } else {
                    edit.replacement
                };
            replacements.push((range, endings.convert(replacement)));
        }
        replacements.sort_by_key(|(range, _)| range.start);
        for pair in replacements.windows(2) {
            ensure!(
                pair[0].0.end <= pair[1].0.start,
                "edits overlap in {label:?} at line {}; no edits were written",
                line_starts.line(pair[1].0.start)
            );
        }

        let first_line = line_starts
            .line(replacements[0].0.start)
            .saturating_sub(2)
            .max(1);
        let mut bytes = encode("", before.bom);
        let mut offset = 0;
        for (range, replacement) in replacements {
            let start = normalized.raw_offset(range.start);
            let end = normalized.raw_offset(range.end);
            bytes.extend_from_slice(&before.content.as_bytes()[offset..start]);
            bytes.extend_from_slice(replacement.as_bytes());
            offset = end;
        }
        bytes.extend_from_slice(&before.content.as_bytes()[offset..]);
        Ok((bytes, first_line))
    }
}

struct TextFile<'a> {
    content: &'a str,
    bom: bool,
}

impl<'a> TextFile<'a> {
    fn decode(bytes: &'a [u8]) -> Result<Self> {
        let body = bytes.strip_prefix(UTF8_BOM);
        Ok(Self {
            content: std::str::from_utf8(body.unwrap_or(bytes))
                .context("file is not valid UTF-8")?,
            bom: body.is_some(),
        })
    }
}

fn encode(content: &str, bom: bool) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(content.len() + if bom { UTF8_BOM.len() } else { 0 });
    if bom {
        bytes.extend_from_slice(UTF8_BOM);
    }
    bytes.extend_from_slice(content.as_bytes());
    bytes
}

fn normalize(text: &str) -> Cow<'_, str> {
    if text.contains("\r\n") {
        Cow::Owned(text.replace("\r\n", "\n"))
    } else {
        Cow::Borrowed(text)
    }
}

struct NormalizedText<'a> {
    text: Cow<'a, str>,
    after_crlf: Vec<usize>,
}

impl<'a> NormalizedText<'a> {
    fn new(raw: &'a str) -> Self {
        let mut after_crlf = Vec::new();
        for (offset, _) in raw.match_indices("\r\n") {
            after_crlf.push(offset + 1 - after_crlf.len());
        }
        Self {
            text: normalize(raw),
            after_crlf,
        }
    }

    fn raw_offset(&self, normalized_offset: usize) -> usize {
        normalized_offset
            + self
                .after_crlf
                .partition_point(|offset| *offset <= normalized_offset)
    }

    fn endings(&self) -> LineEndings {
        let lines = self.text.bytes().filter(|byte| *byte == b'\n').count();
        if lines == 0 {
            LineEndings::Unspecified
        } else if self.after_crlf.len() > lines - self.after_crlf.len() {
            LineEndings::CrLf
        } else {
            LineEndings::Lf
        }
    }
}

enum LineEndings {
    Unspecified,
    Lf,
    CrLf,
}

impl LineEndings {
    fn convert<'a>(&self, text: &'a str) -> Cow<'a, str> {
        match self {
            Self::Unspecified => Cow::Borrowed(text),
            Self::Lf => normalize(text),
            Self::CrLf if text.contains('\n') => Cow::Owned(normalize(text).replace('\n', "\r\n")),
            Self::CrLf => Cow::Borrowed(text),
        }
    }
}

struct LineStarts(Vec<usize>);

impl LineStarts {
    fn new(text: &str) -> Self {
        Self(
            std::iter::once(0)
                .chain(text.match_indices('\n').map(|(offset, _)| offset + 1))
                .collect(),
        )
    }

    fn line(&self, offset: usize) -> usize {
        self.0.partition_point(|start| *start <= offset)
    }

    fn excerpt(&self, text: &str, offset: usize) -> String {
        let line = self.line(offset);
        let prefix: Vec<_> = text[self.0[line - 1]..offset]
            .chars()
            .rev()
            .take(32)
            .collect();
        let mut snippet: String = prefix.into_iter().rev().collect();
        let end = self.0.get(line).copied().unwrap_or(text.len());
        snippet.extend(text[offset..end].trim_end_matches('\n').chars().take(64));
        snippet
    }
}

fn find_unique(
    text: &str,
    target: &str,
    lines: &LineStarts,
    label: &str,
    edit: usize,
) -> Result<Range<usize>> {
    ensure!(
        !target.is_empty(),
        "edit {edit} in {label:?} has an empty target"
    );
    let step = target.chars().next().context("empty target")?.len_utf8();
    let mut matches = Vec::new();
    let mut offset = 0;
    while let Some((relative, _)) = text[offset..].match_indices(target).next() {
        let start = offset + relative;
        matches.push(start..start + target.len());
        offset = start + step;
    }
    match matches.as_slice() {
        [] => bail!("target text not found in {label:?} for edit {edit}"),
        [single] => Ok(single.clone()),
        _ => {
            let mut message = format!(
                "target text in {label:?} for edit {edit} has {} matches. Add unique surrounding text:",
                matches.len()
            );
            for range in matches {
                let first = lines.line(range.start);
                let last = lines.line(range.end - 1);
                let snippet = lines.excerpt(text, range.start);
                message.push_str(&format!("\n  lines {first}-{last}: {snippet:?}"));
            }
            Err(anyhow!(message))
        }
    }
}

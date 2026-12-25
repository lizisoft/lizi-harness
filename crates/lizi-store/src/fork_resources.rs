//! A fork gets its own copy of resources reachable from its selected history.
//! Future, unrelated and redirected files in the source session stay private.
use super::EventStore;
use anyhow::{Context, Result};
use lizi_protocol::{EventKind, TraceEvent};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};

const MAX_RESOURCE_BYTES: u64 = 256 * 1024 * 1024;

fn generated_id(id: &str, prefix: &str) -> bool {
    id.strip_prefix(prefix)
        .is_some_and(|tail| tail.len() == 12 && tail.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn screenshot_id(id: &str) -> bool {
    id.len() == 36
        && id.bytes().enumerate().all(|(index, byte)| {
            if [8, 13, 18, 23].contains(&index) {
                byte == b'-'
            } else {
                byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
            }
        })
}

fn redirected(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    {
        metadata.file_type().is_symlink()
    }
}

fn single_link(file: &File) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        file.metadata().is_ok_and(|meta| meta.nlink() == 1)
    }
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        // BY_HANDLE_FILE_INFORMATION consists of thirteen DWORDs. Field 10
        // is nNumberOfLinks. Use the opened handle, never just the pathname.
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetFileInformationByHandle(handle: *mut std::ffi::c_void, info: *mut u32) -> i32;
        }
        let mut info = [0u32; 13];
        // The buffer has the Windows structure's size/alignment and our
        // standard File handle remains open through this call.
        (unsafe { GetFileInformationByHandle(file.as_raw_handle(), info.as_mut_ptr()) }) != 0
            && info[10] == 1
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = file;
        false
    }
}

fn physical_directory(parent: &Path, name: &str, create: bool) -> Option<PathBuf> {
    let path = parent.join(name);
    if create && !path.exists() {
        fs::create_dir(&path).ok()?;
    }
    let metadata = fs::symlink_metadata(&path).ok()?;
    (metadata.is_dir() && !redirected(&metadata) && path.canonicalize().ok()? == path)
        .then_some(path)
}

fn physical_file(dir: &Path, name: &str) -> Option<Vec<u8>> {
    use std::io::Read;
    let path = dir.join(name);
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_file()
        || redirected(&meta)
        || path.canonicalize().ok()? != path
        || meta.len() > MAX_RESOURCE_BYTES
    {
        return None;
    }
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT: don't follow a substituted file link.
        options.custom_flags(0x00200000);
    }
    let file = options.open(&path).ok()?;
    let opened = file.metadata().ok()?;
    if !opened.is_file() || redirected(&opened) || opened.len() != meta.len() || !single_link(&file)
    {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_RESOURCE_BYTES + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    let after = fs::symlink_metadata(&path).ok()?;
    (bytes.len() as u64 == meta.len()
        && after.is_file()
        && !redirected(&after)
        && path.canonicalize().ok()? == path
        && after.len() == meta.len())
    .then_some(bytes)
}

fn write_new(dir: &Path, name: &str, bytes: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dir.join(name))?;
    file.write_all(bytes)?;
    file.sync_data()?;
    Ok(())
}

fn compaction_artifact(summary: &str, artifacts: &mut BTreeSet<String>) {
    // The runtime adds this structured first line when it offloads an original
    // tool group. Arbitrary strings in untrusted tool results or model prose
    // must not grant access to other artifacts.
    if let Some(id) = summary.lines().next().and_then(|line| {
        line.strip_prefix("[Original tool group: artifact_id=")?
            .strip_suffix(']')
    }) {
        if generated_id(id, "art_") {
            artifacts.insert(id.to_owned());
        }
    }
}

fn report_screenshot_ids(report: &Value, screenshots: &mut BTreeSet<String>) {
    let mut add = |value: &Value| {
        if let Some(id) = value["screenshot_id"]
            .as_str()
            .filter(|value| screenshot_id(value))
        {
            screenshots.insert(id.to_owned());
        }
    };
    add(report);
    if let Some(steps) = report["steps"].as_array() {
        for step in steps {
            add(step);
        }
    }
}

/// Validate that a checkpoint still belongs to the original project's path,
/// allowing missing files but never traversing symlinks or lexical aliases.
fn checkpoint_target(workspace: &Path, target: &str) -> Option<PathBuf> {
    let supplied = Path::new(target);
    let relative = if supplied.is_absolute() {
        supplied.strip_prefix(workspace).ok()?
    } else {
        supplied
    };
    let mut path = workspace.to_owned();
    for component in relative.components() {
        match component {
            Component::Normal(name) => {
                let name_text = name.to_str()?;
                if name_text.eq_ignore_ascii_case(".lizi")
                    || name_text.contains(':')
                    || name_text.ends_with([' ', '.'])
                {
                    return None;
                }
                path.push(name);
            }
            Component::CurDir => continue,
            _ => return None,
        }
        match fs::symlink_metadata(&path) {
            Ok(meta) if redirected(&meta) || path.canonicalize().ok()? != path => return None,
            Ok(meta)
                if meta.is_file()
                    && !File::open(&path)
                        .ok()
                        .is_some_and(|file| single_link(&file)) =>
            {
                return None
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    (path != workspace).then_some(path)
}

impl EventStore {
    pub(super) fn read_physical_artifact(&self, session: &str, id: &str) -> Result<String> {
        anyhow::ensure!(generated_id(id, "art_"), "invalid artifact ID");
        let root = self.root_dir.canonicalize()?;
        let sessions =
            physical_directory(&root, "sessions", false).context("unsafe sessions directory")?;
        let session = physical_directory(&sessions, session, false)
            .context("artifact session unavailable")?;
        let dir = physical_directory(&session, "artifacts", false)
            .context("artifact directory unavailable")?;
        let bytes = physical_file(&dir, &format!("{id}.txt")).context("artifact unavailable")?;
        String::from_utf8(bytes).context("artifact is not text")
    }

    pub(super) fn copy_fork_resources(
        &self,
        from: &str,
        to: &str,
        lineage: &[TraceEvent],
    ) -> Result<()> {
        let root = self.root_dir.canonicalize()?;
        let sessions =
            physical_directory(&root, "sessions", false).context("unsafe sessions directory")?;
        let source = physical_directory(&sessions, from, false).context("unsafe source session")?;
        let destination =
            physical_directory(&sessions, to, false).context("unsafe fork session")?;
        let mut artifacts = BTreeSet::new();
        let mut screenshots = BTreeSet::new();
        let mut checkpoints = BTreeMap::new();
        let mut workspace = None;
        for event in lineage {
            match &event.kind {
                EventKind::SessionStarted {
                    workspace: path, ..
                } => {
                    workspace = Path::new(path).canonicalize().ok();
                }
                EventKind::ToolCallCompleted { result } => {
                    if let Some(id) = result
                        .artifact_id
                        .as_ref()
                        .filter(|id| generated_id(id, "art_"))
                    {
                        artifacts.insert(id.clone());
                    }
                }
                EventKind::CompactionPerformed { summary, .. } => {
                    compaction_artifact(summary, &mut artifacts)
                }
                EventKind::WorkerMergePreview { artifact_id, .. }
                    if generated_id(artifact_id, "art_") =>
                {
                    artifacts.insert(artifact_id.clone());
                }
                EventKind::BrowserChecked { report, .. } => {
                    report_screenshot_ids(report, &mut screenshots)
                }
                EventKind::CheckpointCreated {
                    checkpoint_id,
                    path,
                    ..
                } if generated_id(checkpoint_id, "cp_") => {
                    checkpoints.insert(checkpoint_id.clone(), path.clone());
                }
                _ => {}
            }
        }

        for (folder, extension, ids) in [
            ("artifacts", "txt", artifacts),
            ("browser-evidence", "png", screenshots),
        ] {
            let Some(dir) = physical_directory(&source, folder, false) else {
                continue;
            };
            for id in ids {
                let name = format!("{id}.{extension}");
                let Some(bytes) = physical_file(&dir, &name) else {
                    continue;
                };
                let output = physical_directory(&destination, folder, true)
                    .context("unsafe fork resource directory")?;
                write_new(&output, &name, &bytes)?;
            }
        }

        if let (Some(workspace), Some(dir)) =
            (workspace, physical_directory(&source, "checkpoints", false))
        {
            for (id, original_path) in checkpoints {
                let Some(folder) = physical_directory(&dir, &id, false) else {
                    continue;
                };
                let Some(manifest) = physical_file(&folder, "manifest.json") else {
                    continue;
                };
                let Ok(value) = serde_json::from_slice::<Value>(&manifest) else {
                    continue;
                };
                let Some(entries) = value["entries"]
                    .as_array()
                    .filter(|entries| entries.len() == 1)
                else {
                    continue;
                };
                let entry = &entries[0];
                let Some(target) = entry["target_path"]
                    .as_str()
                    .filter(|target| Path::new(target).is_absolute())
                else {
                    continue;
                };
                let Some(event_path) = checkpoint_target(&workspace, &original_path) else {
                    continue;
                };
                if checkpoint_target(&workspace, target).as_ref() != Some(&event_path)
                    || value["checkpoint_id"].as_str() != Some(&id)
                {
                    continue;
                }
                let backup = match entry["existed"].as_bool() {
                    Some(true) if entry["backup_filename"].as_str() == Some("file_0.bak") => {
                        let Some(backup) = physical_file(&folder, "file_0.bak") else {
                            continue;
                        };
                        Some(backup)
                    }
                    Some(false) if entry["backup_filename"].is_null() => None,
                    _ => continue,
                };
                let output = physical_directory(&destination, "checkpoints", true)
                    .context("unsafe destination checkpoint directory")?;
                let output =
                    physical_directory(&output, &id, true).context("unsafe fork checkpoint")?;
                if let Some(backup) = backup {
                    write_new(&output, "file_0.bak", &backup)?;
                }
                write_new(&output, "manifest.json", &manifest)?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lizi_protocol::{new_id, SessionKind, SessionMeta, ToolResult};
    use serde_json::json;

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(new_id("lizi_fork_test"));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn fork_copies_only_visible_resources_and_project_bound_checkpoints() {
        let fixture = Fixture::new();
        let workspace = fixture.0.join("project");
        fs::create_dir(&workspace).unwrap();
        let workspace = workspace.canonicalize().unwrap();
        let target = workspace.join("main.txt");
        fs::write(&target, "current").unwrap();
        let store = EventStore::new(fixture.0.join("store")).unwrap();
        let sid = "source";
        let start = TraceEvent::new(
            sid,
            None,
            EventKind::SessionStarted {
                provider: "mock".into(),
                model: "mock".into(),
                workspace: workspace.to_string_lossy().into_owned(),
                forked_from: None,
            },
        );
        store.append(&start).unwrap();
        let kept = store.save_artifact(sid, "kept output").unwrap();
        let later = store.save_artifact(sid, "future output").unwrap();
        let link_id = new_id("art");
        let private = fixture.0.join("private.txt");
        fs::write(&private, "unrelated").unwrap();
        fs::hard_link(
            &private,
            store.artifacts_dir(sid).join(format!("{link_id}.txt")),
        )
        .unwrap();
        let tool = TraceEvent::new(
            sid,
            Some(start.event_id),
            EventKind::ToolCallCompleted {
                result: ToolResult {
                    call_id: "call".into(),
                    tool_name: "read_file".into(),
                    ok: true,
                    content: format!("[Full output: artifact_id={later}]"),
                    truncated: true,
                    total_bytes: 30,
                    artifact_id: Some(kept.clone()),
                    duration_ms: 1,
                },
            },
        );
        store.append(&tool).unwrap();
        let link = TraceEvent::new(
            sid,
            Some(tool.event_id),
            EventKind::ToolCallCompleted {
                result: ToolResult {
                    call_id: "link".into(),
                    tool_name: "read_file".into(),
                    ok: true,
                    content: "linked".into(),
                    truncated: true,
                    total_bytes: 6,
                    artifact_id: Some(link_id.clone()),
                    duration_ms: 1,
                },
            },
        );
        store.append(&link).unwrap();
        let shot = "12345678-1234-1234-1234-123456789abc";
        let shot_future = "12345678-1234-1234-1234-123456789def";
        let shots = store.session_dir(sid).join("browser-evidence");
        fs::create_dir(&shots).unwrap();
        fs::write(shots.join(format!("{shot}.png")), b"visible screenshot").unwrap();
        fs::write(
            shots.join(format!("{shot_future}.png")),
            b"future screenshot",
        )
        .unwrap();
        let check = TraceEvent::new(
            sid,
            Some(link.event_id),
            EventKind::BrowserChecked {
                report: json!({"steps":[{"screenshot_id":shot}]}),
                automatic: false,
            },
        );
        store.append(&check).unwrap();
        let id = new_id("cp");
        let bad = new_id("cp");
        let write_checkpoint = |id: &str, path: &Path| {
            let dir = store.checkpoints_dir(sid).join(id);
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("manifest.json"),serde_json::to_vec(&json!({"checkpoint_id":id,"entries":[{"target_path":path,"existed":true,"backup_filename":"file_0.bak"}]})).unwrap()).unwrap();
            fs::write(dir.join("file_0.bak"), b"prior version").unwrap();
        };
        write_checkpoint(&id, &target);
        write_checkpoint(&bad, &private);
        let cp = TraceEvent::new(
            sid,
            Some(check.event_id),
            EventKind::CheckpointCreated {
                checkpoint_id: id.clone(),
                path: "main.txt".into(),
                reason: "edit".into(),
            },
        );
        store.append(&cp).unwrap();
        let anchor = TraceEvent::new(
            sid,
            Some(cp.event_id),
            EventKind::CheckpointCreated {
                checkpoint_id: bad.clone(),
                path: private.to_string_lossy().into_owned(),
                reason: "untrusted".into(),
            },
        );
        store.append(&anchor).unwrap();
        let future = TraceEvent::new(
            sid,
            Some(anchor.event_id.clone()),
            EventKind::WorkerMergePreview {
                subagent_id: "worker".into(),
                artifact_id: later.clone(),
                files: vec![],
                conflicts: vec![],
            },
        );
        store.append(&future).unwrap();
        let (fork, _) = store.fork_session(sid, Some(&anchor.event_id)).unwrap();
        assert_eq!(store.read_artifact(&fork, &kept).unwrap(), "kept output");
        assert!(store.read_artifact(&fork, &later).is_err());
        assert!(store.read_artifact(&fork, &link_id).is_err());
        let fork_shots = store.session_dir(&fork).join("browser-evidence");
        assert_eq!(
            fs::read(fork_shots.join(format!("{shot}.png"))).unwrap(),
            b"visible screenshot"
        );
        assert!(!fork_shots.join(format!("{shot_future}.png")).exists());
        assert_eq!(
            fs::read(store.checkpoints_dir(&fork).join(id).join("file_0.bak")).unwrap(),
            b"prior version"
        );
        assert!(!store.checkpoints_dir(&fork).join(bad).exists());
    }

    #[test]
    fn internal_sessions_and_corrupt_lineages_cannot_be_forked() {
        let fixture = Fixture::new();
        let store = EventStore::new(&fixture.0).unwrap();
        let sid = "internal";
        store
            .save_meta(
                sid,
                &SessionMeta {
                    kind: SessionKind::Internal,
                    ..Default::default()
                },
            )
            .unwrap();
        let event = TraceEvent::new(
            sid,
            None,
            EventKind::ConstraintPinned {
                constraint: "x".into(),
            },
        );
        store.append(&event).unwrap();
        assert!(store.fork_session(sid, None).is_err());

        let mut cycle = event.clone();
        cycle.parent_id = Some(cycle.event_id.clone());
        assert!(EventStore::trace_lineage(&[cycle], sid, &event.event_id).is_err());
        let mut broken = event.clone();
        broken.parent_id = Some("missing".into());
        assert!(EventStore::trace_lineage(&[broken], sid, &event.event_id).is_err());
        assert!(
            EventStore::trace_lineage(&[event.clone(), event.clone()], sid, &event.event_id)
                .is_err()
        );
        assert!(EventStore::trace_lineage(&[event.clone()], "foreign", &event.event_id).is_err());
    }
}

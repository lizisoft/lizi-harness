//! Shared history and guarded checkpoint recovery for CLI and web clients.
use anyhow::{bail, Context, Result};
use lizi_protocol::{EventKind, TraceEvent};
use lizi_sandbox::{CheckpointManager, RecoveryAction, RecoverySelection, SandboxPolicy};
use lizi_store::EventStore;
use std::collections::HashMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

/// The trace supplies authorization and ordering. Older rewind events reverse
/// an existing content edge, whereas new restores save their own preimage.
pub fn recovery_actions(events: &[TraceEvent]) -> Vec<RecoveryAction> {
    let mut history = Vec::new();
    let mut by_id = HashMap::<String, RecoveryAction>::new();
    let mut previous_recovery: Option<String> = None;
    for event in events {
        match &event.kind {
            EventKind::CheckpointCreated {
                checkpoint_id,
                path,
                reason,
            } => {
                let display_reason = reason
                    .strip_prefix("recovery: ")
                    .map(|id| format!("恢复至检查点 {id} 之前"))
                    .unwrap_or_else(|| {
                        if reason == "before apply_patch" {
                            "修改文件前".to_owned()
                        } else {
                            reason.clone()
                        }
                    });
                let action = RecoveryAction {
                    checkpoint_id: checkpoint_id.clone(),
                    path: path.clone(),
                    reason: display_reason,
                    time: event.timestamp.to_rfc3339(),
                    reverse: false,
                };
                by_id.insert(checkpoint_id.clone(), action.clone());
                history.push(action);
                previous_recovery = reason.strip_prefix("recovery: ").map(str::to_owned);
                continue;
            }
            EventKind::CheckpointRewound {
                checkpoint_id,
                restored_files,
            } if *restored_files > 0 => {
                // A matching newly-created recovery snapshot already represents
                // the write. Replaying a second reverse edge would break it.
                if previous_recovery.as_deref() != Some(checkpoint_id) {
                    if let Some(action) = by_id.get(checkpoint_id) {
                        let mut reversed = action.clone();
                        reversed.reverse = true;
                        reversed.time = event.timestamp.to_rfc3339();
                        history.push(reversed);
                    }
                }
            }
            _ => {}
        }
        previous_recovery = None;
    }
    history
}

fn same_location(left: &Path, right: &Path) -> bool {
    #[cfg(windows)]
    {
        left.to_string_lossy().to_lowercase() == right.to_string_lossy().to_lowercase()
    }
    #[cfg(not(windows))]
    {
        left == right
    }
}

fn require_location(path: &Path, expected: &Path, directory: bool) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if (directory && !metadata.is_dir())
        || (!directory && !metadata.is_file())
        || !same_location(&path.canonicalize()?, expected)
    {
        bail!("恢复记录目录或文件位置异常：{}", path.display());
    }
    Ok(())
}

/// Derive the allowed workspace from the actual store location, never from a
/// workspace name embedded in a historical or imported session trace.
fn trusted_paths(store: &EventStore, session_id: &str) -> Result<(PathBuf, PathBuf)> {
    let mut components = Path::new(session_id).components();
    if !matches!(components.next(), Some(Component::Normal(_)))
        || components.next().is_some()
        || session_id.contains(['/', '\\', ':'])
        || session_id.contains("..")
    {
        bail!("无效会话 ID");
    }
    let config = std::path::absolute(store.config_path())?;
    let data = config.parent().context("恢复记录缺少数据目录")?;
    let workspace = data
        .parent()
        .context("恢复记录缺少工作区")?
        .canonicalize()?;
    let expected_data = workspace.join(data.file_name().context("无效数据目录")?);
    require_location(data, &expected_data, true)?;
    let expected_sessions = expected_data.join("sessions");
    require_location(&data.join("sessions"), &expected_sessions, true)?;
    let session = store.session_dir(session_id);
    let expected_session = expected_sessions.join(session_id);
    require_location(&session, &expected_session, true)?;
    require_location(
        &store.trace_path(session_id),
        &expected_session.join("trace.jsonl"),
        false,
    )?;
    let checkpoints = store.checkpoints_dir(session_id);
    match fs::symlink_metadata(&checkpoints) {
        Ok(_) => require_location(&checkpoints, &expected_session.join("checkpoints"), true)?,
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok((workspace, expected_data))
}

/// Explicit single-checkpoint restore through the same chain and digest guard
/// used by the multi-file workbench. Holding both leases prevents an active
/// plan or mutating turn from changing the selected history or files.
pub fn rewind_session(store: &EventStore, session_id: &str, checkpoint_id: &str) -> Result<usize> {
    let (workspace, data) = trusted_paths(store, session_id)?;
    let _session_lease = store.try_turn_writer(session_id)?;
    let _writer = store.try_writer()?;
    let events = store.load_events(session_id)?;
    let history = recovery_actions(&events);
    let selected = history
        .iter()
        .find(|action| !action.reverse && action.checkpoint_id == checkpoint_id)
        .context("此检查点未登记于所选会话")?;
    let policy = SandboxPolicy::default_for_workspace(&workspace)?.workspace_search_policy()?;
    let path = policy.resolve_path(Path::new(&selected.path))?;
    if path.starts_with(&data) {
        bail!("无法通过会话检查点恢复应用自身的数据目录");
    }
    let manager = CheckpointManager::new(store.checkpoints_dir(session_id));
    let mut preview =
        manager.preview_recovery(&workspace, &history, &[checkpoint_id.to_owned()])?;
    let file = preview.pop().context("没有可恢复的文件")?;
    if !matches!(file.status.as_str(), "restore" | "delete" | "unchanged") {
        bail!("无法安全恢复 {}：{}", file.path, file.message);
    }
    let committed = manager.apply_recovery(
        &workspace,
        &history,
        &[RecoverySelection {
            checkpoint_id: file.checkpoint_id,
            token: file.token,
        }],
    )?;
    let restored = committed.len();
    let mut parent = events.last().map(|event| event.event_id.clone());
    for file in &committed {
        let event = TraceEvent::new(
            session_id,
            parent.clone(),
            EventKind::CheckpointCreated {
                checkpoint_id: file.recovery_checkpoint_id.clone(),
                path: file.path.clone(),
                reason: format!("recovery: {}", file.checkpoint_id),
            },
        );
        store.append(&event).with_context(|| {
            format!(
                "已恢复 {} 个文件，但未能保存恢复快照记录（快照 {}），请勿重复执行恢复",
                restored, file.recovery_checkpoint_id,
            )
        })?;
        parent = Some(event.event_id);
    }
    store
        .append(&TraceEvent::new(
            session_id,
            parent,
            EventKind::CheckpointRewound {
                checkpoint_id: checkpoint_id.to_string(),
                restored_files: restored,
            },
        ))
        .with_context(|| {
            format!(
                "恢复完成，实际修改 {} 个文件，但未能写入回退回执，请勿重复执行恢复",
                restored
            )
        })?;
    Ok(restored)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lizi_protocol::new_id;

    struct Fixture {
        root: PathBuf,
        store: EventStore,
        sid: String,
    }
    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(new_id("lizi_runtime_recovery"));
            fs::create_dir_all(&root).unwrap();
            let store = EventStore::default_in_workspace(&root).unwrap();
            Self {
                root,
                store,
                sid: new_id("ses"),
            }
        }

        fn checkpoint(
            &self,
            path: &Path,
            label: &str,
            before: &[u8],
            after: &[u8],
            register: bool,
        ) -> String {
            let manager = CheckpointManager::new(self.store.checkpoints_dir(&self.sid));
            let checkpoint_id = manager
                .write_checked(path, Some(before), after, "test")
                .unwrap();
            if register {
                let parent = self
                    .store
                    .load_events(&self.sid)
                    .ok()
                    .and_then(|events| events.last().map(|event| event.event_id.clone()));
                self.store
                    .append(&TraceEvent::new(
                        &self.sid,
                        parent,
                        EventKind::CheckpointCreated {
                            checkpoint_id: checkpoint_id.clone(),
                            path: label.into(),
                            reason: "test".into(),
                        },
                    ))
                    .unwrap();
            }
            checkpoint_id
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn cli_rewind_can_cross_versions_and_recover_again() {
        let fixture = Fixture::new();
        let path = fixture.root.join("versions.txt");
        fs::write(&path, b"18").unwrap();
        let first = fixture.checkpoint(&path, "versions.txt", b"18", b"24", true);
        let second = fixture.checkpoint(&path, "versions.txt", b"24", b"28", true);
        assert_eq!(
            rewind_session(&fixture.store, &fixture.sid, &first).unwrap(),
            1
        );
        assert_eq!(fs::read(&path).unwrap(), b"18");
        assert_eq!(
            rewind_session(&fixture.store, &fixture.sid, &second).unwrap(),
            1
        );
        assert_eq!(fs::read(&path).unwrap(), b"24");
        assert_eq!(
            rewind_session(&fixture.store, &fixture.sid, &second).unwrap(),
            0
        );
        let history = recovery_actions(&fixture.store.load_events(&fixture.sid).unwrap());
        assert_eq!(history.len(), 4);
        assert!(history.iter().all(|action| !action.reverse));
    }

    #[test]
    fn old_entry_point_rejects_unregistered_checkpoint_and_manual_change() {
        let fixture = Fixture::new();
        let path = fixture.root.join("project.txt");
        fs::write(&path, b"old").unwrap();
        let first = fixture.checkpoint(&path, "project.txt", b"old", b"new", true);
        let unregistered = fixture.checkpoint(&path, "project.txt", b"new", b"unregistered", false);
        assert!(rewind_session(&fixture.store, &fixture.sid, &unregistered).is_err());
        fs::write(&path, b"manual").unwrap();
        assert!(rewind_session(&fixture.store, &fixture.sid, &first).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"manual");
        assert_eq!(fixture.store.load_events(&fixture.sid).unwrap().len(), 1);
    }
}

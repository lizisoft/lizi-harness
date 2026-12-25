use super::*;
use crate::SandboxPolicy;
use std::collections::HashSet;

/// One recorded change in trace order. Reverse entries describe the legacy
/// rewind event, while new recoveries are recorded as ordinary checkpoints.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecoveryAction {
    pub checkpoint_id: String,
    pub path: String,
    pub reason: String,
    pub time: String,
    #[serde(default)]
    pub reverse: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct RecoveryFile {
    pub checkpoint_id: String,
    pub path: String,
    pub time: String,
    pub reason: String,
    pub status: String,
    pub message: String,
    pub versions: usize,
    pub current_sha256: Option<String>,
    pub target_sha256: Option<String>,
    pub current_bytes: Option<usize>,
    pub target_bytes: Option<usize>,
    pub version_known: bool,
    pub before: Option<String>,
    pub after: Option<String>,
    pub first_line: Option<usize>,
    pub preview_truncated: bool,
    pub token: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RecoverySelection {
    pub checkpoint_id: String,
    pub token: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct RecoveryCommit {
    pub checkpoint_id: String,
    pub recovery_checkpoint_id: String,
    pub path: String,
}

struct Prepared {
    preview: RecoveryFile,
    path: PathBuf,
    current: Option<FileState>,
    target: Option<Vec<u8>>,
}

impl RecoveryFile {
    fn new(action: &RecoveryAction) -> Self {
        Self {
            checkpoint_id: action.checkpoint_id.clone(),
            path: action.path.clone(),
            time: action.time.clone(),
            reason: action.reason.clone(),
            status: "conflict".into(),
            message: String::new(),
            versions: 0,
            current_sha256: None,
            target_sha256: None,
            current_bytes: None,
            target_bytes: None,
            version_known: false,
            before: None,
            after: None,
            first_line: None,
            preview_truncated: false,
            token: String::new(),
        }
    }

    fn describe(&mut self, current: Option<&[u8]>, target: Option<&[u8]>) {
        self.version_known = true;
        self.current_sha256 = current.map(file_digest);
        self.target_sha256 = target.map(file_digest);
        self.current_bytes = current.map(<[u8]>::len);
        self.target_bytes = target.map(<[u8]>::len);
        let current = current.unwrap_or_default();
        let target = target.unwrap_or_default();
        if current.contains(&0) || target.contains(&0) {
            return;
        }
        let Ok(before) = std::str::from_utf8(current) else {
            return;
        };
        let Ok(after) = std::str::from_utf8(target) else {
            return;
        };
        let prefix = before
            .split_inclusive('\n')
            .zip(after.split_inclusive('\n'))
            .take_while(|(a, b)| a == b)
            .count();
        let start = prefix.saturating_sub(2);
        let before_lines = before.split_inclusive('\n').count();
        let after_lines = after.split_inclusive('\n').count();
        let suffix = before
            .split_inclusive('\n')
            .rev()
            .zip(after.split_inclusive('\n').rev())
            .take(
                before_lines
                    .saturating_sub(prefix)
                    .min(after_lines.saturating_sub(prefix)),
            )
            .take_while(|(a, b)| a == b)
            .count();
        let before_end = (before_lines - suffix + 2).min(before_lines);
        let after_end = (after_lines - suffix + 2).min(after_lines);
        let clip = |content: &str, end: usize| -> (String, bool) {
            let mut result = String::new();
            let count = end.saturating_sub(start);
            for line in content
                .split_inclusive('\n')
                .skip(start)
                .take(count.min(300))
            {
                let remaining = 24_000usize.saturating_sub(result.len());
                if line.len() > remaining {
                    let boundary = line
                        .char_indices()
                        .map(|(i, _)| i)
                        .take_while(|&i| i <= remaining)
                        .last()
                        .unwrap_or(0);
                    result.push_str(&line[..boundary]);
                    return (result, true);
                }
                result.push_str(line);
            }
            (result, count > 300)
        };
        let (before, before_clipped) = clip(before, before_end);
        let (after, after_clipped) = clip(after, after_end);
        self.before = Some(before);
        self.after = Some(after);
        self.first_line = Some(start + 1);
        self.preview_truncated = before_clipped || after_clipped;
    }

    fn finish(&mut self, status: &str, message: impl Into<String>) -> Result<()> {
        self.status = status.to_owned();
        self.message = message.into();
        self.token = file_digest(&serde_json::to_vec(&self)?);
        Ok(())
    }

    fn actionable(&self) -> bool {
        matches!(self.status.as_str(), "restore" | "delete" | "unchanged")
    }
}

fn load_entry(root: &Path, id: &str) -> Result<Option<CheckpointEntry>> {
    if !safe_name(id) {
        bail!("invalid checkpoint id");
    }
    let folder = root.join(id);
    match fs::symlink_metadata(&folder) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
        Ok(metadata) if !metadata.is_dir() => bail!("invalid checkpoint directory"),
        Ok(_) => {}
    }
    let path = folder.join("manifest.json");
    let raw = read_checkpoint_file(&path)?;
    let mut manifest: CheckpointManifest = serde_json::from_slice(&raw)?;
    if manifest.checkpoint_id != id || manifest.entries.len() != 1 {
        bail!("invalid checkpoint manifest for '{id}'");
    }
    Ok(manifest.entries.pop())
}

fn target_backup(
    root: &Path,
    id: &str,
    entry: &CheckpointEntry,
    max_bytes: u64,
) -> Result<Option<Vec<u8>>> {
    if !entry.existed {
        if entry.backup_filename.is_some() || entry.backup_sha256.is_some() {
            bail!("invalid checkpoint preimage");
        }
        return Ok(None);
    }
    let filename = entry
        .backup_filename
        .as_deref()
        .filter(|s| safe_name(s))
        .context("invalid checkpoint backup name")?;
    let path = root.join(id).join(filename);
    if fs::symlink_metadata(&path)?.len() > max_bytes {
        bail!("checkpoint backup exceeds size limit");
    }
    let backup = read_checkpoint_file(&path)?;
    if entry.backup_sha256.as_deref() != Some(file_digest(&backup).as_str()) {
        bail!("checkpoint backup digest mismatch for '{id}'");
    }
    Ok(Some(backup))
}

fn digest_edge(entry: &CheckpointEntry, reverse: bool) -> Result<(Option<&str>, Option<&str>)> {
    let before = match (entry.existed, entry.backup_sha256.as_deref()) {
        (true, Some(digest)) => Some(digest),
        (false, None) => None,
        _ => bail!("checkpoint has no verified pre-write digest"),
    };
    let after = match (entry.written_missing, entry.written_sha256.as_deref()) {
        (false, Some(digest)) => Some(digest),
        (true, None) => None,
        _ => bail!("checkpoint has no verified post-write digest"),
    };
    Ok(if reverse {
        (after, before)
    } else {
        (before, after)
    })
}

fn action_path(policy: &crate::WorkspaceSearchPolicy, action: &RecoveryAction) -> Result<PathBuf> {
    policy.resolve_path(Path::new(&action.path))
}

fn match_manifest_path(entry: &CheckpointEntry, path: &Path) -> Result<()> {
    let target = Path::new(&entry.target_path);
    validate_target(target)?;
    if !target.is_absolute() || lock_key(target) != lock_key(path) {
        bail!("checkpoint file no longer matches its recorded location");
    }
    confirm_location(target, path)
}

fn target_index(history: &[RecoveryAction], id: &str) -> Result<usize> {
    history
        .iter()
        .position(|a| !a.reverse && a.checkpoint_id == id)
        .with_context(|| format!("checkpoint '{id}' is not in this session"))
}

fn with_paths<T>(paths: &[PathBuf], f: impl FnOnce() -> Result<T>) -> Result<T> {
    match paths.split_first() {
        Some((path, rest)) => locked(&PATH_LOCKS, lock_key(path), || with_paths(rest, f)),
        None => f(),
    }
}

impl CheckpointManager {
    /// Plan against trace-authorized checkpoints. A continuous sequence of
    /// content identities is required from the chosen checkpoint to disk.
    pub fn preview_recovery(
        &self,
        workspace: &Path,
        history: &[RecoveryAction],
        targets: &[String],
    ) -> Result<Vec<RecoveryFile>> {
        self.with_root(|root| {
            let policy =
                SandboxPolicy::default_for_workspace(workspace)?.workspace_search_policy()?;
            let mut result = Vec::with_capacity(targets.len());
            for id in targets {
                let index = target_index(history, id)?;
                result.push(self.prepare(root, &policy, history, index)?.preview);
            }
            Ok(result)
        })
    }

    fn prepare(
        &self,
        root: &Path,
        policy: &crate::WorkspaceSearchPolicy,
        history: &[RecoveryAction],
        index: usize,
    ) -> Result<Prepared> {
        let action = &history[index];
        let mut prepared = Prepared {
            preview: RecoveryFile::new(action),
            path: PathBuf::new(),
            current: None,
            target: None,
        };
        let prepare = (|| -> Result<()> {
            let Some(entry) = load_entry(root, &action.checkpoint_id)? else {
                prepared
                    .preview
                    .finish("expired", "快照已过期或在此对话中不可用")?;
                return Ok(());
            };
            let path = action_path(policy, action)?;
            match_manifest_path(&entry, &path)?;
            prepared.path = path;
            prepared.target = target_backup(root, &action.checkpoint_id, &entry, self.max_bytes)?;
            if fs::symlink_metadata(&prepared.path).is_ok_and(|m| m.len() > self.max_bytes) {
                bail!("当前文件超过检查点容量限制");
            }
            prepared.current = read_state(&prepared.path)?;
            let actual = bytes(prepared.current.as_ref()).map(file_digest);
            prepared
                .preview
                .describe(bytes(prepared.current.as_ref()), prepared.target.as_deref());
            let (_, head) = digest_edge(&entry, false)?;
            let mut head = head.map(str::to_owned);
            prepared.preview.versions = 1;
            for later in &history[index + 1..] {
                let later_entry = load_entry(root, &later.checkpoint_id);
                // Retained manifests identify the actual file even when different
                // spellings or aliases were used in tool calls.
                let same_manifest_path = matches!(&later_entry, Ok(Some(e)) if lock_key(Path::new(&e.target_path)) == lock_key(&prepared.path));
                let same_action_path = action_path(policy, later)
                    .is_ok_and(|p| lock_key(&p) == lock_key(&prepared.path));
                if !same_manifest_path && !same_action_path && later.path != action.path {
                    continue;
                }
                let Some(later_entry) = later_entry? else {
                    prepared
                        .preview
                        .finish("expired", "版本链中有已过期的快照，无法确认连续改动")?;
                    return Ok(());
                };
                match_manifest_path(&later_entry, &prepared.path)?;
                let (before, after) = digest_edge(&later_entry, later.reverse)?;
                if head.as_deref() != before {
                    bail!("版本之间存在未记录的改动，无法安全覆盖当前文件");
                }
                head = after.map(str::to_owned);
                prepared.preview.versions += 1;
            }
            if actual != head {
                bail!("当前文件内容与最后记录版本不同，请先核对手动改动");
            }
            if bytes(prepared.current.as_ref()) == prepared.target.as_deref() {
                prepared.preview.finish("unchanged", "当前已是目标版本")?;
            } else if prepared
                .current
                .as_ref()
                .is_some_and(|state| state.permissions.readonly())
            {
                bail!("文件为只读，无法恢复");
            } else if prepared.target.is_none() {
                prepared
                    .preview
                    .finish("delete", "恢复到文件创建前，将删除此文件")?;
            } else {
                prepared
                    .preview
                    .finish("restore", "将恢复到选定检查点之前的内容")?;
            }
            Ok(())
        })();
        if let Err(error) = prepare {
            prepared.preview.finish("conflict", error.to_string())?;
        }
        Ok(prepared)
    }

    /// Re-plan under the same root and per-path locks as ordinary tool writes.
    /// Every mutation is staged first. A failure unwinds already applied files,
    /// using content checks to avoid overwriting concurrent external edits.
    pub fn apply_recovery(
        &self,
        workspace: &Path,
        history: &[RecoveryAction],
        selections: &[RecoverySelection],
    ) -> Result<Vec<RecoveryCommit>> {
        if selections.is_empty() {
            bail!("未选择要恢复的文件");
        }
        self.with_root(|root| {
            let policy =
                SandboxPolicy::default_for_workspace(workspace)?.workspace_search_policy()?;
            let mut paths = Vec::with_capacity(selections.len());
            let mut seen = HashSet::new();
            let mut indexes = Vec::new();
            for selected in selections {
                let index = target_index(history, &selected.checkpoint_id)?;
                let path = action_path(&policy, &history[index])?;
                if !seen.insert(lock_key(&path)) {
                    bail!("同一个文件只能选择一个目标版本");
                }
                paths.push(path);
                indexes.push(index);
            }
            let ordered_paths = paths.clone();
            paths.sort_by_key(|path| lock_key(path));
            with_paths(&paths, || {
                let mut prepared = Vec::new();
                let mut total_preimage_bytes = 0u64;
                for ((selected, index), expected_path) in
                    selections.iter().zip(indexes).zip(ordered_paths)
                {
                    let file = self.prepare(root, &policy, history, index)?;
                    if file.preview.token != selected.token {
                        bail!("恢复预览已变化，请重新预览：{}", file.preview.path);
                    }
                    if !file.preview.actionable() {
                        bail!("{}：{}", file.preview.path, file.preview.message);
                    }
                    if lock_key(&file.path) != lock_key(&expected_path) {
                        bail!("恢复文件位置已变化，请重新预览：{}", file.preview.path);
                    }
                    if file.preview.status != "unchanged" {
                        total_preimage_bytes = total_preimage_bytes.saturating_add(
                            bytes(file.current.as_ref()).map_or(0, |bytes| bytes.len() as u64),
                        );
                        if total_preimage_bytes > self.max_bytes {
                            bail!("所选文件超出检查点容量限制，请减少选择后重试");
                        }
                        prepared.push(file);
                    }
                }
                self.commit_recovery(root, prepared)
            })
        })
    }

    fn commit_recovery(&self, root: &Path, files: Vec<Prepared>) -> Result<Vec<RecoveryCommit>> {
        if files.is_empty() {
            return Ok(Vec::new());
        }
        let mut total_size = 0u64;
        let mut staged = Vec::new();
        for file in &files {
            let (id, pending, size) = self.stage_unpruned(
                root,
                &file.path,
                file.current.as_ref(),
                file.target.as_deref().map(file_digest),
                file.target.is_none(),
                &format!("恢复至 {} 之前", file.preview.checkpoint_id),
            )?;
            total_size = total_size.saturating_add(size);
            staged.push((id, pending));
        }
        if total_size > self.max_bytes || staged.len() > self.max_checkpoints {
            bail!("所选文件超出检查点容量限制，请减少选择后重试");
        }

        for (index, file) in files.iter().enumerate() {
            if let Err(error) =
                change_file(&file.path, file.current.as_ref(), file.target.as_deref())
            {
                let mut failures = Vec::new();
                // Include the failed write in the inspection: an OS replacement
                // failure can occur after it changed the destination.
                for rollback in (0..=index).rev() {
                    let prior = &files[rollback];
                    let rollback_result = (|| -> Result<()> {
                        let current = read_state(&prior.path)?;
                        if bytes(current.as_ref()) == bytes(prior.current.as_ref()) {
                            return Ok(());
                        }
                        confirm_bytes(
                            &prior.path,
                            prior.target.as_deref(),
                            bytes(current.as_ref()),
                        )?;
                        change_file(&prior.path, current.as_ref(), bytes(prior.current.as_ref()))?;
                        if let Some(before) = &prior.current {
                            fs::set_permissions(&prior.path, before.permissions.clone())?;
                        }
                        Ok(())
                    })();
                    if let Err(failure) = rollback_result {
                        failures.push(format!(
                            "{}（恢复备份 {}）：{failure}",
                            prior.preview.path, staged[rollback].0
                        ));
                    }
                }
                if failures.is_empty() {
                    return Err(error).context("恢复未完成，已撤销本批次此前的文件写入");
                }
                for (_, pending) in staged {
                    pending.keep();
                }
                bail!(
                    "恢复失败：{error}；部分文件无法自动撤销，已保留原始备份：{}",
                    failures.join("；")
                );
            }
        }

        let protected: Vec<_> = staged.iter().map(|(id, _)| id.as_str()).collect();
        // Restoration is already committed; a retention cleanup failure must
        // not masquerade as a failed restore. The next write can prune again.
        if let Err(error) = self.prune_protected(root, &protected, total_size) {
            eprintln!("checkpoint retention cleanup after recovery: {error}");
        }
        Ok(files
            .into_iter()
            .zip(staged)
            .map(|(file, (id, pending))| {
                pending.keep();
                RecoveryCommit {
                    checkpoint_id: file.preview.checkpoint_id,
                    recovery_checkpoint_id: id,
                    path: file.preview.path,
                }
            })
            .collect())
    }
}

fn change_file(path: &Path, current: Option<&FileState>, target: Option<&[u8]>) -> Result<()> {
    confirm_location(path, path)?;
    if let Some(target) = target {
        atomic_write(path, bytes(current), target, current)
    } else {
        let fresh = read_state(path)?;
        confirm_bytes(path, bytes(current), bytes(fresh.as_ref()))?;
        if fresh.is_some() {
            fs::remove_file(path).with_context(|| format!("cannot remove '{}'", path.display()))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture {
        workspace: PathBuf,
        manager: CheckpointManager,
    }

    impl Fixture {
        fn new() -> Self {
            let workspace = std::env::temp_dir().join(new_id("lizi_recovery"));
            fs::create_dir(&workspace).unwrap();
            let manager = CheckpointManager::new(workspace.join(".lizi/checkpoints"));
            Self { workspace, manager }
        }

        fn edit(&self, name: &str, before: Option<&[u8]>, after: &[u8]) -> RecoveryAction {
            let checkpoint_id = self
                .manager
                .write_checked(&self.workspace.join(name), before, after, "test")
                .unwrap();
            RecoveryAction {
                checkpoint_id,
                path: name.into(),
                reason: "test".into(),
                time: Utc::now().to_rfc3339(),
                reverse: false,
            }
        }

        fn preview(
            &self,
            history: &[RecoveryAction],
            target: &[&RecoveryAction],
        ) -> Vec<RecoveryFile> {
            let ids: Vec<_> = target
                .iter()
                .map(|action| action.checkpoint_id.clone())
                .collect();
            self.manager
                .preview_recovery(&self.workspace, history, &ids)
                .unwrap()
        }

        fn apply(
            &self,
            history: &[RecoveryAction],
            files: &[RecoveryFile],
        ) -> Result<Vec<RecoveryCommit>> {
            let selected: Vec<_> = files
                .iter()
                .map(|file| RecoverySelection {
                    checkpoint_id: file.checkpoint_id.clone(),
                    token: file.token.clone(),
                })
                .collect();
            self.manager
                .apply_recovery(&self.workspace, history, &selected)
        }

        fn recovered(&self, commit: &RecoveryCommit) -> RecoveryAction {
            RecoveryAction {
                checkpoint_id: commit.recovery_checkpoint_id.clone(),
                path: commit.path.clone(),
                reason: "recovery".into(),
                time: Utc::now().to_rfc3339(),
                reverse: false,
            }
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.workspace);
        }
    }

    #[test]
    fn restores_selected_versions_directly_then_can_restore_a_later_version() {
        let fixture = Fixture::new();
        let a = fixture.workspace.join("main.txt");
        let b = fixture.workspace.join("created.txt");
        fs::write(&a, b"18\r\n").unwrap();
        let first = fixture.edit("main.txt", Some(b"18\r\n"), b"24\r\n");
        let second = fixture.edit("main.txt", Some(b"24\r\n"), b"28\r\n");
        let added = fixture.edit("created.txt", None, b"new");
        let mut history = vec![first.clone(), second.clone(), added.clone()];
        let plan = fixture.preview(&history, &[&first, &added]);
        assert_eq!(plan[0].status, "restore");
        assert_eq!(plan[0].versions, 2);
        assert_eq!(plan[0].before.as_deref(), Some("28\r\n"));
        assert_eq!(plan[0].after.as_deref(), Some("18\r\n"));
        assert_eq!(plan[1].status, "delete");
        let commits = fixture.apply(&history, &plan[..1]).unwrap();
        assert_eq!(fs::read(&a).unwrap(), b"18\r\n");
        assert_eq!(fs::read(&b).unwrap(), b"new");
        history.push(fixture.recovered(&commits[0]));
        let plan = fixture.preview(&history, &[&second, &added]);
        let commits = fixture.apply(&history, &plan).unwrap();
        assert_eq!(fs::read(&a).unwrap(), b"24\r\n");
        assert!(!b.exists());
        history.extend(commits.iter().map(|commit| fixture.recovered(commit)));
        let redo = history.last().unwrap();
        let plan = fixture.preview(&history, &[redo]);
        assert_eq!(plan[0].status, "restore");
        fixture.apply(&history, &plan).unwrap();
        assert_eq!(fs::read(&b).unwrap(), b"new");
    }

    #[test]
    fn stale_preview_and_disconnected_history_are_blocked_before_any_write() {
        let fixture = Fixture::new();
        let a = fixture.workspace.join("a.txt");
        let b = fixture.workspace.join("b.txt");
        fs::write(&a, b"old").unwrap();
        fs::write(&b, b"old").unwrap();
        let first = fixture.edit("a.txt", Some(b"old"), b"a");
        let second = fixture.edit("b.txt", Some(b"old"), b"b");
        let mut history = vec![first.clone(), second.clone()];
        let plan = fixture.preview(&history, &[&first, &second]);
        fs::write(&b, b"manual").unwrap();
        assert!(fixture.apply(&history, &plan).is_err());
        assert_eq!(fs::read(&a).unwrap(), b"a");
        assert_eq!(fs::read(&b).unwrap(), b"manual");
        history.push(fixture.edit("b.txt", Some(b"manual"), b"later"));
        let plan = fixture.preview(&history, &[&second]);
        assert_eq!(plan[0].status, "conflict");
        assert_eq!(fs::read(&b).unwrap(), b"later");
    }

    #[test]
    fn rejects_expired_and_forged_outside_paths() {
        let fixture = Fixture::new();
        let a = fixture.workspace.join("a.txt");
        fs::write(&a, b"old").unwrap();
        let first = fixture.edit("a.txt", Some(b"old"), b"new");
        let mut forged = first.clone();
        forged.path = "../outside.txt".into();
        let result = fixture.preview(&[forged.clone()], &[&forged]);
        assert_eq!(result[0].status, "conflict");
        fs::remove_dir_all(fixture.manager.checkpoints_root.join(&first.checkpoint_id)).unwrap();
        let result = fixture.preview(&[first.clone()], &[&first]);
        assert_eq!(result[0].status, "expired");
        assert_eq!(fs::read(&a).unwrap(), b"new");
    }

    #[cfg(windows)]
    #[test]
    fn second_file_locked_unwinds_first_file_without_leaving_recovery_snapshots() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};
        let fixture = Fixture::new();
        let a = fixture.workspace.join("a.txt");
        let b = fixture.workspace.join("b.txt");
        fs::write(&a, b"old").unwrap();
        fs::write(&b, b"old").unwrap();
        let first = fixture.edit("a.txt", Some(b"old"), b"new-a");
        let second = fixture.edit("b.txt", Some(b"old"), b"new-b");
        let history = vec![first.clone(), second.clone()];
        let plan = fixture.preview(&history, &[&first, &second]);
        let locked = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&b)
            .unwrap();
        assert!(fixture.apply(&history, &plan).is_err());
        drop(locked);
        assert_eq!(fs::read(a).unwrap(), b"new-a");
        assert_eq!(fs::read(b).unwrap(), b"new-b");
        assert_eq!(
            fs::read_dir(&fixture.manager.checkpoints_root)
                .unwrap()
                .count(),
            2
        );
    }
}

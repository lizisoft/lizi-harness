use crate::path_policy::normalize_lexical;
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Utc};
use lizi_protocol::new_id;
use ring::digest::{digest, SHA256};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions, Permissions};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, Weak};

mod recovery;
pub use recovery::{RecoveryAction, RecoveryCommit, RecoveryFile, RecoverySelection};

const MAX_CHECKPOINTS: usize = 50;
const MAX_CHECKPOINT_BYTES: u64 = 50 * 1024 * 1024;

type LockTable = LazyLock<Mutex<HashMap<PathBuf, Weak<Mutex<()>>>>>;
static PATH_LOCKS: LockTable = LazyLock::new(Default::default);
static CHECKPOINT_LOCKS: LockTable = LazyLock::new(Default::default);

/// Content identity used by file version tracking and guarded rewind.
pub fn file_digest(data: &[u8]) -> String {
    let mut hex = String::with_capacity(64);
    for byte in digest(&SHA256, data).as_ref() {
        write!(hex, "{byte:02x}").expect("writing to a String cannot fail");
    }
    hex
}

/// Serialize threads and subagents in this harness that operate on the same path.
pub fn with_path_lock<T>(path: &Path, f: impl FnOnce() -> Result<T>) -> Result<T> {
    let path = resolve_target(path)?;
    locked(&PATH_LOCKS, lock_key(&path), f)
}

fn locked<T>(table: &LockTable, key: PathBuf, f: impl FnOnce() -> Result<T>) -> Result<T> {
    let lock = {
        let mut locks = table
            .lock()
            .map_err(|_| anyhow!("file lock table poisoned"))?;
        locks.retain(|_, lock| lock.strong_count() != 0);
        match locks.get(&key).and_then(Weak::upgrade) {
            Some(lock) => lock,
            None => {
                let lock = Arc::new(Mutex::new(()));
                locks.insert(key, Arc::downgrade(&lock));
                lock
            }
        }
    };
    let _guard = lock.lock().map_err(|_| anyhow!("file lock poisoned"))?;
    f()
}

fn lock_key(path: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        PathBuf::from(path.to_string_lossy().replace('/', "\\").to_lowercase())
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
    }
}

fn resolve_target(path: &Path) -> Result<PathBuf> {
    let absolute = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let absolute = normalize_lexical(&absolute);
    let mut missing = Vec::new();
    let mut current = absolute.as_path();
    loop {
        match fs::symlink_metadata(current) {
            Ok(_) => {
                let mut canonical = current
                    .canonicalize()
                    .with_context(|| format!("cannot resolve '{}'", current.display()))?;
                canonical.extend(missing.into_iter().rev());
                return Ok(canonical);
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                missing.push(
                    current
                        .file_name()
                        .context("missing path has no filename")?,
                );
                current = current.parent().context("missing path has no parent")?;
            }
            Err(error) => {
                return Err(error)
                    .with_context(|| format!("cannot inspect '{}'", current.display()))
            }
        }
    }
}

#[derive(Serialize, Deserialize)]
struct CheckpointManifest {
    checkpoint_id: String,
    reason: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    created_at: Option<DateTime<Utc>>,
    entries: Vec<CheckpointEntry>,
}

#[derive(Serialize, Deserialize)]
struct CheckpointEntry {
    target_path: String,
    existed: bool,
    backup_filename: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    backup_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    written_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    written_missing: bool,
}

struct FileState {
    bytes: Vec<u8>,
    permissions: Permissions,
}

fn read_state(path: &Path) -> Result<Option<FileState>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => {
            return Err(error).with_context(|| format!("cannot inspect '{}'", path.display()))
        }
    };
    if !metadata.is_file() {
        bail!("'{}' is not a regular file", path.display());
    }
    let bytes = fs::read(path).with_context(|| format!("cannot read '{}'", path.display()))?;
    Ok(Some(FileState {
        bytes,
        permissions: metadata.permissions(),
    }))
}

fn bytes(state: Option<&FileState>) -> Option<&[u8]> {
    state.map(|state| state.bytes.as_slice())
}

fn confirm_bytes(path: &Path, expected: Option<&[u8]>, current: Option<&[u8]>) -> Result<()> {
    if current != expected {
        let describe = |data: Option<&[u8]>| {
            data.map(file_digest)
                .unwrap_or_else(|| "missing file".into())
        };
        bail!(
            "file changed on disk: '{}' (expected {}, found {}). Read the current version and retry",
            path.display(),
            describe(expected),
            describe(current)
        );
    }
    Ok(())
}

fn confirm_location(original: &Path, resolved: &Path) -> Result<()> {
    if lock_key(&resolve_target(original)?) != lock_key(resolved) {
        bail!(
            "file changed location on disk: '{}'. Resolve the path again",
            original.display()
        );
    }
    Ok(())
}

fn validate_target(path: &Path) -> Result<()> {
    if path.file_name().is_none() {
        bail!("a checkpoint requires a file path");
    }
    #[cfg(windows)]
    for component in path.components() {
        if let Component::Normal(part) = component {
            let part = part.to_string_lossy();
            if part.contains(':') || part.ends_with(['.', ' ']) {
                bail!("unsupported Windows file path '{}'", path.display());
            }
        }
    }
    Ok(())
}

/// Per-session pre-write snapshots with content-checked rewind.
#[derive(Debug, Clone)]
pub struct CheckpointManager {
    checkpoints_root: PathBuf,
    max_checkpoints: usize,
    max_bytes: u64,
}

impl CheckpointManager {
    pub fn new(checkpoints_root: impl AsRef<Path>) -> Self {
        Self {
            checkpoints_root: checkpoints_root.as_ref().to_path_buf(),
            max_checkpoints: MAX_CHECKPOINTS,
            max_bytes: MAX_CHECKPOINT_BYTES,
        }
    }

    /// A standalone snapshot can be inspected or captured as a fixture.
    /// Rewind requires a checkpoint written by write_checked.
    pub fn snapshot_file(&self, target_path: &Path, reason: &str) -> Result<String> {
        validate_target(target_path)?;
        let path = resolve_target(target_path)?;
        self.with_root(|root| {
            with_path_lock(&path, || {
                confirm_location(target_path, &path)?;
                let before = read_state(&path)?;
                let (id, checkpoint) =
                    self.stage_checkpoint(root, &path, before.as_ref(), None, reason)?;
                checkpoint.keep();
                Ok(id)
            })
        })
    }

    /// Commit only if disk still contains exactly the bytes the caller checked.
    /// The checkpoint exists before the replacement is published.
    pub fn write_checked(
        &self,
        target_path: &Path,
        expected: Option<&[u8]>,
        new_bytes: &[u8],
        reason: &str,
    ) -> Result<String> {
        validate_target(target_path)?;
        let path = resolve_target(target_path)?;
        self.with_root(|root| {
            with_path_lock(&path, || {
                confirm_location(target_path, &path)?;
                let before = read_state(&path)?;
                confirm_bytes(&path, expected, bytes(before.as_ref()))?;
                let (id, checkpoint) = self.stage_checkpoint(
                    root,
                    &path,
                    before.as_ref(),
                    Some(file_digest(new_bytes)),
                    reason,
                )?;
                atomic_write(&path, expected, new_bytes, before.as_ref())?;
                checkpoint.keep();
                Ok(id)
            })
        })
    }

    pub fn rewind(&self, checkpoint_id: &str) -> Result<usize> {
        if !safe_name(checkpoint_id) {
            bail!("invalid checkpoint id");
        }
        self.with_root(|root| {
            let folder = root.join(checkpoint_id);
            let path = folder.join("manifest.json");
            let raw = read_checkpoint_file(&path)
                .with_context(|| format!("checkpoint '{checkpoint_id}' not found or unreadable"))?;
            let manifest: CheckpointManifest = serde_json::from_slice(&raw)?;
            if manifest.checkpoint_id != checkpoint_id || manifest.entries.len() != 1 {
                bail!("invalid checkpoint manifest for '{checkpoint_id}'");
            }
            let entry = &manifest.entries[0];
            let expected_written = entry.written_sha256.as_deref();
            if expected_written.is_none() && !entry.written_missing {
                bail!(
                    "checkpoint '{checkpoint_id}' has no recorded post-write digest. Review the backup and restore it manually"
                );
            }
            let path = Path::new(&entry.target_path);
            if !path.is_absolute() {
                bail!("checkpoint target must be an absolute path");
            }
            validate_target(path)?;
            with_path_lock(path, || {
                confirm_location(path, path)?;
                let current = read_state(path)?;
                let actual = bytes(current.as_ref()).map(file_digest);
                if actual.as_deref() != expected_written {
                    bail!(
                        "rewind conflict: '{}' changed after checkpoint '{checkpoint_id}' (expected {}, found {}). Review the current file before restoring",
                        path.display(),
                        expected_written.unwrap_or("missing file"),
                        actual.as_deref().unwrap_or("missing file")
                    );
                }
                if entry.existed {
                    let backup = entry
                        .backup_filename
                        .as_deref()
                        .filter(|name| safe_name(name))
                        .context("checkpoint backup filename is missing or invalid")?;
                    let backup = read_checkpoint_file(&folder.join(backup))?;
                    if entry.backup_sha256.as_deref() != Some(file_digest(&backup).as_str()) {
                        bail!("checkpoint backup digest mismatch for '{checkpoint_id}'");
                    }
                    atomic_write(path, bytes(current.as_ref()), &backup, current.as_ref())?;
                } else {
                    confirm_location(path, path)?;
                    let final_state = read_state(path)?;
                    confirm_bytes(path, bytes(current.as_ref()), bytes(final_state.as_ref()))?;
                    if final_state.is_some() {
                        fs::remove_file(path)
                            .with_context(|| format!("cannot remove '{}'", path.display()))?;
                    }
                }
                Ok(1)
            })
        })
    }

    fn with_root<T>(&self, f: impl FnOnce(&Path) -> Result<T>) -> Result<T> {
        let root = resolve_target(&self.checkpoints_root)?;
        locked(&CHECKPOINT_LOCKS, lock_key(&root), || {
            confirm_location(&self.checkpoints_root, &root)?;
            f(&root)
        })
    }

    fn stage_checkpoint(
        &self,
        root: &Path,
        path: &Path,
        before: Option<&FileState>,
        written_sha256: Option<String>,
        reason: &str,
    ) -> Result<(String, CheckpointDirectory)> {
        let (id, pending, size) =
            self.stage_unpruned(root, path, before, written_sha256, false, reason)?;
        self.prune(root, &id, size)?;
        Ok((id, pending))
    }

    fn stage_unpruned(
        &self,
        root: &Path,
        path: &Path,
        before: Option<&FileState>,
        written_sha256: Option<String>,
        written_missing: bool,
        reason: &str,
    ) -> Result<(String, CheckpointDirectory, u64)> {
        self.stage_unpruned_bytes(
            root,
            path,
            bytes(before),
            written_sha256,
            written_missing,
            reason,
        )
    }

    fn stage_unpruned_bytes(
        &self,
        root: &Path,
        path: &Path,
        before: Option<&[u8]>,
        written_sha256: Option<String>,
        written_missing: bool,
        reason: &str,
    ) -> Result<(String, CheckpointDirectory, u64)> {
        let id = new_id("cp");
        let backup_filename = before.map(|_| "file_0.bak");
        let manifest = CheckpointManifest {
            checkpoint_id: id.clone(),
            reason: reason.into(),
            created_at: Some(Utc::now()),
            entries: vec![CheckpointEntry {
                target_path: path
                    .to_str()
                    .context("checkpoint target is not valid Unicode")?
                    .into(),
                existed: before.is_some(),
                backup_filename: backup_filename.map(str::to_owned),
                backup_sha256: before.map(file_digest),
                written_sha256,
                written_missing,
            }],
        };
        let manifest = serde_json::to_vec_pretty(&manifest)?;
        let size = manifest.len() as u64 + before.map_or(0, |data| data.len() as u64);
        if size > self.max_bytes || self.max_checkpoints == 0 {
            bail!("checkpoint exceeds the configured checkpoint retention limit");
        }
        fs::create_dir_all(root)?;
        let folder = root.join(&id);
        fs::create_dir(&folder)?;
        let pending = CheckpointDirectory(Some(folder.clone()));
        if let (Some(name), Some(before)) = (backup_filename, before) {
            write_new(&folder.join(name), before, None)?;
        }
        write_new(&folder.join("manifest.json"), &manifest, None)?;
        Ok((id, pending, size))
    }

    /// Prepare all file checkpoints before the first approved mutation.
    /// Uncommitted entries are removed when the batch exits, while completed
    /// entries survive even if a later file fails or the receipt cannot be sent.
    pub(crate) fn with_reviewed_batch<T>(
        &self,
        workspace: &Path,
        changes: &[crate::PendingChange],
        publish: impl FnOnce(&mut ReviewedBatch) -> Result<T>,
    ) -> Result<T> {
        let files: Vec<_> = changes
            .iter()
            .filter(|change| change.kind.is_file())
            .collect();
        if files.len() > self.max_checkpoints {
            bail!("approved command exceeds the checkpoint count limit");
        }
        if files.is_empty() {
            return publish(&mut ReviewedBatch::default());
        }
        self.with_root(|root| {
            let mut batch = ReviewedBatch::default();
            let mut total = 0u64;
            for change in files {
                let target = workspace.join(&change.path);
                validate_target(&target)?;
                confirm_location(&target, &target)?;
                let (id, pending, size) = self.stage_unpruned_bytes(
                    root,
                    &target,
                    change.before.as_deref(),
                    change.after.as_deref().map(file_digest),
                    change.kind == crate::ChangeKind::Delete,
                    "isolated command publication",
                )?;
                total = total
                    .checked_add(size)
                    .context("checkpoint batch size overflow")?;
                if total > self.max_bytes {
                    bail!("approved command exceeds the checkpoint byte limit");
                }
                batch.pending.insert(change.path.clone(), (id, pending));
            }
            let protected: Vec<_> = batch.pending.values().map(|(id, _)| id.as_str()).collect();
            self.prune_protected(root, &protected, total)?;
            publish(&mut batch)
        })
    }

    fn prune(&self, root: &Path, newest: &str, newest_size: u64) -> Result<()> {
        self.prune_protected(root, &[newest], newest_size)
    }

    fn prune_protected(&self, root: &Path, protected: &[&str], newest_size: u64) -> Result<()> {
        let mut old = Vec::new();
        for entry in fs::read_dir(root)? {
            let entry = entry?;
            let name = entry.file_name();
            let Some(name) = name.to_str() else { continue };
            if protected.contains(&name)
                || !name.starts_with("cp_")
                || !safe_name(name)
                || !entry.file_type()?.is_dir()
            {
                continue;
            }
            let folder = entry.path();
            if lock_key(&folder.canonicalize()?) != lock_key(&folder) {
                continue;
            }
            let size = fs::read_dir(&folder)?.try_fold(0u64, |size, entry| {
                let metadata = fs::symlink_metadata(entry?.path())?;
                Ok::<_, io::Error>(size.saturating_add(metadata.len()))
            })?;
            let created = fs::metadata(folder.join("manifest.json"))
                .and_then(|metadata| metadata.modified())
                .or_else(|_| entry.metadata()?.modified())?;
            old.push((created, folder, size));
        }
        old.sort_unstable();
        let mut count = old.len() + protected.len();
        let mut size = old
            .iter()
            .fold(newest_size, |size, entry| size.saturating_add(entry.2));
        for (_, folder, folder_size) in old {
            if count <= self.max_checkpoints && size <= self.max_bytes {
                break;
            }
            fs::remove_dir_all(&folder)
                .with_context(|| format!("cannot prune checkpoint '{}'", folder.display()))?;
            count -= 1;
            size = size.saturating_sub(folder_size);
        }
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct ReviewedBatch {
    pending: HashMap<PathBuf, (String, CheckpointDirectory)>,
}

impl ReviewedBatch {
    pub(crate) fn committed(
        &mut self,
        change: &crate::PendingChange,
        review: &crate::ExecReview,
    ) -> Result<()> {
        let checkpoint = if change.kind.is_file() {
            let (id, pending) = self
                .pending
                .remove(&change.path)
                .context("approved change has no staged checkpoint")?;
            pending.keep();
            Some(id)
        } else {
            None
        };
        (review.committed)(change.receipt(checkpoint))
    }
}

fn safe_name(name: &str) -> bool {
    !name.is_empty()
        && Path::new(name)
            .components()
            .all(|part| matches!(part, Component::Normal(_)))
        && name
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'_' | b'-' | b'.'))
        && !name.contains("..")
        && !name.ends_with('.')
}

fn read_checkpoint_file(path: &Path) -> Result<Vec<u8>> {
    confirm_location(path, path)?;
    if !fs::symlink_metadata(path)?.is_file() {
        bail!(
            "checkpoint member '{}' is not a regular file",
            path.display()
        );
    }
    fs::read(path).with_context(|| format!("cannot read checkpoint member '{}'", path.display()))
}

struct CheckpointDirectory(Option<PathBuf>);

impl CheckpointDirectory {
    fn keep(mut self) {
        self.0.take();
    }
}

impl Drop for CheckpointDirectory {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_dir_all(path);
        }
    }
}

fn write_new(path: &Path, bytes: &[u8], permissions: Option<Permissions>) -> Result<()> {
    let mut options = OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .with_context(|| format!("cannot stage '{}'", path.display()))?;
    let cleanup = StagedFile(Some(path.to_path_buf()));
    file.write_all(bytes)?;
    if let Some(permissions) = permissions {
        file.set_permissions(permissions)?;
    }
    file.sync_all()?;
    cleanup.keep();
    Ok(())
}

struct StagedFile(Option<PathBuf>);

impl StagedFile {
    fn keep(mut self) {
        self.0.take();
    }
}

impl Drop for StagedFile {
    fn drop(&mut self) {
        if let Some(path) = self.0.take() {
            let _ = fs::remove_file(path);
        }
    }
}

fn atomic_write(
    path: &Path,
    expected: Option<&[u8]>,
    new: &[u8],
    before: Option<&FileState>,
) -> Result<()> {
    let parent = path
        .parent()
        .context("cannot write a file without a parent directory")?;
    if before.is_some_and(|state| state.permissions.readonly()) {
        bail!("cannot update read-only file '{}'", path.display());
    }
    fs::create_dir_all(parent)?;
    confirm_location(path, path)?;
    let temporary = parent.join(new_id(".lizi-edit"));
    write_new(
        &temporary,
        new,
        before.map(|state| state.permissions.clone()),
    )?;
    let _cleanup = StagedFile(Some(temporary.clone()));

    // Recheck after I/O spent copying the checkpoint and writing the staged file.
    confirm_location(path, path)?;
    let current = read_state(path)?;
    confirm_bytes(path, expected, bytes(current.as_ref()))?;

    if before.is_some() {
        replace_existing(&temporary, path)
    } else {
        install_new(&temporary, path)
    }
    .with_context(|| format!("cannot publish edit to '{}'", path.display()))
}

#[cfg(not(windows))]
fn replace_existing(source: &Path, destination: &Path) -> Result<()> {
    // Require write access to the existing inode as well as the directory.
    let _writable = OpenOptions::new().write(true).open(destination)?;
    fs::rename(source, destination)?;
    Ok(())
}

#[cfg(not(windows))]
fn install_new(source: &Path, destination: &Path) -> Result<()> {
    // Both are in the same directory. A hard link publishes the whole file
    // without ever overwriting a path that appeared after the existence check.
    fs::hard_link(source, destination)?;
    Ok(())
}

#[cfg(windows)]
fn wide_path(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain([0]).collect()
}

#[cfg(windows)]
fn install_new(source: &Path, destination: &Path) -> Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_WRITE_THROUGH};
    let source = wide_path(source);
    let destination = wide_path(destination);
    // Both names live for the call. With no replace flag an existing target is protected.
    let moved = unsafe {
        MoveFileExW(
            source.as_ptr(),
            destination.as_ptr(),
            MOVEFILE_WRITE_THROUGH,
        )
    };
    if moved == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(())
}

#[cfg(windows)]
fn replace_existing(source: &Path, destination: &Path) -> Result<()> {
    use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;

    let preserved = destination.with_file_name(new_id(".lizi-replaced"));
    let source = wide_path(source);
    let target = wide_path(destination);
    let backup = wide_path(&preserved);
    // ReplaceFileW preserves the destination security attributes. Keeping a
    // displaced name also permits recovery from a partial filesystem failure.
    let replaced = unsafe {
        ReplaceFileW(
            target.as_ptr(),
            source.as_ptr(),
            backup.as_ptr(),
            0,
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if replaced != 0 {
        let _ = fs::remove_file(&preserved);
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if preserved.exists() {
        if !destination.exists() && install_new(&preserved, destination).is_ok() {
            return Err(error.into());
        }
        bail!(
            "Windows replacement failed ({error}); the original may be recovered from '{}'",
            preserved.display()
        );
    }
    Err(error.into())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Barrier;
    use std::time::{Duration, SystemTime};

    struct Fixture {
        root: PathBuf,
        manager: CheckpointManager,
    }

    impl Fixture {
        fn new() -> Self {
            let root = std::env::temp_dir().join(new_id("lizi_checkpoint_test"));
            fs::create_dir_all(&root).unwrap();
            let manager = CheckpointManager::new(root.join("checkpoints"));
            Self { root, manager }
        }

        fn membership(&self) -> Vec<String> {
            fs::read_dir(&self.manager.checkpoints_root)
                .unwrap()
                .map(|entry| entry.unwrap().file_name().into_string().unwrap())
                .collect()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    #[test]
    fn writes_and_rewinds_original_bytes() {
        let fixture = Fixture::new();
        let path = fixture.root.join("中文 文件.txt");
        let original = "\u{feff}备注\r\nflag=0\r\n".as_bytes();
        let updated = "\u{feff}备注\r\nflag=1\r\n".as_bytes();
        fs::write(&path, original).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, Permissions::from_mode(0o751)).unwrap();
        }
        let id = fixture
            .manager
            .write_checked(&path, Some(original), updated, "test")
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), updated);
        let checkpoint = fixture.manager.checkpoints_root.join(&id);
        assert_eq!(fs::read(checkpoint.join("file_0.bak")).unwrap(), original);
        assert_eq!(fixture.manager.rewind(&id).unwrap(), 1);
        assert_eq!(fs::read(&path).unwrap(), original);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o751
            );
        }
    }

    #[test]
    fn refuses_foreign_content_on_write_and_rewind() {
        let fixture = Fixture::new();
        let path = fixture.root.join("demo.txt");
        fs::write(&path, b"manual").unwrap();
        let conflict = fixture
            .manager
            .write_checked(&path, Some(b"old"), b"agent", "test")
            .unwrap_err();
        assert!(conflict.to_string().contains("file changed on disk"));
        assert_eq!(fs::read(&path).unwrap(), b"manual");
        assert!(!fixture.manager.checkpoints_root.exists());

        let id = fixture
            .manager
            .write_checked(&path, Some(b"manual"), b"agent", "test")
            .unwrap();
        fs::write(&path, b"manual revision").unwrap();
        let conflict = fixture.manager.rewind(&id).unwrap_err();
        assert!(conflict.to_string().contains("rewind conflict"));
        assert_eq!(fs::read(&path).unwrap(), b"manual revision");
    }

    #[test]
    fn new_nested_file_is_removed_only_if_unmodified() {
        let fixture = Fixture::new();
        let path = fixture.root.join("parent").join("new.txt");
        let id = fixture
            .manager
            .write_checked(&path, None, b"first", "test")
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"first");
        let conflict = fixture
            .manager
            .write_checked(&path, None, b"second", "test")
            .unwrap_err();
        assert!(conflict.to_string().contains("file changed on disk"));
        fs::write(&path, b"modified by user").unwrap();
        assert!(fixture.manager.rewind(&id).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"modified by user");
        fs::write(&path, b"first").unwrap();
        assert_eq!(fixture.manager.rewind(&id).unwrap(), 1);
        assert!(!path.exists());
    }

    #[test]
    fn legacy_snapshot_does_not_allow_unguarded_rewind() {
        let fixture = Fixture::new();
        let path = fixture.root.join("demo.txt");
        fs::write(&path, b"old").unwrap();
        let id = fixture.manager.snapshot_file(&path, "legacy").unwrap();
        fs::write(&path, b"manual").unwrap();
        let error = fixture.manager.rewind(&id).unwrap_err();
        assert!(error.to_string().contains("no recorded post-write digest"));
        assert_eq!(fs::read(&path).unwrap(), b"manual");
        let backup = fixture.manager.checkpoints_root.join(id).join("file_0.bak");
        assert_eq!(fs::read(backup).unwrap(), b"old");
    }

    #[test]
    fn concurrent_attempts_with_the_same_preimage_cannot_both_commit() {
        let fixture = Fixture::new();
        let path = fixture.root.join("demo.txt");
        fs::write(&path, b"old").unwrap();
        let other_manager = CheckpointManager::new(fixture.root.join("other_checkpoints"));
        let barrier = Barrier::new(2);

        let [left, right] = std::thread::scope(|scope| {
            let threads = [
                (&fixture.manager, b"left".as_slice()),
                (&other_manager, b"right".as_slice()),
            ]
            .map(|(manager, value)| {
                let path = &path;
                let barrier = &barrier;
                scope.spawn(move || {
                    barrier.wait();
                    manager.write_checked(path, Some(b"old"), value, "race")
                })
            });
            threads.map(|thread| thread.join().unwrap())
        });

        assert_ne!(left.is_ok(), right.is_ok());
        let result = fs::read(&path).unwrap();
        assert_eq!(
            result,
            if left.is_ok() {
                b"left".as_slice()
            } else {
                b"right".as_slice()
            }
        );
    }

    #[test]
    fn checkpoint_pruning_keeps_newest_with_count_and_byte_caps() {
        let mut fixture = Fixture::new();
        fixture.manager.max_checkpoints = 2;
        let path = fixture.root.join("demo.txt");
        let initial = vec![b'a'; 512];
        fs::write(&path, &initial).unwrap();
        let oldest = fixture.manager.snapshot_file(&path, "oldest").unwrap();
        let first_manifest = fixture
            .manager
            .checkpoints_root
            .join(&oldest)
            .join("manifest.json");
        OpenOptions::new()
            .write(true)
            .open(first_manifest)
            .unwrap()
            .set_times(
                fs::FileTimes::new()
                    .set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000)),
            )
            .unwrap();
        let kept = fixture.manager.snapshot_file(&path, "kept").unwrap();
        let newest = fixture.manager.snapshot_file(&path, "newest").unwrap();
        let membership = fixture.membership();
        assert_eq!(membership.len(), 2);
        assert!(membership.contains(&kept));
        assert!(membership.contains(&newest));

        fixture.manager.max_bytes = 1400;
        let latest = fixture
            .manager
            .write_checked(&path, Some(&initial), b"new", "bytes")
            .unwrap();
        assert_eq!(fixture.membership(), vec![latest]);
        fixture.manager.max_bytes = 1;
        assert!(fixture
            .manager
            .write_checked(&path, Some(b"new"), b"blocked", "bytes")
            .is_err());
        assert_eq!(fs::read(&path).unwrap(), b"new");
    }

    #[cfg(windows)]
    #[test]
    fn windows_in_use_destination_keeps_content_and_cleans_aborted_snapshot() {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{FILE_SHARE_READ, FILE_SHARE_WRITE};

        let fixture = Fixture::new();
        let path = fixture.root.join("locked.txt");
        fs::write(&path, b"old").unwrap();
        let reader = OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(&path)
            .unwrap();
        let failure = fixture
            .manager
            .write_checked(&path, Some(b"old"), b"new content", "locked");
        assert!(failure.is_err());
        assert_eq!(fs::read(&path).unwrap(), b"old");
        assert!(fixture.membership().is_empty());
        assert!(!fs::read_dir(&fixture.root)
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| entry.file_name().to_string_lossy().starts_with(".lizi-")));
        drop(reader);
        fixture
            .manager
            .write_checked(&path, Some(b"old"), b"new content", "unlocked")
            .unwrap();
    }
}

//! A command receives a disposable, plain-file projection of the project.
//! The original ACLs/mounts are never changed. Private and linked files are
//! omitted, and successful commands are reconciled against their initial
//! content before publishing normal project-file changes.
use crate::checkpoint::ReviewedBatch;
use crate::review::check_cancelled;
use crate::{ChangeKind, ExecReview, PendingChange};
use anyhow::{bail, Context, Result};
use ring::digest::{digest, Context as Digest, SHA256};
use std::collections::BTreeMap;
use std::fs::{self, File, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

const MAX_REVIEW_CHANGES: usize = 40;
const MAX_REVIEW_FILE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_REVIEW_BATCH_BYTES: u64 = 32 * 1024 * 1024;

#[derive(Clone, PartialEq, Eq)]
enum Node {
    Directory,
    File(Vec<u8>),
}

pub(crate) struct WorkspaceCopy {
    original: PathBuf,
    original_identity: same_file::Handle,
    root: PathBuf,
    root_identity: same_file::Handle,
    project: PathBuf,
    scratch: PathBuf,
    initial: BTreeMap<PathBuf, Node>,
}

impl WorkspaceCopy {
    pub(crate) fn new(
        original: &Path,
        create_root: impl FnOnce(&Path) -> Result<()>,
    ) -> Result<Self> {
        let original = original
            .canonicalize()
            .context("cannot resolve isolated project")?;
        crate::path_policy::deny_private_components(&original, true)?;
        let temporary = std::env::temp_dir().canonicalize()?;
        if temporary.starts_with(&original) {
            bail!(
                "strict isolation cannot copy a project containing the system temporary directory"
            );
        }
        let root = temporary.join(lizi_protocol::new_id("lizi-isolation"));
        let original_identity = same_file::Handle::from_path(&original)?;
        create_root(&root)?;
        let root_identity = same_file::Handle::from_path(&root)?;
        let project = root.join("project");
        let scratch = root.join("home");
        let mut copy = Self {
            original,
            original_identity,
            root,
            root_identity,
            project,
            scratch,
            initial: BTreeMap::new(),
        };
        fs::create_dir(&copy.project)?;
        fs::create_dir(&copy.scratch)?;
        fs::create_dir(copy.scratch.join("temp"))?;
        // These directories prevent programs from falling back to the host
        // profile when asked for an application or temporary directory.
        for name in ["local", "roaming", "documents"] {
            fs::create_dir(copy.scratch.join(name))?;
        }
        visit(
            &copy.original,
            Path::new(""),
            Some(&copy.project),
            &mut copy.initial,
        )?;
        Ok(copy)
    }

    pub(crate) fn project(&self) -> &Path {
        &self.project
    }
    pub(crate) fn scratch(&self) -> &Path {
        &self.scratch
    }
    #[cfg(windows)]
    pub(crate) fn original(&self) -> &Path {
        &self.original
    }

    /// Called only once the whole isolated process tree has exited.
    pub(crate) fn publish(&self) -> Result<()> {
        self.publish_internal(None, &AtomicBool::new(false))
    }

    pub(crate) fn publish_reviewed(
        &self,
        review: &ExecReview,
        cancelled: &AtomicBool,
    ) -> Result<()> {
        self.publish_internal(Some(review), cancelled)
    }

    fn publish_internal(&self, review: Option<&ExecReview>, cancelled: &AtomicBool) -> Result<()> {
        check_cancelled(cancelled)?;
        self.check_original()?;
        if linked(&fs::symlink_metadata(&self.root)?)
            || linked(&fs::symlink_metadata(&self.project)?)
        {
            bail!("isolated command replaced its staging project directory");
        }
        let mut after = BTreeMap::new();
        visit(&self.project, Path::new(""), None, &mut after)?;
        let changes: Vec<_> = self
            .initial
            .keys()
            .chain(after.keys())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .filter(|path| self.initial.get(*path) != after.get(*path))
            .collect();

        self.preflight(&changes, &after)?;
        if changes.is_empty() {
            return Ok(());
        }
        if let Some(review) = review {
            let pending = self.review_candidates(&changes, &after, cancelled)?;
            check_cancelled(cancelled)?;
            if !(review.approve)(&pending, cancelled)? {
                bail!("isolated command project changes were declined; no files were published");
            }
            check_cancelled(cancelled)?;
            // A user can edit the original while reviewing the diff. Validate
            // the entire proposal again before reserving checkpoints.
            self.preflight(&changes, &after)?;
            review
                .checkpoints
                .with_reviewed_batch(&self.original, &pending, |batch| {
                    let publication = ReviewedPublication {
                        review,
                        pending: &pending,
                        batch,
                    };
                    self.apply_changes(&changes, &after, Some(publication), cancelled)
                })
        } else {
            self.apply_changes(&changes, &after, None, cancelled)
        }
    }

    fn preflight(&self, changes: &[&PathBuf], after: &BTreeMap<PathBuf, Node>) -> Result<()> {
        // Complete preflight before performing the first mutation. A skipped
        // symlink, hardlink, or private path cannot be published by replacing it.
        for path in changes {
            self.check_destination(path, self.initial.get(*path))?;
            if matches!(self.initial.get(*path), Some(Node::Directory))
                && after.get(*path).is_none()
            {
                // Detect omitted or concurrently added children before making
                // any deletions. Removing a directory cannot erase unseen data.
                for entry in fs::read_dir(self.original.join(path))? {
                    let child = path.join(entry?.file_name());
                    if !self.initial.contains_key(&child) || after.contains_key(&child) {
                        bail!("cannot remove directory '{}' containing excluded or concurrent project content", path.display());
                    }
                }
            }
            if matches!(self.initial.get(*path), Some(Node::File(_)))
                && fs::metadata(self.original.join(path))?
                    .permissions()
                    .readonly()
            {
                bail!("cannot change read-only project file '{}'", path.display());
            }
            if let (Some(before), Some(now)) = (self.initial.get(*path), after.get(*path)) {
                if matches!(
                    (before, now),
                    (Node::File(_), Node::Directory) | (Node::Directory, Node::File(_))
                ) {
                    bail!(
                        "isolated command changed the file type at '{}'; publication refused",
                        path.display()
                    );
                }
            }
        }
        Ok(())
    }

    fn review_candidates(
        &self,
        changes: &[&PathBuf],
        after: &BTreeMap<PathBuf, Node>,
        cancelled: &AtomicBool,
    ) -> Result<Vec<PendingChange>> {
        if changes.len() > MAX_REVIEW_CHANGES {
            bail!("isolated command produced {} changes; reviewed publication is limited to {MAX_REVIEW_CHANGES} paths; no changes were published", changes.len());
        }
        let mut total = 0u64;
        let mut pending = Vec::with_capacity(changes.len());
        for path in changes {
            check_cancelled(cancelled)?;
            let before = self.initial.get(*path);
            let now = after.get(*path);
            let kind = match (before, now) {
                (None, Some(Node::File(_))) => ChangeKind::Create,
                (Some(Node::File(_)), Some(Node::File(_))) => ChangeKind::Modify,
                (Some(Node::File(_)), None) => ChangeKind::Delete,
                (None, Some(Node::Directory)) => ChangeKind::CreateDirectory,
                (Some(Node::Directory), None) => ChangeKind::RemoveDirectory,
                _ => bail!("unsupported reviewed file type change '{}'", path.display()),
            };
            let before = read_candidate(&self.original, path, before, &mut total)?;
            let after = read_candidate(&self.project, path, now, &mut total)?;
            pending.push(PendingChange {
                path: (*path).clone(),
                kind,
                before,
                after,
            });
        }
        Ok(pending)
    }

    fn apply_changes(
        &self,
        changes: &[&PathBuf],
        after: &BTreeMap<PathBuf, Node>,
        mut reviewed: Option<ReviewedPublication<'_>>,
        cancelled: &AtomicBool,
    ) -> Result<()> {
        check_cancelled(cancelled)?;
        let recovery = if changes
            .iter()
            .any(|path| matches!(self.initial.get(*path), Some(Node::File(_))))
        {
            Some(RecoveryArea::new(&self.original)?)
        } else {
            None
        };
        let result = (|| -> Result<()> {
            // Create parents first and remove empty directories last.
            for rel in changes
                .iter()
                .filter(|path| matches!(after.get(**path), Some(Node::Directory)))
            {
                check_cancelled(cancelled)?;
                let _parents = self.lock_parents(rel)?;
                self.check_destination(rel, self.initial.get(*rel))?;
                fs::create_dir(self.original.join(rel))?;
                if let Some(publication) = reviewed.as_mut() {
                    publication.committed(rel)?;
                }
            }
            for rel in changes
                .iter()
                .filter(|path| matches!(after.get(**path), Some(Node::File(_))))
            {
                check_cancelled(cancelled)?;
                let target = self.original.join(rel);
                crate::with_path_lock(&target, || {
                    check_cancelled(cancelled)?;
                    let _parents = self.lock_parents(rel)?;
                    self.check_destination(rel, self.initial.get(*rel))?;
                    let source = self.project.join(rel);
                    let parent = target.parent().context("isolated file has no parent")?;
                    let staging_parent = if self.initial.contains_key(*rel) {
                        &recovery
                            .as_ref()
                            .context("missing private recovery area")?
                            .path
                    } else {
                        parent
                    };
                    let temp = staging_parent.join(lizi_protocol::new_id(".lizi-native-publish-"));
                    let result = (|| -> Result<()> {
                        let mut new_file = OpenOptions::new()
                            .create_new(true)
                            .write(true)
                            .open(&temp)?;
                        if let Some(publication) = reviewed.as_ref() {
                            new_file.write_all(
                                publication
                                    .change(rel)?
                                    .after
                                    .as_deref()
                                    .context("approved write has no new bytes")?,
                            )?;
                        } else {
                            io::copy(&mut open_regular(&source, &self.project)?, &mut new_file)?;
                        }
                        #[cfg(unix)]
                        {
                            use std::os::unix::fs::PermissionsExt;
                            let mode = fs::metadata(&source)?.permissions().mode() & 0o777;
                            new_file.set_permissions(fs::Permissions::from_mode(mode))?;
                        }
                        new_file.flush()?;
                        new_file.sync_all()?;
                        drop(new_file);
                        check_cancelled(cancelled)?;
                        if let Some(Node::File(expected)) = self.initial.get(*rel) {
                            let permissions = fs::metadata(&target)?.permissions();
                            if permissions.readonly() {
                                bail!("cannot update read-only project file '{}'", rel.display());
                            }
                            fs::set_permissions(&temp, permissions)?;
                            self.check_destination(rel, self.initial.get(*rel))?;
                            let area =
                                recovery.as_ref().context("missing private recovery area")?;
                            let saved = area.reserve(rel)?;
                            replace_with_backup(&temp, &target, &saved)?;
                            if hash(&saved, &area.path)? != *expected {
                                // The file changed between the last precondition and
                                // the atomic replacement. Preserve the displaced
                                // version and restore it only if our own newly
                                // installed file is still in place.
                                if let Some(Node::File(installed)) = after.get(*rel) {
                                    if hash(&target, &self.original)
                                        .is_ok_and(|current| current == *installed)
                                    {
                                        let displaced = area.reserve(rel)?;
                                        replace_with_backup(&saved, &target, &displaced)?;
                                    }
                                }
                                bail!("project file '{}' changed during publication; displaced content retained in '{}'",
                                rel.display(), area.path.display());
                            }
                        } else {
                            install_new(&temp, &target)?;
                        }
                        Ok(())
                    })();
                    let _ = fs::remove_file(&temp);
                    result
                })?;
                if let Some(publication) = reviewed.as_mut() {
                    publication.committed(rel)?;
                }
            }
            for rel in changes.iter().filter(|path| {
                after.get(**path).is_none()
                    && matches!(self.initial.get(**path), Some(Node::File(_)))
            }) {
                check_cancelled(cancelled)?;
                let target = self.original.join(rel);
                crate::with_path_lock(&target, || {
                    check_cancelled(cancelled)?;
                    let _parents = self.lock_parents(rel)?;
                    self.check_destination(rel, self.initial.get(*rel))?;
                    let area = recovery.as_ref().context("missing private recovery area")?;
                    let saved = area.reserve(rel)?;
                    move_noreplace(&target, &saved)?;
                    if let Some(Node::File(expected)) = self.initial.get(*rel) {
                        if hash(&saved, &area.path)? != *expected {
                            let _ = move_noreplace(&saved, &target);
                            bail!("project file '{}' changed during deletion; displaced content retained in '{}'",
                            rel.display(), area.path.display());
                        }
                    }
                    Ok(())
                })?;
                if let Some(publication) = reviewed.as_mut() {
                    publication.committed(rel)?;
                }
            }
            for rel in changes.iter().rev().filter(|path| {
                after.get(**path).is_none()
                    && matches!(self.initial.get(**path), Some(Node::Directory))
            }) {
                check_cancelled(cancelled)?;
                let _parents = self.lock_parents(rel)?;
                self.check_destination(rel, self.initial.get(*rel))?;
                fs::remove_dir(self.original.join(rel)).with_context(|| {
                    format!(
                        "cannot remove directory '{}' containing untracked or concurrent changes",
                        rel.display()
                    )
                })?;
                if let Some(publication) = reviewed.as_mut() {
                    publication.committed(rel)?;
                }
            }
            Ok(())
        })();
        match result {
            Ok(()) => {
                if let Some(area) = recovery {
                    area.remove()?;
                }
                Ok(())
            }
            Err(error) => {
                if let Some(area) = recovery {
                    if fs::read_dir(&area.path).is_ok_and(|mut entries| entries.next().is_none()) {
                        let _ = area.remove();
                        return Err(error).context("isolated publication stopped before an original was displaced; earlier creations may have been published");
                    }
                    return Err(error).with_context(|| format!(
                        "publication may have applied earlier changes; preserved original files are in '{}'", area.path.display()));
                }
                Err(error)
            }
        }
    }

    fn check_original(&self) -> Result<()> {
        if same_file::Handle::from_path(&self.original)? != self.original_identity {
            bail!("the original project directory has changed");
        }
        Ok(())
    }

    #[cfg(windows)]
    fn lock_parents(&self, relative: &Path) -> Result<Vec<File>> {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_SHARE_READ,
            FILE_SHARE_WRITE,
        };
        let mut paths = vec![self.original.clone()];
        let parents: Vec<_> = relative
            .ancestors()
            .skip(1)
            .filter(|p| !p.as_os_str().is_empty())
            .collect();
        paths.extend(parents.into_iter().rev().map(|p| self.original.join(p)));
        let mut handles = Vec::new();
        for path in paths {
            // Do not share DELETE: an unrelated process cannot rename a
            // parent directory into a junction between verify and publish.
            let handle = OpenOptions::new()
                .access_mode(0)
                .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
                .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
                .open(&path)?;
            let metadata = handle.metadata()?;
            if !metadata.is_dir() || linked(&metadata) || opened_path(&handle, &path)? != path {
                bail!(
                    "project parent directory changed during isolated publication '{}'",
                    path.display()
                );
            }
            if handles.is_empty()
                && same_file::Handle::from_file(handle.try_clone()?)? != self.original_identity
            {
                bail!("the original project directory has changed");
            }
            handles.push(handle);
        }
        Ok(handles)
    }

    #[cfg(not(windows))]
    fn lock_parents(&self, _: &Path) -> Result<Vec<File>> {
        Ok(Vec::new())
    }

    fn check_destination(&self, relative: &Path, expected: Option<&Node>) -> Result<()> {
        self.check_original()?;
        crate::path_policy::deny_private_components(relative, true)?;
        // Never resolve a new or modified file through a host-side reparse
        // point. The untrusted process has no access to the original root.
        for path in relative
            .ancestors()
            .skip(1)
            .filter(|path| !path.as_os_str().is_empty())
        {
            match fs::symlink_metadata(self.original.join(path)) {
                Ok(metadata) if !linked(&metadata) && metadata.is_dir() => {}
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                _ => bail!(
                    "isolated command conflicts with a linked or non-directory project path '{}'",
                    path.display()
                ),
            }
        }
        let path = self.original.join(relative);
        let current = match fs::symlink_metadata(&path) {
            Ok(metadata) if !linked(&metadata) && metadata.is_dir() => Some(Node::Directory),
            Ok(metadata)
                if !linked(&metadata)
                    && metadata.is_file()
                    && !crate::has_multiple_links(&path)? =>
            {
                Some(Node::File(hash(&path, &self.original)?))
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            _ => bail!(
                "isolated command conflicts with a linked or inaccessible project path '{}'",
                relative.display()
            ),
        };
        if current.as_ref() != expected {
            bail!(
                "isolated command conflicts with concurrent project changes at '{}'",
                relative.display()
            );
        }
        Ok(())
    }

    pub(crate) fn cleanup(&self) -> Result<()> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
        loop {
            match fs::symlink_metadata(&self.root) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Ok(metadata) if !linked(&metadata) && metadata.is_dir() => {}
                _ => bail!(
                    "cannot verify isolated workspace for safe cleanup '{}'",
                    self.root.display()
                ),
            }
            if same_file::Handle::from_path(&self.root)? != self.root_identity {
                bail!(
                    "isolated workspace root was replaced before cleanup '{}'",
                    self.root.display()
                );
            }
            match fs::remove_dir_all(&self.root) {
                Ok(()) => return Ok(()),
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
                Err(error)
                    if std::time::Instant::now() < deadline
                        && (matches!(
                            error.kind(),
                            io::ErrorKind::PermissionDenied | io::ErrorKind::DirectoryNotEmpty
                        ) || error.raw_os_error() == Some(32)) =>
                {
                    // Job termination and filesystem handle cleanup may
                    // complete a short moment apart on Windows.
                    std::thread::sleep(std::time::Duration::from_millis(25));
                }
                Err(error) => {
                    return Err(error).with_context(|| {
                        format!(
                            "could not clean private isolated workspace '{}'",
                            self.root.display()
                        )
                    })
                }
            }
        }
    }
}

impl Drop for WorkspaceCopy {
    fn drop(&mut self) {
        // Rust's remove_dir_all does not follow symlinks/junctions. A failed
        // explicit cleanup is retried once when the owner is dropped.
        if let Err(error) = self.cleanup() {
            eprintln!("isolated command cleanup: {error:#}");
        }
    }
}

struct ReviewedPublication<'a> {
    review: &'a ExecReview,
    pending: &'a [PendingChange],
    batch: &'a mut ReviewedBatch,
}

impl ReviewedPublication<'_> {
    fn change(&self, path: &Path) -> Result<&PendingChange> {
        self.pending
            .iter()
            .find(|change| change.path == path)
            .context("isolated publication contains an unreviewed change")
    }

    fn committed(&mut self, path: &Path) -> Result<()> {
        let change = self
            .pending
            .iter()
            .find(|change| change.path == path)
            .context("isolated publication contains an unreviewed change")?;
        self.batch.committed(change, self.review)
    }
}

fn read_candidate(
    root: &Path,
    path: &Path,
    node: Option<&Node>,
    total: &mut u64,
) -> Result<Option<Vec<u8>>> {
    let Some(Node::File(expected)) = node else {
        return Ok(None);
    };
    let file = open_regular(&root.join(path), root)?;
    if file.metadata()?.len() > MAX_REVIEW_FILE_BYTES {
        bail!("isolated command changed a file larger than the 8 MiB review limit: '{}'; no changes were published", path.display());
    }
    let mut data = Vec::new();
    file.take(MAX_REVIEW_FILE_BYTES + 1)
        .read_to_end(&mut data)?;
    if data.len() as u64 > MAX_REVIEW_FILE_BYTES {
        bail!("isolated command changed a file larger than the 8 MiB review limit: '{}'; no changes were published", path.display());
    }
    if digest(&SHA256, &data).as_ref() != expected.as_slice() {
        bail!(
            "project file changed while preparing isolated review: '{}'; no changes were published",
            path.display()
        );
    }
    *total = total
        .checked_add(data.len() as u64)
        .context("review size overflow")?;
    if *total > MAX_REVIEW_BATCH_BYTES {
        bail!("isolated command exceeds the 32 MiB combined before/after review limit; no changes were published");
    }
    Ok(Some(data))
}

fn generated_entry(name: &std::ffi::OsStr) -> bool {
    matches!(
        name.to_string_lossy()
            .trim_end_matches([' ', '.'])
            .to_ascii_lowercase()
            .as_str(),
        "target" | "node_modules"
    )
}

fn private_entry(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy();
    let name = name.trim_end_matches([' ', '.']).to_ascii_lowercase();
    name == ".git"
        || name == ".env"
        || name == ".envrc"
        || name.starts_with(".env.")
        || name.starts_with(".envrc.")
}

fn visit(
    root: &Path,
    relative: &Path,
    destination: Option<&Path>,
    nodes: &mut BTreeMap<PathBuf, Node>,
) -> Result<()> {
    let directory = root.join(relative);
    let canonical = directory.canonicalize()?;
    if !canonical.starts_with(root) || linked(&fs::symlink_metadata(&directory)?) {
        bail!(
            "project directory changed during isolated traversal '{}'",
            directory.display()
        );
    }
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let rel = relative.join(entry.file_name());
        if generated_entry(&entry.file_name()) && entry.file_type()?.is_dir() {
            // Never copy dependency/build caches or publish generated cache
            // writes to the original project.
            continue;
        }
        if private_entry(&entry.file_name())
            || crate::path_policy::deny_private_components(&rel, true).is_err()
        {
            // Reject a command that introduces control files, so these cannot
            // be silently presented as successfully published.
            if destination.is_none() {
                bail!("isolated command attempted to create a private control path");
            }
            continue;
        }
        let metadata = fs::symlink_metadata(entry.path())?;
        if linked(&metadata) || (metadata.is_file() && crate::has_multiple_links(&entry.path())?) {
            if destination.is_none() {
                bail!(
                    "isolated command produced a linked file or directory '{}'",
                    rel.display()
                );
            }
            continue;
        }
        if metadata.is_dir() {
            if let Some(target) = destination {
                fs::create_dir(target.join(&rel))?;
            }
            nodes.insert(rel.clone(), Node::Directory);
            visit(root, &rel, destination, nodes)?;
        } else if metadata.is_file() {
            let path = entry.path();
            let digest = if let Some(target) = destination {
                let staged = target.join(&rel);
                // Copy data only. In particular, do not clone source ACLs,
                // external attributes or alternate streams.
                let mut input = open_regular(&path, root)?;
                let mut output = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&staged)?;
                io::copy(&mut input, &mut output)?;
                drop(output);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    fs::set_permissions(
                        &staged,
                        fs::Permissions::from_mode(metadata.permissions().mode() & 0o777),
                    )?;
                }
                let result = hash(&staged, target)?;
                if hash(&path, root)? != result {
                    bail!(
                        "project file changed during isolation setup: '{}'",
                        rel.display()
                    );
                }
                result
            } else {
                hash(&path, root)?
            };
            nodes.insert(rel, Node::File(digest));
        } else if destination.is_none() {
            bail!(
                "isolated command produced unsupported file type '{}'",
                rel.display()
            );
        }
    }
    Ok(())
}

fn linked(metadata: &Metadata) -> bool {
    if metadata.file_type().is_symlink() {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0
    }
    #[cfg(not(windows))]
    {
        false
    }
}

struct RecoveryArea {
    path: PathBuf,
    identity: same_file::Handle,
}

impl RecoveryArea {
    fn new(project: &Path) -> Result<Self> {
        let path = project.join(lizi_protocol::new_id(".lizi-native-recovery-"));
        #[cfg(windows)]
        crate::windows_native::create_host_private_directory(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            fs::DirBuilder::new().mode(0o700).create(&path)?;
        }
        let identity = same_file::Handle::from_path(&path)?;
        Ok(Self { path, identity })
    }

    fn reserve(&self, original: &Path) -> Result<PathBuf> {
        if same_file::Handle::from_path(&self.path)? != self.identity {
            bail!("private recovery directory was replaced");
        }
        let name = lizi_protocol::new_id("displaced");
        let mut manifest = OpenOptions::new()
            .append(true)
            .create(true)
            .open(self.path.join("manifest.jsonl"))?;
        serde_json::to_writer(
            &mut manifest,
            &serde_json::json!({"saved": name, "original": original}),
        )?;
        manifest.write_all(b"\n")?;
        manifest.sync_all()?;
        Ok(self.path.join(name))
    }

    fn remove(self) -> Result<()> {
        if same_file::Handle::from_path(&self.path)? != self.identity {
            bail!("private recovery directory was replaced; cannot clean it automatically");
        }
        fs::remove_dir_all(&self.path).context("could not remove completed private recovery area")
    }
}

#[cfg(windows)]
fn wide_path(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    path.as_os_str().encode_wide().chain([0]).collect()
}

#[cfg(windows)]
fn move_noreplace(source: &Path, target: &Path) -> Result<()> {
    use windows_sys::Win32::Storage::FileSystem::{MoveFileExW, MOVEFILE_WRITE_THROUGH};
    if unsafe {
        MoveFileExW(
            wide_path(source).as_ptr(),
            wide_path(target).as_ptr(),
            MOVEFILE_WRITE_THROUGH,
        )
    } == 0
    {
        return Err(io::Error::last_os_error())
            .context("could not move project file without replacement");
    }
    Ok(())
}

#[cfg(windows)]
fn replace_with_backup(source: &Path, target: &Path, backup: &Path) -> Result<()> {
    use windows_sys::Win32::Storage::FileSystem::ReplaceFileW;
    if unsafe {
        ReplaceFileW(
            wide_path(target).as_ptr(),
            wide_path(source).as_ptr(),
            wide_path(backup).as_ptr(),
            0,
            std::ptr::null(),
            std::ptr::null(),
        )
    } == 0
    {
        let error = io::Error::last_os_error();
        if backup.exists() && !target.exists() {
            let _ = move_noreplace(backup, target);
        }
        return Err(error).context(
            "could not atomically replace project file while preserving its security descriptor",
        );
    }
    Ok(())
}

#[cfg(windows)]
fn install_new(source: &Path, target: &Path) -> Result<()> {
    move_noreplace(source, target)
}

#[cfg(target_os = "linux")]
fn rename_linux(source: &Path, target: &Path, flags: u32) -> Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let source = std::ffi::CString::new(source.as_os_str().as_bytes())?;
    let target = std::ffi::CString::new(target.as_os_str().as_bytes())?;
    let status = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            source.as_ptr(),
            libc::AT_FDCWD,
            target.as_ptr(),
            flags,
        )
    };
    if status != 0 {
        return Err(io::Error::last_os_error())
            .context("atomic isolated file publication is unavailable");
    }
    Ok(())
}

#[cfg(target_os = "linux")]
fn move_noreplace(source: &Path, target: &Path) -> Result<()> {
    rename_linux(source, target, libc::RENAME_NOREPLACE)
}

#[cfg(target_os = "linux")]
fn replace_with_backup(source: &Path, target: &Path, backup: &Path) -> Result<()> {
    rename_linux(source, target, libc::RENAME_EXCHANGE)?;
    move_noreplace(source, backup)
}

#[cfg(target_os = "linux")]
fn install_new(source: &Path, target: &Path) -> Result<()> {
    move_noreplace(source, target)
}

#[cfg(not(any(windows, target_os = "linux")))]
fn move_noreplace(_: &Path, _: &Path) -> Result<()> {
    bail!("atomic isolated publication is unavailable")
}
#[cfg(not(any(windows, target_os = "linux")))]
fn replace_with_backup(_: &Path, _: &Path, _: &Path) -> Result<()> {
    bail!("atomic isolated publication is unavailable")
}
#[cfg(not(any(windows, target_os = "linux")))]
fn install_new(_: &Path, _: &Path) -> Result<()> {
    bail!("atomic isolated publication is unavailable")
}

/// Open a regular file without following a final link, and verify the actual
/// opened object, including its full physical path and link count. This also
/// protects against an ancestor being swapped while the copy is being made.
fn open_regular(path: &Path, root: &Path) -> Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
        options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    let metadata = file.metadata()?;
    if linked(&metadata) || !metadata.is_file() || multiple_open_links(&file, &metadata)? {
        bail!(
            "cannot copy a linked or nonregular project file '{}'",
            path.display()
        );
    }
    let actual = opened_path(&file, path)?;
    let relative = actual
        .strip_prefix(root)
        .context("project file escaped its physical root during open")?;
    crate::path_policy::deny_private_components(relative, true)?;
    Ok(file)
}

#[cfg(windows)]
fn opened_path(file: &File, _: &Path) -> Result<PathBuf> {
    use std::os::windows::{ffi::OsStringExt, io::AsRawHandle};
    use windows_sys::Win32::Storage::FileSystem::GetFinalPathNameByHandleW;
    let mut buffer = vec![0u16; 32768];
    let n = unsafe {
        GetFinalPathNameByHandleW(
            file.as_raw_handle(),
            buffer.as_mut_ptr(),
            buffer.len() as u32,
            0,
        )
    } as usize;
    if n == 0 || n >= buffer.len() {
        return Err(io::Error::last_os_error()).context("cannot resolve opened project file");
    }
    Ok(PathBuf::from(std::ffi::OsString::from_wide(&buffer[..n])))
}

#[cfg(target_os = "linux")]
fn opened_path(file: &File, _: &Path) -> Result<PathBuf> {
    use std::os::fd::AsRawFd;
    Ok(fs::read_link(format!(
        "/proc/self/fd/{}",
        file.as_raw_fd()
    ))?)
}

#[cfg(all(unix, not(target_os = "linux")))]
fn opened_path(file: &File, path: &Path) -> Result<PathBuf> {
    let actual = path.canonicalize()?;
    if same_file::Handle::from_path(&actual)? != same_file::Handle::from_file(file.try_clone()?)? {
        bail!("project file changed during isolation setup");
    }
    Ok(actual)
}

#[cfg(windows)]
fn multiple_open_links(file: &File, _: &Metadata) -> Result<bool> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileInformationByHandle, BY_HANDLE_FILE_INFORMATION,
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Err(io::Error::last_os_error()).context("could not verify opened file link count");
    }
    Ok(info.nNumberOfLinks != 1)
}

#[cfg(unix)]
fn multiple_open_links(_: &File, metadata: &Metadata) -> Result<bool> {
    use std::os::unix::fs::MetadataExt;
    Ok(metadata.nlink() != 1)
}

fn hash(path: &Path, root: &Path) -> Result<Vec<u8>> {
    let mut digest = Digest::new(&SHA256);
    let mut file = open_regular(path, root)?;
    let mut buffer = [0; 32 * 1024];
    loop {
        let len = file.read(&mut buffer)?;
        if len == 0 {
            break;
        }
        digest.update(&buffer[..len]);
    }
    Ok(digest.finish().as_ref().to_vec())
}

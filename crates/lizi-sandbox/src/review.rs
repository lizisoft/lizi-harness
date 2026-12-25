use crate::{file_digest, CheckpointManager};
use anyhow::{bail, Result};
use std::path::PathBuf;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum ChangeKind {
    Create,
    Modify,
    Delete,
    CreateDirectory,
    RemoveDirectory,
}

impl ChangeKind {
    pub(crate) fn is_file(self) -> bool {
        matches!(self, Self::Create | Self::Modify | Self::Delete)
    }
}

/// A proposed project-relative change. Directory changes have no file bytes.
#[derive(Clone)]
pub struct PendingChange {
    pub path: PathBuf,
    pub kind: ChangeKind,
    pub before: Option<Vec<u8>>,
    pub after: Option<Vec<u8>>,
}

impl std::fmt::Debug for PendingChange {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PendingChange")
            .field("path", &self.path)
            .field("kind", &self.kind)
            .field("before_bytes", &self.before.as_ref().map(Vec::len))
            .field("after_bytes", &self.after.as_ref().map(Vec::len))
            .finish()
    }
}

/// Emitted after a change actually reaches the original project. Each regular
/// file change has its own durable preimage/postimage checkpoint.
#[derive(Debug, Clone)]
pub struct PublishedChange {
    pub path: PathBuf,
    pub kind: ChangeKind,
    pub checkpoint_id: Option<String>,
    pub before_sha256: Option<String>,
    pub written_sha256: Option<String>,
    pub written_missing: bool,
}

impl PendingChange {
    pub(crate) fn receipt(&self, checkpoint_id: Option<String>) -> PublishedChange {
        PublishedChange {
            path: self.path.clone(),
            kind: self.kind,
            checkpoint_id,
            before_sha256: self.before.as_deref().map(file_digest),
            written_sha256: self.after.as_deref().map(file_digest),
            written_missing: self.kind == ChangeKind::Delete,
        }
    }
}

pub type ApproveChanges = dyn Fn(&[PendingChange], &AtomicBool) -> Result<bool> + Send + Sync;
pub type ReportChange = dyn Fn(PublishedChange) -> Result<()> + Send + Sync;

/// The approver runs on an isolated blocking worker, after the command exits
/// but before any originals are changed. It must observe the cancellation
/// flag while waiting. Receipt callbacks must not reenter the checkpoint
/// manager (the checkpoint retention lock remains held during publication).
#[derive(Clone)]
pub struct ExecReview {
    /// Each execution owns a fresh flag. The caller can cancel without dropping
    /// the future responsible for recording changes that have already committed.
    pub cancelled: Arc<AtomicBool>,
    pub checkpoints: CheckpointManager,
    pub approve: Arc<ApproveChanges>,
    pub committed: Arc<ReportChange>,
}

pub(crate) enum CommandPublication {
    Legacy,
    Reviewed(ExecReview),
    Discard,
}

pub(crate) fn check_cancelled(cancelled: &AtomicBool) -> Result<()> {
    if cancelled.load(Ordering::Acquire) {
        bail!("isolated command publication cancelled");
    }
    Ok(())
}

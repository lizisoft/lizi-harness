use super::{normalize_legacy_usage, EventStore};
use anyhow::{anyhow, Context, Result};
use chrono::{DateTime, Utc};
use lizi_protocol::{
    new_id, EventId, EventKind, SessionKind, SessionMeta, SessionSummary, TraceEvent, TurnStatus,
    Usage,
};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

const INDEX_VERSION: u32 = 2;
const DEFAULT_TITLE: &str = "新会话";

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct TraceStamp {
    bytes: u64,
    modified_at: DateTime<Utc>,
}

impl TraceStamp {
    fn read(path: &Path) -> Result<Self> {
        let metadata =
            fs::metadata(path).with_context(|| format!("could not stat trace {path:?}"))?;
        Ok(Self {
            bytes: metadata.len(),
            modified_at: metadata.modified()?.into(),
        })
    }
}

#[derive(Default, Serialize, Deserialize)]
struct TraceStats {
    first_event_id: Option<EventId>,
    last_event_id: Option<EventId>,
    created_at: Option<DateTime<Utc>>,
    last_at: Option<DateTime<Utc>>,
    first_user_title: Option<String>,
    first_provider: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    workspace: String,
    event_count: usize,
    tool_calls: usize,
    errors: usize,
    total_usage: Usage,
    status: Option<TurnStatus>,
}

impl TraceStats {
    fn record(&mut self, event: &TraceEvent) {
        if self.event_count == 0 {
            self.first_event_id = Some(event.event_id.clone());
            self.created_at = Some(event.timestamp);
        }
        self.event_count += 1;
        self.last_event_id = Some(event.event_id.clone());
        self.last_at = Some(event.timestamp);
        match &event.kind {
            EventKind::SessionStarted {
                provider,
                model,
                workspace,
                ..
            } => {
                if self.first_provider.is_none() {
                    self.first_provider = Some(provider.clone());
                    self.workspace.clone_from(workspace);
                }
                self.provider = Some(provider.clone());
                self.model = Some(model.clone());
            }
            EventKind::UserMessage { content, .. } => {
                self.status = None;
                if self.first_user_title.is_none() {
                    self.first_user_title = title_from_message(content);
                }
            }
            EventKind::LlmResponse { usage, .. } => {
                let mut usage = usage.clone();
                if let Some(provider) = self.first_provider.as_deref() {
                    normalize_legacy_usage(&mut usage, provider);
                }
                self.total_usage.add(&usage);
            }
            EventKind::AuxiliaryUsageRecorded { usage, .. } => self.total_usage.add(usage),
            EventKind::ToolCallCompleted { .. } => self.tool_calls += 1,
            EventKind::Error { .. } => {
                self.errors += 1;
                self.status = Some(TurnStatus::Error);
            }
            EventKind::RunAborted { .. } => self.status = Some(TurnStatus::Aborted),
            EventKind::BudgetGuardTriggered { .. } => {
                self.status = Some(TurnStatus::BudgetExhausted)
            }
            EventKind::TurnCompleted { status, .. } => {
                // Old traces deserialize as Unverified, even after a recorded budget stop or abort.
                if *status != TurnStatus::Unverified || self.status.is_none() {
                    self.status = Some(*status);
                }
            }
            _ => {}
        }
    }

    fn default_meta(&self, session_id: &str) -> SessionMeta {
        SessionMeta {
            title: self
                .first_user_title
                .clone()
                .unwrap_or_else(|| session_id.into()),
            // Preserve the visibility of legacy traces that have no metadata file.
            kind: if self.workspace.contains("lizi_eval_") {
                SessionKind::Internal
            } else {
                SessionKind::Chat
            },
            archived: false,
            pinned: false,
            updated_at: self.last_at.unwrap_or_else(Utc::now),
        }
    }

    fn summary(&self, session_id: &str, meta: Option<&SessionMeta>) -> SessionSummary {
        let default_meta = self.default_meta(session_id);
        let effective = meta.unwrap_or(&default_meta);
        SessionSummary {
            session_id: session_id.into(),
            title: effective.title.clone(),
            kind: effective.kind,
            archived: effective.archived,
            pinned: effective.pinned,
            provider: self.provider.clone().unwrap_or_else(|| "unknown".into()),
            model: self.model.clone().unwrap_or_else(|| "unknown".into()),
            workspace: self.workspace.clone(),
            event_count: self.event_count,
            tool_calls: self.tool_calls,
            errors: self.errors,
            total_usage: self.total_usage.clone(),
            created_at: self.created_at,
            updated_at: meta.map(|m| m.updated_at).or(self.last_at),
            last_event_id: self.last_event_id.clone(),
        }
    }
}

#[derive(Serialize, Deserialize)]
struct TraceIndex {
    version: u32,
    stamp: TraceStamp,
    ends_with_newline: bool,
    #[serde(flatten)]
    stats: TraceStats,
}

#[derive(Default)]
struct StoredMeta {
    user: Option<SessionMeta>,
    index: Option<TraceIndex>,
    title_is_manual: bool,
    extra: Map<String, Value>,
    unreadable_json: Option<Vec<u8>>,
}

#[derive(Serialize)]
struct MetaDocument<'a> {
    #[serde(flatten)]
    user: &'a SessionMeta,
    #[serde(skip_serializing_if = "Option::is_none")]
    trace_index: Option<&'a TraceIndex>,
    title_is_manual: bool,
    #[serde(flatten)]
    extra: &'a Map<String, Value>,
}

impl StoredMeta {
    fn read(path: &Path) -> Result<Self> {
        let raw = match fs::read(path) {
            Ok(raw) => raw,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => {
                return Err(error).with_context(|| format!("read session metadata {path:?}"))
            }
        };
        let Ok(mut data) = serde_json::from_slice::<Map<String, Value>>(&raw) else {
            return Ok(Self {
                unreadable_json: Some(raw),
                ..Self::default()
            });
        };
        let index = take_field(&mut data, "trace_index");
        let title_is_manual = take_field(&mut data, "title_is_manual").unwrap_or(false);
        let title = take_field(&mut data, "title");
        let kind = take_field(&mut data, "kind");
        let archived = take_field(&mut data, "archived");
        let pinned = take_field(&mut data, "pinned");
        let updated_at = take_field(&mut data, "updated_at");
        let user = (title.is_some()
            || kind.is_some()
            || archived.is_some()
            || pinned.is_some()
            || updated_at.is_some())
        .then(|| SessionMeta {
            title: title.unwrap_or_else(|| DEFAULT_TITLE.into()),
            kind: kind.unwrap_or_default(),
            archived: archived.unwrap_or_default(),
            pinned: pinned.unwrap_or_default(),
            updated_at: updated_at.unwrap_or_else(Utc::now),
        });
        Ok(Self {
            user,
            index,
            title_is_manual,
            extra: data,
            unreadable_json: None,
        })
    }

    fn valid_index(&self, stamp: &TraceStamp) -> Option<&TraceIndex> {
        self.index
            .as_ref()
            .filter(|index| index.version == INDEX_VERSION && &index.stamp == stamp)
    }

    fn write(&self, path: &Path) -> Result<()> {
        let meta = self.user.as_ref().context("missing user metadata")?;
        if let Some(raw) = &self.unreadable_json {
            let backup = path.with_file_name(format!("meta.corrupt.{}.json", new_id("backup")));
            write_new(&backup, raw).context("could not preserve unreadable session metadata")?;
        }
        let bytes = serde_json::to_vec_pretty(&MetaDocument {
            user: meta,
            trace_index: self.index.as_ref(),
            title_is_manual: self.title_is_manual,
            extra: &self.extra,
        })?;
        let temp = path.with_file_name(format!(".{}.tmp", new_id("meta")));
        write_new(&temp, &bytes)?;
        if let Err(error) = fs::rename(&temp, path) {
            let _ = fs::remove_file(temp);
            return Err(error).with_context(|| format!("replace session metadata {path:?}"));
        }
        Ok(())
    }
}

fn take_field<T: DeserializeOwned>(data: &mut Map<String, Value>, key: &str) -> Option<T> {
    data.remove(key)
        .and_then(|value| serde_json::from_value(value).ok())
}

fn write_new(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = OpenOptions::new().write(true).create_new(true).open(path)?;
    let written = file.write_all(bytes);
    drop(file);
    if let Err(error) = written {
        let _ = fs::remove_file(path);
        return Err(error).with_context(|| format!("write {path:?}"));
    }
    Ok(())
}

fn title_from_message(content: &str) -> Option<String> {
    let line = content.lines().next().unwrap_or(content).trim();
    if line.is_empty() {
        return None;
    }
    let mut chars = line.chars();
    let mut title: String = chars.by_ref().take(36).collect();
    if chars.next().is_some() {
        title.push('…');
    }
    Some(title)
}

impl EventStore {
    /// Serializes trace and metadata transactions across processes. The normal list path is read-only.
    pub(super) fn lock_session_index(&self) -> Result<File> {
        let path = self.root_dir.join("session-index.lock");
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)?;
        file.lock()
            .with_context(|| format!("lock session index {path:?}"))?;
        Ok(file)
    }

    pub fn save_meta(&self, session_id: &str, meta: &SessionMeta) -> Result<()> {
        Self::validate_session_id(session_id)?;
        let _lease = self.lock_session_index()?;
        self.save_meta_locked(session_id, meta)
    }

    fn save_meta_locked(&self, session_id: &str, meta: &SessionMeta) -> Result<()> {
        fs::create_dir_all(self.session_dir(session_id))?;
        let path = self.meta_path(session_id);
        let mut record = StoredMeta::read(&path)?;
        record.title_is_manual = record.title_is_manual || meta.title != DEFAULT_TITLE;
        record.user = Some(meta.clone());
        record.write(&path)
    }

    pub fn load_meta(&self, session_id: &str) -> Option<SessionMeta> {
        Self::validate_session_id(session_id).ok()?;
        StoredMeta::read(&self.meta_path(session_id)).ok()?.user
    }

    pub fn update_meta(
        &self,
        session_id: &str,
        title: Option<String>,
        archived: Option<bool>,
        pinned: Option<bool>,
    ) -> Result<SessionMeta> {
        Self::validate_session_id(session_id)?;
        let _lease = self.lock_session_index()?;
        let path = self.meta_path(session_id);
        let mut record = StoredMeta::read(&path)?;
        let mut meta = record.user.take().unwrap_or_else(|| {
            self.read_trace_index(session_id)
                .map(|index| index.stats.default_meta(session_id))
                .unwrap_or_default()
        });
        if let Some(title) = title
            .as_deref()
            .map(str::trim)
            .filter(|title| !title.is_empty())
        {
            meta.title = title.into();
            record.title_is_manual = true;
        }
        if let Some(archived) = archived {
            meta.archived = archived;
        }
        if let Some(pinned) = pinned {
            meta.pinned = pinned;
        }
        meta.updated_at = Utc::now();
        record.user = Some(meta.clone());
        fs::create_dir_all(self.session_dir(session_id))?;
        record.write(&path)?;
        Ok(meta)
    }

    pub fn delete_session(&self, session_id: &str) -> Result<()> {
        Self::validate_session_id(session_id)?;
        let _lease = self.lock_session_index()?;
        self.delete_session_locked(session_id)
    }

    /// Refuse to delete an active turn. Check under the trace-index lease so a
    /// concurrent turn cannot append its first new operation during deletion.
    pub fn delete_session_if_idle(&self, session_id: &str) -> Result<()> {
        Self::validate_session_id(session_id)?;
        let _lease = self.lock_session_index()?;
        // Close our own turn.lock handle before removing its parent on Windows.
        drop(self.try_turn_writer(session_id)?);
        self.delete_session_locked(session_id)
    }

    pub(super) fn delete_session_locked(&self, session_id: &str) -> Result<()> {
        let dir = self.session_dir(session_id);
        if dir.exists() {
            fs::remove_dir_all(dir)?;
        }
        Ok(())
    }

    pub fn append(&self, event: &TraceEvent) -> Result<()> {
        Self::validate_session_id(&event.session_id)?;
        let _lease = self.lock_session_index()?;
        self.append_locked(event)
    }

    fn append_locked(&self, event: &TraceEvent) -> Result<()> {
        let session_id = &event.session_id;
        let trace_path = self.trace_path(session_id);
        let trace_exists = trace_path.try_exists()?;
        if !trace_exists && event.parent_id.is_some() {
            return Err(anyhow!("cannot append to missing session '{session_id}'"));
        }
        fs::create_dir_all(self.session_dir(session_id))?;
        let meta_path = self.meta_path(session_id);
        let mut record = StoredMeta::read(&meta_path).ok();
        let mut before_bytes = 0;
        let index = if trace_exists {
            let stamp = TraceStamp::read(&trace_path)?;
            before_bytes = stamp.bytes;
            match record.as_mut() {
                Some(record) if record.valid_index(&stamp).is_some() => record.index.take(),
                Some(_) => Some(self.read_trace_index(session_id)?),
                None => Some(self.read_trace_index(session_id)?),
            }
        } else {
            None
        };

        let mut line = Vec::new();
        let ends_with_newline = match &index {
            Some(index) => index.ends_with_newline,
            None if before_bytes > 0 => trace_ends_with_newline(&trace_path)?,
            None => true,
        };
        if !ends_with_newline {
            line.push(b'\n');
        }
        serde_json::to_writer(&mut line, event)?;
        line.push(b'\n');
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&trace_path)?;
        file.write_all(&line)?;
        // An action or completion is only a durable receipt once the operating
        // system has flushed the JSONL append. In particular never dispatch an
        // external write using a ToolCallStarted that may vanish on power loss.
        if matches!(
            event.kind,
            EventKind::UserMessage { .. }
                | EventKind::TurnPolicy { .. }
                | EventKind::RecoveryGuard { .. }
                | EventKind::ToolCallStarted { .. }
                | EventKind::ToolCallCompleted { .. }
                | EventKind::ToolApprovalResolved { .. }
                | EventKind::WorkerPlanStarted { .. }
                | EventKind::WorkerMergeCompleted { .. }
                | EventKind::DeliveryReport { .. }
                | EventKind::AuxiliaryRequestStarted { .. }
                | EventKind::TaskReview { .. }
                | EventKind::AutomaticCheckStarted { .. }
                | EventKind::AutomaticCheckCompleted { .. }
                | EventKind::VerifierStarted { .. }
                | EventKind::VerifierCompleted { .. }
                | EventKind::CheckpointCreated { .. }
                | EventKind::CheckpointRewound { .. }
                | EventKind::TurnCompleted { .. }
        ) {
            file.sync_data()?;
        }
        drop(file);

        // The event is committed. A failed cache write is repaired on the next read; never retry the event.
        if let (Some(mut record), Ok(stamp)) = (record, TraceStamp::read(&trace_path)) {
            if stamp.bytes != before_bytes.saturating_add(line.len() as u64) {
                return Ok(());
            }
            let mut stats = index.map(|index| index.stats).unwrap_or_default();
            let had_user_title = stats.first_user_title.is_some();
            let had_provider = stats.first_provider.is_some();
            let had_events = stats.event_count != 0;
            stats.record(event);
            if had_events && !had_provider && stats.first_provider.is_some() {
                // An imported session may finally acquire its provider. Re-read earlier untagged costs once.
                let Ok(rebuilt) = self.read_trace_index(session_id) else {
                    return Ok(());
                };
                stats = rebuilt.stats;
            }
            let mut meta = record.user.take().unwrap_or_else(|| SessionMeta {
                title: stats
                    .first_user_title
                    .clone()
                    .unwrap_or_else(|| DEFAULT_TITLE.into()),
                ..stats.default_meta(session_id)
            });
            if let EventKind::UserMessage { content, .. } = &event.kind {
                if !had_user_title
                    && !record.title_is_manual
                    && (meta.title == DEFAULT_TITLE || meta.title.trim().is_empty())
                {
                    if let Some(title) = title_from_message(content) {
                        meta.title = title;
                    }
                }
                meta.updated_at = Utc::now();
            }
            record.user = Some(meta);
            record.index = Some(TraceIndex {
                version: INDEX_VERSION,
                stamp,
                ends_with_newline: true,
                stats,
            });
            let _ = record.write(&meta_path);
        }
        Ok(())
    }

    pub(super) fn write_fork_trace(
        &self,
        session_id: &str,
        events: &[TraceEvent],
        user: SessionMeta,
    ) -> Result<()> {
        let trace = self.trace_path(session_id);
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&trace)?;
        let mut writer = BufWriter::new(file);
        let mut stats = TraceStats::default();
        for event in events {
            serde_json::to_writer(&mut writer, event)?;
            writer.write_all(b"\n")?;
            stats.record(event);
        }
        writer.flush()?;
        writer.get_ref().sync_data()?;
        drop(writer);
        let stamp = TraceStamp::read(&trace)?;
        let index = TraceIndex {
            version: INDEX_VERSION,
            stamp,
            ends_with_newline: true,
            stats,
        };
        StoredMeta {
            user: Some(user),
            index: Some(index),
            title_is_manual: true,
            ..StoredMeta::default()
        }
        .write(&self.meta_path(session_id))
    }

    pub fn summarize_session(&self, session_id: &str) -> Result<SessionSummary> {
        Self::validate_session_id(session_id)?;
        let path = self.meta_path(session_id);
        let stamp = TraceStamp::read(&self.trace_path(session_id))?;
        if let Ok(record) = StoredMeta::read(&path) {
            if let Some(index) = record.valid_index(&stamp) {
                return Ok(index.stats.summary(session_id, record.user.as_ref()));
            }
        }

        // Cold summaries can also expose a torn final append. Repair it before
        // acquiring the index lock, otherwise the recovery path would reenter it.
        if stamp.bytes != 0 && !trace_ends_with_newline(&self.trace_path(session_id))? {
            self.load_events(session_id)?;
        }

        // A read-only store can be summarized without publishing its cache.
        let lease = self.lock_session_index().ok();
        let stored = StoredMeta::read(&path);
        let may_write = lease.is_some() && stored.is_ok();
        let mut record = stored.unwrap_or_default();
        let stamp = TraceStamp::read(&self.trace_path(session_id))?;
        if let Some(index) = record.valid_index(&stamp) {
            return Ok(index.stats.summary(session_id, record.user.as_ref()));
        }
        let index = self.read_trace_index(session_id)?;
        let summary = index.stats.summary(session_id, record.user.as_ref());
        if may_write && (record.user.is_some() || index.stats.event_count != 0) {
            if record.user.is_none() {
                record.user = Some(index.stats.default_meta(session_id));
            }
            record.index = Some(index);
            let _ = record.write(&path);
        }
        Ok(summary)
    }

    fn read_trace_index(&self, session_id: &str) -> Result<TraceIndex> {
        let path = self.trace_path(session_id);
        let before = TraceStamp::read(&path)?;
        let events = self.load_events_strict(session_id)?;
        let mut stats = TraceStats::default();
        for event in &events {
            stats.record(event);
        }
        let ends_with_newline = before.bytes == 0 || trace_ends_with_newline(&path)?;
        let stamp = TraceStamp::read(&path)?;
        if stamp != before {
            return Err(anyhow!("trace changed while rebuilding the session index"));
        }
        Ok(TraceIndex {
            version: INDEX_VERSION,
            stamp,
            ends_with_newline,
            stats,
        })
    }
}

fn trace_ends_with_newline(path: &Path) -> Result<bool> {
    let mut file = File::open(path)?;
    file.seek(SeekFrom::End(-1))?;
    let mut tail = [0];
    file.read_exact(&mut tail)?;
    Ok(tail[0] == b'\n')
}

#[cfg(test)]
mod tests {
    use super::*;
    use lizi_protocol::ToolResult;
    use serde_json::json;
    use std::fs::FileTimes;
    use std::path::PathBuf;
    use std::sync::{mpsc, Arc, Barrier};
    use std::thread;
    use std::time::Duration;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            Self(std::env::temp_dir().join(new_id("lizi_session_index")))
        }

        fn store(&self) -> EventStore {
            EventStore::new(&self.0).unwrap()
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn started(sid: &str) -> TraceEvent {
        TraceEvent::new(
            sid,
            None,
            EventKind::SessionStarted {
                provider: "mock".into(),
                model: "mock-v1".into(),
                workspace: ".".into(),
                forked_from: None,
            },
        )
    }

    fn read_document(store: &EventStore, sid: &str) -> Value {
        serde_json::from_slice(&fs::read(store.meta_path(sid)).unwrap()).unwrap()
    }

    #[test]
    fn legacy_index_is_rebuilt_without_losing_metadata_and_hot_list_does_not_lock() {
        let fixture = Fixture::new();
        let store = fixture.store();
        let sid = "legacy";
        let first = started(sid);
        let trace = serde_json::to_vec(&first).unwrap();
        fs::create_dir(store.session_dir(sid)).unwrap();
        fs::write(store.trace_path(sid), &trace).unwrap();
        fs::write(
            store.meta_path(sid),
            serde_json::to_vec(&json!({
                "title": "人工标题", "archived": true, "pinned": true, "kind": "eval",
                "updated_at": first.timestamp, "external_note": "keep me",
            }))
            .unwrap(),
        )
        .unwrap();

        assert!(store.list_sessions().unwrap().is_empty());
        let report = store.summarize_session(sid).unwrap();
        assert_eq!(report.title, "人工标题");
        assert!(report.pinned && report.archived);
        assert_eq!(report.kind, SessionKind::Internal);
        let index_path = read_document(&store, sid);
        assert_eq!(index_path["kind"], "internal");
        assert_eq!(index_path["external_note"], "keep me");
        assert_eq!(index_path["trace_index"]["event_count"], 1);
        assert_eq!(index_path["trace_index"]["first_event_id"], first.event_id);
        assert_eq!(index_path["trace_index"]["ends_with_newline"], false);
        assert_eq!(fs::read(store.trace_path(sid)).unwrap(), trace);

        let next = TraceEvent::new(
            sid,
            Some(first.event_id),
            EventKind::ConstraintPinned {
                constraint: "fixture".into(),
            },
        );
        store.append(&next).unwrap();
        assert_eq!(store.load_events(sid).unwrap().len(), 2);
        let lease = store.lock_session_index().unwrap();
        let worker = fixture.store();
        let (send, recv) = mpsc::channel();
        let read = thread::spawn(move || {
            send.send((worker.list_sessions(), worker.summarize_session(sid)))
                .unwrap()
        });
        let observed = recv.recv_timeout(Duration::from_secs(3));
        drop(lease);
        read.join().unwrap();
        let (listed, summary) = observed.expect("an indexed list must not wait for the write lock");
        assert!(listed.unwrap().is_empty());
        assert_eq!(summary.unwrap().event_count, 2);
    }

    #[test]
    fn list_includes_archived_chats_and_hides_internal_traces() {
        let fixture = Fixture::new();
        let store = fixture.store();
        store.append(&started("chat")).unwrap();
        store.append(&started("archived")).unwrap();
        store
            .update_meta("archived", None, Some(true), Some(true))
            .unwrap();
        store.append(&started("internal")).unwrap();
        store
            .save_meta(
                "internal",
                &SessionMeta {
                    kind: SessionKind::Internal,
                    ..SessionMeta::default()
                },
            )
            .unwrap();

        let sid = "legacy_trace";
        let trace = TraceEvent::new(
            sid,
            None,
            EventKind::SessionStarted {
                provider: "mock".into(),
                model: "mock-v1".into(),
                workspace: "lizi_eval_fixture".into(),
                forked_from: None,
            },
        );
        fs::create_dir(store.session_dir(sid)).unwrap();
        fs::write(store.trace_path(sid), serde_json::to_vec(&trace).unwrap()).unwrap();

        let visible = store.list_sessions().unwrap();
        assert_eq!(visible.len(), 2);
        assert_eq!(visible[0].session_id, "archived");
        assert!(visible[0].archived);
        assert_eq!(visible[1].session_id, "chat");
        assert_eq!(
            store.summarize_session(sid).unwrap().kind,
            SessionKind::Internal
        );
    }

    #[test]
    fn trace_length_and_mtime_changes_invalidate_the_index_independently() {
        let fixture = Fixture::new();
        let store = fixture.store();
        let sid = "changed";
        let first = started(sid);
        store.append(&first).unwrap();
        store
            .update_meta(sid, Some("人工保留".into()), None, Some(true))
            .unwrap();
        let trace_path = store.trace_path(sid);
        let old_mtime = fs::metadata(&trace_path).unwrap().modified().unwrap();
        let mut trace = OpenOptions::new().append(true).open(&trace_path).unwrap();
        let next = TraceEvent::new(
            sid,
            Some(first.event_id),
            EventKind::Error {
                message: "external import".into(),
            },
        );
        writeln!(trace, "{}", serde_json::to_string(&next).unwrap()).unwrap();
        drop(trace);
        let trace = OpenOptions::new().write(true).open(&trace_path).unwrap();
        trace
            .set_times(FileTimes::new().set_modified(old_mtime))
            .unwrap();
        drop(trace);
        let by_length = store.summarize_session(sid).unwrap();
        assert_eq!(by_length.event_count, 2);
        assert_eq!(by_length.last_event_id.as_ref(), Some(&next.event_id));
        assert_eq!(read_document(&store, sid)["trace_index"]["errors"], 1);

        let raw = fs::read_to_string(&trace_path).unwrap();
        let modified = raw.replacen("mock-v1", "mock-v2", 1);
        assert_eq!(modified.len(), raw.len());
        fs::write(&trace_path, modified).unwrap();
        let trace = OpenOptions::new().write(true).open(&trace_path).unwrap();
        trace
            .set_times(FileTimes::new().set_modified(old_mtime + Duration::from_secs(10)))
            .unwrap();
        drop(trace);
        let by_time = store.summarize_session(sid).unwrap();
        assert_eq!(by_time.model, "mock-v2");
        assert_eq!(by_time.title, "人工保留");
        assert!(by_time.pinned);
    }

    #[test]
    fn broken_or_outdated_indexes_rebuild_and_unreadable_metadata_is_preserved() {
        let fixture = Fixture::new();
        let store = fixture.store();
        let sid = "damaged";
        store.append(&started(sid)).unwrap();
        store
            .update_meta(sid, Some("已审核标题".into()), Some(true), Some(true))
            .unwrap();
        let mut document = read_document(&store, sid);
        document["trace_index"]["version"] = json!(999);
        document["trace_index"]["event_count"] = json!(1000);
        let path = store.meta_path(sid);
        fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        let summary = store.summarize_session(sid).unwrap();
        assert_eq!(summary.event_count, 1);
        assert_eq!(summary.title, "已审核标题");

        let mut document = read_document(&store, sid);
        document["trace_index"] = json!({"broken": true});
        fs::write(&path, serde_json::to_vec(&document).unwrap()).unwrap();
        let summary = store.summarize_session(sid).unwrap();
        assert!(summary.archived && summary.pinned);
        assert_eq!(summary.title, "已审核标题");
        assert_eq!(
            read_document(&store, sid)["trace_index"]["version"],
            INDEX_VERSION
        );

        let corrupt = b"{\"title\":\"fragment from former metadata\",";
        fs::write(&path, corrupt).unwrap();
        assert_eq!(store.summarize_session(sid).unwrap().event_count, 1);
        let backup = fs::read_dir(store.session_dir(sid))
            .unwrap()
            .filter_map(|entry| entry.ok())
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("meta.corrupt.")
            })
            .unwrap();
        assert_eq!(fs::read(backup.path()).unwrap(), corrupt);
        assert_eq!(read_document(&store, sid)["trace_index"]["event_count"], 1);
    }

    #[test]
    fn append_records_counters_and_terminal_status_and_preserves_explicit_default_title() {
        let fixture = Fixture::new();
        let sid = "usage";
        let store = fixture.store();
        let first = started(sid);
        let mut parent = Some(first.event_id.clone());
        store.append(&first).unwrap();
        store
            .update_meta(sid, Some(DEFAULT_TITLE.into()), None, None)
            .unwrap();
        let main = Usage {
            raw_input_tokens: 100,
            input_tokens: 40,
            cache_read_tokens: 60,
            output_tokens: 30,
            estimated_cost_usd: 0.05,
            ..Usage::default()
        };
        let auxiliary = Usage {
            raw_input_tokens: 18,
            input_tokens: 18,
            output_tokens: 8,
            estimated_cost_usd: 0.02,
            ..Usage::default()
        };
        let kinds = [
            EventKind::UserMessage {
                content: "不要改我的标题".into(),
                attachments: Vec::new(),
            },
            EventKind::LlmResponse {
                step: 1,
                content: "sample".into(),
                reasoning: None,
                tool_calls: Vec::new(),
                usage: main,
                latency_ms: 1,
            },
            EventKind::ToolCallCompleted {
                result: ToolResult {
                    call_id: "c".into(),
                    tool_name: "read_file".into(),
                    ok: false,
                    content: "fixture".into(),
                    truncated: false,
                    total_bytes: 7,
                    artifact_id: None,
                    duration_ms: 1,
                },
            },
            EventKind::Error {
                message: "previous failure".into(),
            },
            EventKind::AuxiliaryUsageRecorded {
                source: "subagent".into(),
                usage: auxiliary,
            },
            EventKind::TurnCompleted {
                status: TurnStatus::VerificationFailed,
                verification_failure: Some("check failed".into()),
                steps: 1,
                final_answer: "not passed".into(),
                total_usage: Usage::default(),
            },
        ];
        for kind in kinds {
            let event = TraceEvent::new(sid, parent, kind);
            store.append(&event).unwrap();
            parent = Some(event.event_id);
        }
        let reopened = fixture.store();
        let summary = reopened.summarize_session(sid).unwrap();
        assert_eq!(summary.event_count, 7);
        assert_eq!(summary.tool_calls, 1);
        assert_eq!(summary.errors, 1);
        assert_eq!(summary.last_event_id, parent);
        assert_eq!(summary.total_usage.total_input(), 118);
        assert_eq!(summary.total_usage.output_tokens, 38);
        assert!((summary.total_usage.estimated_cost_usd - 0.07).abs() < f64::EPSILON);
        assert_eq!(summary.title, DEFAULT_TITLE);
        assert_eq!(
            read_document(&store, sid)["trace_index"]["status"],
            "verification_failed"
        );

        let next = TraceEvent::new(
            sid,
            parent,
            EventKind::UserMessage {
                content: "new turn".into(),
                attachments: Vec::new(),
            },
        );
        reopened.append(&next).unwrap();
        assert!(read_document(&reopened, sid)["trace_index"]["status"].is_null());
        assert_eq!(reopened.load_meta(sid).unwrap().title, DEFAULT_TITLE);
    }

    #[test]
    fn concurrent_append_rebuild_and_manual_metadata_updates_remain_consistent() {
        let fixture = Fixture::new();
        let store = fixture.store();
        let sid = "concurrent";
        store.append(&started(sid)).unwrap();
        let mut meta = read_document(&store, sid);
        meta.as_object_mut().unwrap().remove("trace_index");
        fs::write(store.meta_path(sid), serde_json::to_vec(&meta).unwrap()).unwrap();
        let barrier = Arc::new(Barrier::new(5));
        let mut writers = Vec::new();
        for _ in 0..3 {
            let worker = fixture.store();
            let barrier = barrier.clone();
            writers.push(thread::spawn(move || {
                barrier.wait();
                for i in 0..8 {
                    worker
                        .append(&TraceEvent::new(
                            sid,
                            None,
                            EventKind::Error {
                                message: format!("fixture-{i}"),
                            },
                        ))
                        .unwrap();
                }
            }));
        }
        let editor = fixture.store();
        let edit_barrier = barrier.clone();
        let edit = thread::spawn(move || {
            edit_barrier.wait();
            editor
                .update_meta(sid, Some("Pinned title".into()), Some(true), Some(true))
                .unwrap();
        });
        barrier.wait();
        let _ = store.summarize_session(sid).unwrap();
        for writer in writers {
            writer.join().unwrap();
        }
        edit.join().unwrap();

        let actual = store.load_events(sid).unwrap();
        let report = fixture.store().summarize_session(sid).unwrap();
        assert_eq!(actual.len(), 25);
        assert_eq!(report.event_count, actual.len());
        assert_eq!(report.errors, 24);
        assert_eq!(
            report.last_event_id.as_ref(),
            actual.last().map(|event| &event.event_id)
        );
        assert_eq!(report.title, "Pinned title");
        assert!(report.archived && report.pinned);
    }

    #[test]
    fn fork_has_its_own_summary_and_deletion_removes_only_that_session() {
        let fixture = Fixture::new();
        let sid = "source";
        let store = fixture.store();
        let first = started(sid);
        store.append(&first).unwrap();
        let anchor = TraceEvent::new(
            sid,
            Some(first.event_id),
            EventKind::UserMessage {
                content: "Original title".into(),
                attachments: Vec::new(),
            },
        );
        store.append(&anchor).unwrap();
        let last = TraceEvent::new(
            sid,
            Some(anchor.event_id.clone()),
            EventKind::Error {
                message: "after anchor".into(),
            },
        );
        store.append(&last).unwrap();
        let (fork, head) = store.fork_session(sid, Some(&anchor.event_id)).unwrap();
        let summary = store.summarize_session(&fork).unwrap();
        assert_eq!(summary.title, "⑂ Original title");
        assert_eq!(summary.event_count, 2);
        assert_eq!(summary.errors, 0);
        assert_ne!(summary.last_event_id.as_ref(), Some(&anchor.event_id));
        store.delete_session(&fork).unwrap();
        let pending = TraceEvent::new(
            &fork,
            head,
            EventKind::Error {
                message: "late event".into(),
            },
        );
        assert!(store.append(&pending).is_err());
        assert!(!store.meta_path(&fork).exists());
        assert!(!store.session_dir(&fork).exists());
        assert_eq!(fixture.store().list_sessions().unwrap()[0].event_count, 3);
    }
}

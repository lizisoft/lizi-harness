//! A process may stop in the middle of the final JSONL append. Recover only
//! that incomplete suffix. Interior corruption still requires manual review.
use super::EventStore;
use anyhow::{anyhow, Context, Result};
use lizi_protocol::{new_id, EventKind, TraceEvent};
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::Path;

struct TraceRead {
    events: Vec<TraceEvent>,
    torn_tail: Option<(u64, Vec<u8>)>,
}

fn read_trace(path: &Path) -> Result<TraceRead> {
    let file = File::open(path).with_context(|| format!("cannot open session trace {path:?}"))?;
    let mut input = BufReader::new(file);
    let mut events = Vec::new();
    let mut line = Vec::new();
    let (mut offset, mut line_number) = (0, 0);
    loop {
        line.clear();
        let size = input.read_until(b'\n', &mut line)?;
        if size == 0 {
            break;
        }
        line_number += 1;
        if !line.iter().all(u8::is_ascii_whitespace) {
            match serde_json::from_slice::<TraceEvent>(&line) {
                Ok(event) => events.push(event),
                Err(error)
                    if !line.ends_with(b"\n")
                        && (error.is_eof()
                            || (!error.is_data()
                                && std::str::from_utf8(&line)
                                    .err()
                                    .is_some_and(|e| e.error_len().is_none()))) =>
                {
                    // An unfinished append can contain incomplete UTF-8 too.
                    return Ok(TraceRead {
                        events,
                        torn_tail: Some((offset, line)),
                    });
                }
                Err(error) => {
                    return Err(error)
                        .with_context(|| format!("corrupt trace event at line {line_number}"))
                }
            }
        }
        offset += size as u64;
    }
    Ok(TraceRead {
        events,
        torn_tail: None,
    })
}

fn write_private_new(path: &Path, write: impl FnOnce(&mut File) -> Result<()>) -> Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(path)?;
    let result = write(&mut file).and_then(|()| file.sync_all().map_err(Into::into));
    drop(file);
    if result.is_err() {
        let _ = fs::remove_file(path);
    }
    result
}

fn replace(path: &Path, write: impl FnOnce(&mut File) -> Result<()>) -> Result<()> {
    if let Ok(metadata) = fs::symlink_metadata(path) {
        anyhow::ensure!(
            metadata.is_file() && !metadata.file_type().is_symlink(),
            "cannot replace redirected resource {path:?}"
        );
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            anyhow::ensure!(
                metadata.file_attributes() & 0x400 == 0,
                "cannot replace redirected resource {path:?}"
            );
        }
    }
    let tmp = path.with_file_name(new_id(".lizi-atomic"));
    write_private_new(&tmp, write)?;
    if let Err(error) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(error).context("atomic file replacement failed; original retained");
    }
    Ok(())
}

pub(super) fn replace_bytes(path: &Path, bytes: &[u8]) -> Result<()> {
    replace(path, |file| {
        file.write_all(bytes)?;
        Ok(())
    })
}

impl EventStore {
    pub(super) fn read_trace_strict(&self, session_id: &str) -> Result<Vec<TraceEvent>> {
        Self::validate_session_id(session_id)?;
        let read = read_trace(&self.trace_path(session_id))?;
        if read.torn_tail.is_some() {
            return Err(anyhow!("会话日志末尾未完整写入，需要恢复后再继续"));
        }
        Ok(read.events)
    }

    pub(super) fn read_trace_with_recovery(&self, session_id: &str) -> Result<Vec<TraceEvent>> {
        Self::validate_session_id(session_id)?;
        let path = self.trace_path(session_id);
        let read = read_trace(&path)?;
        if read.torn_tail.is_none() {
            return Ok(read.events);
        }

        // Do not repair a file while a tool or turn is still active. Recheck
        // after taking both leases, in the same order as turn execution.
        let _turn = self.try_turn_writer(session_id)?;
        let _index = self.lock_session_index()?;
        let mut read = read_trace(&path)?;
        let Some((offset, tail)) = read.torn_tail else {
            return Ok(read.events);
        };
        let guard = TraceEvent::new(
            session_id,
            read.events.last().map(|event| event.event_id.clone()),
            EventKind::RecoveryGuard {
                uncertain: true,
                read_only: true,
            },
        );
        // Preserve the damaged suffix before attempting the repair. Do not
        // truncate then append: another crash between those operations would
        // erase evidence that the previous action has an unknown outcome.
        let backup = self
            .session_dir(session_id)
            .join(format!("{}.bin", new_id("trace-torn")));
        write_private_new(&backup, |file| {
            file.write_all(&tail)?;
            Ok(())
        })?;
        replace(&path, |output| {
            let mut prefix = File::open(&path)?.take(offset);
            anyhow::ensure!(
                io::copy(&mut prefix, output)? == offset,
                "trace changed during recovery"
            );
            serde_json::to_writer(&mut *output, &guard)?;
            output.write_all(b"\n")?;
            Ok(())
        })?;
        read.events.push(guard);
        Ok(read.events)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(PathBuf);
    use std::path::PathBuf;
    impl Fixture {
        fn new() -> Self {
            Self(std::env::temp_dir().join(new_id("lizi_trace_repair_test")))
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

    #[test]
    fn interrupted_tail_is_backed_up_and_replaced_with_durable_guard() {
        let temp = Fixture::new();
        let store = temp.store();
        let sid = "session";
        let first = TraceEvent::new(
            sid,
            None,
            EventKind::UserMessage {
                content: "hello".into(),
                attachments: vec![],
            },
        );
        store.append(&first).unwrap();
        let path = store.trace_path(sid);
        let initial = fs::read(&path).unwrap();
        let tail = b"{\"event_id\":\"evt_interrupted\",\"broken\":\"\xe4\xb8";
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(tail)
            .unwrap();
        let lease = store.try_turn_writer(sid).unwrap();
        assert!(
            store.load_events(sid).is_err(),
            "cannot recover during an active run"
        );
        assert_eq!(
            fs::read(&path).unwrap(),
            [initial.as_slice(), tail].concat()
        );
        drop(lease);
        let state = store.load_events(sid).unwrap();
        assert_eq!(state.len(), 2);
        assert_eq!(state[1].parent_id.as_ref(), Some(&first.event_id));
        assert!(matches!(
            state[1].kind,
            EventKind::RecoveryGuard {
                uncertain: true,
                read_only: true
            }
        ));
        assert!(fs::read(&path).unwrap().starts_with(&initial));
        let backup = fs::read_dir(store.session_dir(sid))
            .unwrap()
            .flatten()
            .find(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("trace-torn_")
            })
            .unwrap();
        assert_eq!(fs::read(backup.path()).unwrap(), tail);
        assert_eq!(store.load_events(sid).unwrap().len(), 2);
        assert_eq!(store.summarize_session(sid).unwrap().event_count, 2);
        store
            .append(&TraceEvent::new(
                sid,
                Some(state[1].event_id.clone()),
                EventKind::ConstraintPinned {
                    constraint: "safe".into(),
                },
            ))
            .unwrap();
        assert_eq!(store.load_events(sid).unwrap().len(), 3);
    }

    #[test]
    fn interior_corruption_is_not_repaired_and_legacy_complete_line_is_kept() {
        let temp = Fixture::new();
        let store = temp.store();
        let sid = "session";
        let first = TraceEvent::new(
            sid,
            None,
            EventKind::ConstraintPinned {
                constraint: "old".into(),
            },
        );
        fs::create_dir(store.session_dir(sid)).unwrap();
        let path = store.trace_path(sid);
        let raw = serde_json::to_vec(&first).unwrap();
        fs::write(&path, &raw).unwrap();
        assert_eq!(store.load_events(sid).unwrap().len(), 1);
        assert_eq!(fs::read(&path).unwrap(), raw);
        let damaged = [raw.as_slice(), b"\n{bad}\n", raw.as_slice()].concat();
        fs::write(&path, &damaged).unwrap();
        assert!(store.load_events(sid).is_err());
        assert_eq!(fs::read(&path).unwrap(), damaged);
    }

    #[test]
    fn unrecognized_schema_is_not_mistaken_for_an_incomplete_append() {
        let temp = Fixture::new();
        let store = temp.store();
        let sid = "session";
        fs::create_dir(store.session_dir(sid)).unwrap();
        let path = store.trace_path(sid);
        let raw=br#"{"event_id":"id","parent_id":null,"session_id":"session","timestamp":"2026-12-24T00:00:00Z","kind":{"type":"unknown_future_event"}}"#;
        fs::write(&path, raw).unwrap();
        assert!(store.load_events(sid).is_err());
        assert_eq!(fs::read(&path).unwrap(), raw);
    }

    #[test]
    fn malformed_configuration_is_kept_and_unknown_fields_survive_updates() {
        let temp = Fixture::new();
        let store = temp.store();
        let path = store.config_path();
        let broken = b"{malformed configuration";
        fs::write(&path, broken).unwrap();
        assert!(store.save_config(&store.load_config()).is_err());
        assert_eq!(fs::read(&path).unwrap(), broken);
        let mut value = serde_json::to_value(super::super::HarnessConfig::default()).unwrap();
        value["legacy_extension"] = serde_json::json!({"keep":true});
        fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        let mut config = store.load_config();
        config.max_steps = 31;
        store.save_config(&config).unwrap();
        let updated: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(updated["legacy_extension"]["keep"], true);
        assert_eq!(updated["max_steps"], 31);
    }
}

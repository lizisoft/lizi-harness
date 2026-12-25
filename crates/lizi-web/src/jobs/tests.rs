use super::*;
use lizi_protocol::{EventKind, ToolCall, TraceEvent, Usage};
use lizi_store::{EventStore, HarnessConfig, ProjectEntry};
use std::fs;

struct Workspace(PathBuf);
impl Workspace {
    fn new() -> Self {
        let root = std::env::temp_dir().join(new_id("lizi_jobs_test"));
        fs::create_dir_all(&root).unwrap();
        Self(root.canonicalize().unwrap())
    }
    fn state(&self, project: bool) -> AppState {
        let store = EventStore::default_in_workspace(&self.0).unwrap();
        let mut cfg = HarnessConfig::default();
        cfg.execution_mode = lizi_protocol::ExecutionMode::Auto;
        cfg.auto_verify_command = "irrelevant command that must not execute".into();
        cfg.repo_map_enabled = false;
        if project {
            let path = self.0.join("project");
            fs::create_dir_all(&path).unwrap();
            cfg.projects.push(ProjectEntry {
                id: "synthetic".into(),
                name: "synthetic".into(),
                path: path.to_string_lossy().into_owned(),
            });
            cfg.active_project_id = Some("synthetic".into());
        }
        store.save_config(&cfg).unwrap();
        AppState::from_workspace(&self.0, store, "jobs-test".into())
    }
}
impl Drop for Workspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn request(schedule: JobSchedule, prompt: &str) -> CreateJob {
    CreateJob {
        name: "synthetic job".into(),
        prompt: prompt.into(),
        schedule,
        profile_id: Some("mock".into()),
        model: None,
        notification_channel_ids: vec![],
        expected_project_id: None,
    }
}

#[test]
fn jobs_persistence_pause_enable_cancel_and_channel_dedup() {
    let temp = Workspace::new();
    let state = temp.state(false);
    let job = create_job(
        &state,
        request(JobSchedule::Interval { seconds: 900 }, "report test"),
    )
    .unwrap();
    assert_eq!(job.status, JobStatus::Enabled);
    let (paused, _) = state.jobs.action(&job.id, "pause").unwrap();
    assert_eq!(paused.status, JobStatus::Paused);
    assert!(trigger_channel(state.clone(), &job.id, "channel", "id-1").is_err());
    state.jobs.action(&job.id, "enable").unwrap();
    let run = trigger_channel(state.clone(), &job.id, "channel", "id-1").unwrap();
    assert_eq!(
        trigger_channel(state.clone(), &job.id, "channel", "id-1").unwrap(),
        run
    );
    assert!(trigger_channel(state.clone(), &job.id, "channel", "id-2").is_err());
    assert!(state.jobs.action(&job.id, "run").is_err());
    state.jobs.action(&job.id, "cancel").unwrap();
    let reopened = JobStore::open(state.jobs.path.clone());
    assert_eq!(reopened.get(&job.id).unwrap().status, JobStatus::Cancelled);
    assert_eq!(
        reopened.get(&job.id).unwrap().runs[0].status,
        RunStatus::Cancelled
    );
    assert_eq!(
        reopened
            .trigger_channel(&job.id, "channel", "id-1")
            .unwrap(),
        run
    );
    assert!(reopened
        .trigger_channel(&job.id, "channel", "id-2")
        .is_err());
    assert!(reopened.action(&job.id, "run").is_err());
}

#[test]
fn jobs_corruption_never_overwrites_old_ledger() {
    let temp = Workspace::new();
    let path = temp.0.join("bad.json");
    let damaged = b"{ broken history";
    fs::write(&path, damaged).unwrap();
    let ledger = JobStore::open(path.clone());
    assert!(ledger.jobs().is_err());
    assert!(ledger.action("job", "run").is_err());
    assert_eq!(fs::read(path).unwrap(), damaged);
}

#[tokio::test]
async fn jobs_automatic_run_coalesces_missed_slots_and_cannot_mutate_project() {
    let temp = Workspace::new();
    let state = temp.state(true);
    let file = state.effective_workspace().join("bug.txt");
    fs::write(&file, "STATUS=BROKEN").unwrap();
    let job = create_job(
        &state,
        request(JobSchedule::Interval { seconds: 10 }, "fix bug.txt"),
    )
    .unwrap();
    let due = job.next_run_at.unwrap();
    let work = state.jobs.claim(due + 35).unwrap().unwrap();
    assert_eq!(work.run.due_at, due);
    assert!(state.jobs.claim(due + 35).unwrap().is_none());
    assert!(state.jobs.action(&job.id, "run").is_err());
    assert_eq!(state.jobs.get(&job.id).unwrap().next_run_at, Some(due + 40));
    execution::run_work(&state, work).await.unwrap();
    let saved = state.jobs.get(&job.id).unwrap();
    let run = &saved.runs[0];
    assert_eq!(run.status, RunStatus::Succeeded);
    assert_eq!(fs::read_to_string(file).unwrap(), "STATUS=BROKEN");
    let store = job_store(&state, &saved).unwrap();
    let events = store
        .load_events(run.session_id.as_deref().unwrap())
        .unwrap();
    let results: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::ToolCallCompleted { result } => Some(result),
            _ => None,
        })
        .collect();
    assert!(results.iter().any(|r| r.tool_name == "read_file" && r.ok));
    assert!(results
        .iter()
        .any(|r| r.tool_name == "apply_patch" && !r.ok));
    assert!(!events
        .iter()
        .any(|evt| matches!(evt.kind, EventKind::VerifierStarted { .. })));
}

#[tokio::test]
async fn jobs_restart_resumes_same_read_only_session_but_unknown_tool_is_not_replayed() {
    let temp = Workspace::new();
    let state = temp.state(false);
    let safe = create_job(
        &state,
        request(JobSchedule::Once { at: now() }, "inspect this request"),
    )
    .unwrap();
    let work = state.jobs.claim(now()).unwrap().unwrap();
    let session = "ses_safe_jobs";
    let append_event = |kind| {
        let event = TraceEvent::new(session, None, kind);
        state.root_store.append(&event).unwrap();
    };
    append_event(EventKind::SessionStarted {
        provider: "mock".into(),
        model: "demo-mock".into(),
        workspace: state.general_workspace.to_string_lossy().into_owned(),
        forked_from: None,
    });
    append_event(EventKind::UserMessage {
        content: safe.prompt.clone(),
        attachments: vec![],
    });
    state
        .jobs
        .attach_session(&safe.id, &work.run.id, session)
        .unwrap();
    drop(work);
    let state = temp.state(false);
    state.jobs.recover(&state).unwrap();
    assert_eq!(
        state.jobs.get(&safe.id).unwrap().runs[0].status,
        RunStatus::Queued
    );
    let resumed = state.jobs.claim(now()).unwrap().unwrap();
    execution::run_work(&state, resumed).await.unwrap();
    let actual = state.jobs.get(&safe.id).unwrap();
    assert_eq!(actual.runs[0].status, RunStatus::Succeeded);
    assert_eq!(actual.runs[0].session_id.as_deref(), Some(session));
    let events = state.root_store.load_events(session).unwrap();
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e.kind, EventKind::UserMessage { .. }))
            .count(),
        1
    );

    let unsafe_job = create_job(
        &state,
        request(
            JobSchedule::Once { at: now() },
            "inspect after interrupted write",
        ),
    )
    .unwrap();
    let work = state.jobs.claim(now()).unwrap().unwrap();
    let unsafe_session = "ses_unsafe_jobs";
    let call = ToolCall {
        id: "uncertain-call".into(),
        name: "apply_patch".into(),
        arguments: serde_json::json!({"path":"uncertain.txt","full_content":"never repeat"}),
    };
    for kind in [
        EventKind::SessionStarted {
            provider: "mock".into(),
            model: "demo-mock".into(),
            workspace: state.general_workspace.to_string_lossy().into_owned(),
            forked_from: None,
        },
        EventKind::UserMessage {
            content: unsafe_job.prompt.clone(),
            attachments: vec![],
        },
        EventKind::LlmResponse {
            step: 1,
            content: String::new(),
            reasoning: None,
            tool_calls: vec![call.clone()],
            usage: Usage::default(),
            latency_ms: 0,
        },
        EventKind::ToolCallStarted { call },
    ] {
        state
            .root_store
            .append(&TraceEvent::new(unsafe_session, None, kind))
            .unwrap();
    }
    state
        .jobs
        .attach_session(&unsafe_job.id, &work.run.id, unsafe_session)
        .unwrap();
    let unsafe_run_id = work.run.id.clone();
    drop(work);
    let state = temp.state(false);
    state.jobs.recover(&state).unwrap();
    let job = state.jobs.get(&unsafe_job.id).unwrap();
    let run = job.run(&unsafe_run_id).unwrap();
    assert_eq!(run.status, RunStatus::Interrupted);
    assert!(run.uncertain);
    assert!(state.jobs.claim(now()).unwrap().is_none());
    state.jobs.resume(&job.id, &run.id).unwrap();
    let work = state.jobs.claim(now()).unwrap().unwrap();
    execution::run_work(&state, work).await.unwrap();
    assert!(!state.general_workspace.join("uncertain.txt").exists());
    let events = state.root_store.load_events(unsafe_session).unwrap();
    assert_eq!(events.iter().filter(|e| matches!(&e.kind, EventKind::ToolCallStarted { call } if call.id == "uncertain-call")).count(), 1);
}

use super::*;
use crate::{
    is_masked_api_key, mask_api_key,
    security::{is_loopback_host, is_loopback_origin, redact_config, restore_masked_keys},
    state::McpPool,
};
use anyhow::anyhow;
use axum::{
    body::{to_bytes, Body},
    extract::{Path, Request},
    http::{header, HeaderValue, Method, StatusCode},
    response::Response,
};
use lizi_protocol::{
    new_id, ApprovalDecision, EventKind, ExecutionMode, OutputDetail, SessionKind, SessionMeta,
    TraceEvent, TurnStatus, Usage,
};
use lizi_runtime::{RunControl, TurnOutcome};
use lizi_sandbox::{CheckpointManager, ProcessManager};
use lizi_store::{EventStore, HarnessConfig, McpServerConfig};
use std::{
    collections::HashMap,
    fs,
    path::PathBuf,
    sync::{Arc, Mutex, RwLock},
    time::Duration,
};
use tokio::sync::{broadcast, mpsc, Mutex as AsyncMutex};
use tower::ServiceExt;

struct TestWorkspace(PathBuf);

impl TestWorkspace {
    fn new() -> Self {
        let path = std::env::temp_dir().join(new_id("lizi_web_test"));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    fn app_state(&self) -> AppState {
        AppState {
            instance_id: "test-instance".into(),
            root_store: EventStore::new(self.0.join("store")).unwrap(),
            jobs: Arc::new(crate::jobs::JobStore::open(self.0.join("store/jobs.json"))),
            channels: crate::channels::ChannelStore::new(self.0.join("store/channels.json")),
            general_workspace: self.0.clone(),
            active_workspace: Arc::new(RwLock::new(None)),
            project_lease: Arc::new(tokio::sync::RwLock::new(())),
            trusted_workspace: Arc::new(RwLock::new(None)),
            active_runs: Arc::new(Mutex::new(HashMap::new())),
            processes: Arc::new(ProcessManager::new()),
            mcp_pool: Arc::new(AsyncMutex::new(McpPool::default())),
            revision_transport: Arc::default(),
        }
    }
}

impl Drop for TestWorkspace {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn chat_done_reports_every_terminal_status_and_failure_details() {
    for (status, serialized, ok) in [
        (TurnStatus::Verified, "verified", true),
        (TurnStatus::Unverified, "unverified", true),
        (TurnStatus::VerificationFailed, "verification_failed", false),
        (TurnStatus::Partial, "partial", false),
        (TurnStatus::BudgetExhausted, "budget_exhausted", false),
        (TurnStatus::Aborted, "aborted", false),
        (TurnStatus::Error, "error", false),
    ] {
        let result = chat_done_payload(
            Ok(TurnOutcome {
                status,
                verification_failure: (status == TurnStatus::VerificationFailed)
                    .then(|| "verification command failed".into()),
                session_id: "session".into(),
                final_answer: if status == TurnStatus::Error {
                    "provider failed"
                } else {
                    "Done"
                }
                .into(),
                steps: 2,
                total_usage: Usage {
                    input_tokens: 400,
                    raw_input_tokens: 1000,
                    cache_read_tokens: 600,
                    estimated: true,
                    price_table_version: Some("test-price-table".into()),
                    ..Usage::default()
                },
                budget_stopped: status == TurnStatus::BudgetExhausted,
                aborted: status == TurnStatus::Aborted,
            }),
            "session",
        );
        assert_eq!(result["status"], serialized);
        assert_eq!(result["ok"], ok);
        assert_eq!(result["aborted"], status == TurnStatus::Aborted);
        assert_eq!(result["usage"]["raw_input_tokens"], 1000);
        assert_eq!(result["usage"]["input_tokens"], 400);
        assert_eq!(result["usage"]["cache_read_tokens"], 600);
        assert_eq!(result["usage"]["estimated"], true);
        assert_eq!(result["usage"]["price_table_version"], "test-price-table");
        if status == TurnStatus::VerificationFailed {
            assert_eq!(
                result["verification_failure"],
                "verification command failed"
            );
        }
        if status == TurnStatus::Error {
            assert_eq!(result["error"], "provider failed");
        }
    }

    let broken = chat_done_payload(Err(anyhow!("trace write failed")), "session");
    assert_eq!(broken["session_id"], "session");
    assert_eq!(broken["status"], "error");
    assert_eq!(broken["ok"], false);
    assert_eq!(broken["error"], "trace write failed");
}

#[tokio::test]
async fn stale_model_destinations_and_invalid_uploads_are_rejected_before_start() {
    let temp = TestWorkspace::new();
    let state = temp.app_state();
    let cfg = HarnessConfig::default();
    state.root_store.save_config(&cfg).unwrap();
    let profile = cfg.active_profile();
    let binding = policy::binding(&cfg, &profile);
    let mut changed = cfg.clone();
    changed
        .profiles
        .iter_mut()
        .find(|p| p.id == profile.id)
        .unwrap()
        .api_key = "new synthetic credential".into();
    policy::validate(&mut changed, &cfg).unwrap();
    assert_ne!(
        policy::binding(&changed, &changed.active_profile()),
        binding
    );
    state.root_store.save_config(&changed).unwrap();
    for (payload, status) in [
        (
            json!({"model_binding":binding, "prompt":"expired"}),
            StatusCode::CONFLICT,
        ),
        (
            json!({"prompt":"a","attachments":[{"name":"f","content":"x".repeat(512*1024+1)}]}),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({"attachments":[{"name":"e","saved_path":".lizi/uploads/up_../../config.json"}]}),
            StatusCode::BAD_REQUEST,
        ),
        (
            json!({"attachments":vec![json!({"name":"f","content":"x"});33]}),
            StatusCode::BAD_REQUEST,
        ),
    ] {
        let req = serde_json::from_value(payload).unwrap();
        assert_eq!(
            chat_stream(State(state.clone()), Json(req)).await.status(),
            status
        );
    }
    let stale = serde_json::from_value(
        json!({"project_id":"other","name":"hello.txt","content_base64":"eA=="}),
    )
    .unwrap();
    assert_eq!(
        upload_file(State(state.clone()), Json(stale))
            .await
            .status(),
        StatusCode::CONFLICT
    );
    assert!(state.root_store.list_sessions().unwrap().is_empty());
    assert!(!state.general_workspace.join(".lizi/uploads").exists());
}

#[tokio::test]
async fn general_chat_stream_skips_configured_mcp_and_reports_its_terminal_status() {
    let temp = TestWorkspace::new();
    let state = temp.app_state();
    let mut config = HarnessConfig::default();
    assert_eq!(config.execution_mode, ExecutionMode::Ask);
    config.mcp_servers.push(McpServerConfig {
        name: "test-server".into(),
        command: temp
            .0
            .join("unavailable-server")
            .to_string_lossy()
            .into_owned(),
        args: Vec::new(),
        env: HashMap::new(),
        enabled: true,
    });
    state.root_store.save_config(&config).unwrap();
    let request: ChatStreamReq = serde_json::from_value(json!({
        "prompt": "Hello",
        "profile_id": "mock",
    }))
    .unwrap();
    let response = chat_stream(State(state.clone()), Json(request)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let body = tokio::time::timeout(
        Duration::from_secs(10),
        to_bytes(response.into_body(), 256 * 1024),
    )
    .await
    .unwrap()
    .unwrap();
    let body = std::str::from_utf8(&body).unwrap();
    let done = body
        .split("\n\n")
        .find_map(|event| {
            let (name, data) = event.split_once('\n')?;
            (name == "event: done").then(|| data.strip_prefix("data: ").unwrap())
        })
        .unwrap();
    let done: Value = serde_json::from_str(done).unwrap();
    assert_eq!(done["status"], "unverified");
    assert_eq!(done["ok"], true);
    assert!(!state.mcp_pool.lock().await.initialized);
}

#[tokio::test]
async fn rewind_web_endpoint_blocks_active_runs_and_appends_audited_restore() {
    let temp = TestWorkspace::new();
    let store = EventStore::default_in_workspace(&temp.0).unwrap();
    let state = AppState::from_workspace(&temp.0, store.clone(), "rewind-test".into());
    *state.active_workspace.write().unwrap() = Some(temp.0.clone());
    let session_id = new_id("session");
    let start = TraceEvent::new(
        &session_id,
        None,
        EventKind::SessionStarted {
            provider: "mock".into(),
            model: "mock".into(),
            workspace: temp.0.to_string_lossy().into_owned(),
            forked_from: None,
        },
    );
    store.append(&start).unwrap();
    let file = temp.0.join("document.txt");
    fs::write(&file, "before edit").unwrap();
    let checkpoint_id = CheckpointManager::new(state.root_store.checkpoints_dir(&session_id))
        .write_checked(&file, Some(b"before edit"), b"after edit", "test edit")
        .unwrap();
    let snapshot = TraceEvent::new(
        &session_id,
        Some(start.event_id.clone()),
        EventKind::CheckpointCreated {
            checkpoint_id: checkpoint_id.clone(),
            path: "document.txt".into(),
            reason: "test edit".into(),
        },
    );
    state.root_store.append(&snapshot).unwrap();

    state
        .active_runs
        .lock()
        .unwrap()
        .insert(session_id.clone(), RunControl::new());
    let request = || {
        Json(RewindReq {
            checkpoint_id: checkpoint_id.clone(),
        })
    };
    let busy = rewind_checkpoint(State(state.clone()), Path(session_id.clone()), request()).await;
    assert_eq!(busy.status(), StatusCode::CONFLICT);
    assert_eq!(fs::read_to_string(&file).unwrap(), "after edit");
    assert_eq!(state.root_store.load_events(&session_id).unwrap().len(), 2);

    state.active_runs.lock().unwrap().remove(&session_id);
    let restored =
        rewind_checkpoint(State(state.clone()), Path(session_id.clone()), request()).await;
    assert_eq!(restored.status(), StatusCode::OK);
    assert_eq!(fs::read_to_string(&file).unwrap(), "before edit");
    let events = state.root_store.load_events(&session_id).unwrap();
    let recorded = events.last().unwrap();
    assert_eq!(events.len(), 4);
    assert_eq!(events[2].parent_id.as_ref(), Some(&snapshot.event_id));
    assert!(
        matches!(&events[2].kind,EventKind::CheckpointCreated{checkpoint_id:new_id,path,reason}
        if new_id!=&checkpoint_id && path=="document.txt" && reason==&format!("recovery: {checkpoint_id}"))
    );
    assert_eq!(recorded.parent_id.as_ref(), Some(&events[2].event_id));
    assert!(matches!(&recorded.kind, EventKind::CheckpointRewound {
        checkpoint_id: id, restored_files: 1,
    } if id == &checkpoint_id));
}

#[tokio::test]
async fn closing_sse_denies_pending_approval_without_aborting_the_turn() {
    let (trace, source) = broadcast::channel(1);
    let (client, stream) = mpsc::channel(1);
    let control = RunControl::new();
    let decision = control.register_approval("pending");
    let forwarder = tokio::spawn(forward_chat_trace(source, client, control.clone()));

    drop(stream);
    tokio::time::timeout(Duration::from_secs(1), forwarder)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(trace.receiver_count(), 0);
    assert_eq!(
        decision.await.unwrap_or(ApprovalDecision::Deny),
        ApprovalDecision::Deny
    );
    assert!(!control.is_aborted());
}

#[tokio::test]
async fn detached_snapshot_client_allows_resolution_then_rejects_late_decisions() {
    let (trace, source) = broadcast::channel(1);
    let (client, stream) = mpsc::channel(1);
    let control = RunControl::new();
    let first = control.register_approval("first");
    let expired = control.register_approval("expired");
    drop(stream);
    let forwarder = tokio::spawn(forward_reconnectable(
        source,
        client,
        control.clone(),
        Duration::from_millis(100),
    ));
    tokio::task::yield_now().await;
    assert_eq!(trace.receiver_count(), 1);
    assert_eq!(control.pending_approval_ids().len(), 2);
    assert!(control.resolve_approval("first", ApprovalDecision::AllowOnce));
    assert_eq!(first.await.unwrap(), ApprovalDecision::AllowOnce);
    assert!(!control.resolve_approval("first", ApprovalDecision::AllowSession));
    tokio::time::timeout(Duration::from_secs(3), forwarder)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(trace.receiver_count(), 0);
    assert!(expired.await.is_err());
    assert!(!control.resolve_approval("expired", ApprovalDecision::AllowOnce));
    assert!(!control.is_aborted());
}

#[tokio::test]
async fn lagged_snapshot_stream_instructs_client_to_resync_without_replaying_approvals() {
    let (trace, source) = broadcast::channel(1);
    let (client, mut stream) = mpsc::channel(1);
    let control = RunControl::new();
    let approval = control.register_approval("pending");
    for message in ["first", "second"] {
        trace
            .send(TraceEvent::new(
                "session",
                None,
                EventKind::Error {
                    message: message.into(),
                },
            ))
            .unwrap();
    }
    let forwarder = tokio::spawn(forward_reconnectable(
        source,
        client,
        control.clone(),
        Duration::from_secs(2),
    ));
    assert!(tokio::time::timeout(Duration::from_secs(1), stream.recv())
        .await
        .unwrap()
        .is_some());
    assert!(control.resolve_approval("pending", ApprovalDecision::Deny));
    assert_eq!(approval.await.unwrap(), ApprovalDecision::Deny);
    drop(trace);
    forwarder.await.unwrap();
}

#[tokio::test]
async fn lagged_sse_denies_lost_approval_and_keeps_forwarding_trace() {
    let (trace, source) = broadcast::channel(1);
    let (client, mut stream) = mpsc::channel(1);
    let control = RunControl::new();
    let decision = control.register_approval("lost");
    for reason in ["missed trace", "latest trace"] {
        trace
            .send(TraceEvent::new(
                "session",
                None,
                EventKind::Error {
                    message: reason.into(),
                },
            ))
            .unwrap();
    }
    let forwarder = tokio::spawn(forward_chat_trace(source, client, control.clone()));

    let decision = tokio::time::timeout(Duration::from_secs(1), decision)
        .await
        .unwrap();
    assert_eq!(
        decision.unwrap_or(ApprovalDecision::Deny),
        ApprovalDecision::Deny
    );
    assert!(stream.recv().await.is_some());
    assert!(!control.is_aborted());
    drop(trace);
    forwarder.await.unwrap();
}

#[test]
fn api_key_masking_and_restoration_round_trip() {
    assert_eq!(mask_api_key(""), "");
    assert_eq!(mask_api_key("short"), "••••••••");
    let masked = mask_api_key("sk-live-1234567890abcd");
    assert!(is_masked_api_key(&masked));
    assert!(masked.starts_with("sk-l"));
    assert!(masked.ends_with("abcd"));
    assert!(!masked.contains("1234567890"));

    let mut stored = HarnessConfig::default();
    stored.profiles[0].api_key = "sk-real-secret-value-9999".into();

    let mut incoming = redact_config(&stored);
    assert!(is_masked_api_key(&incoming.profiles[0].api_key));
    assert_ne!(incoming.profiles[0].api_key, "sk-real-secret-value-9999");

    // Unchanged masked key must restore the real key on save
    restore_masked_keys(&mut incoming, &stored).unwrap();
    assert_eq!(incoming.profiles[0].api_key, "sk-real-secret-value-9999");

    // Replacing with a brand-new key must keep the new key
    let mut updated = redact_config(&stored);
    updated.profiles[0].api_key = "sk-brand-new-key-0001".into();
    restore_masked_keys(&mut updated, &stored).unwrap();
    assert_eq!(updated.profiles[0].api_key, "sk-brand-new-key-0001");
}

#[test]
fn loopback_host_and_origin_guards_reject_external_domains() {
    assert!(is_loopback_host("127.0.0.1:7860"));
    assert!(is_loopback_host("localhost:7860"));
    assert!(is_loopback_host("[::1]:7860"));
    assert!(!is_loopback_host("evil.com:7860"));
    assert!(!is_loopback_host("127.0.0.1.evil.com"));
    assert!(!is_loopback_host("localhost:not-a-port"));
    assert!(!is_loopback_host("[::1].invalid"));

    assert!(is_loopback_origin("http://127.0.0.1:7860"));
    assert!(is_loopback_origin("http://localhost:7860"));
    assert!(is_loopback_origin("http://[::1]:7860"));
    assert!(!is_loopback_origin("https://evil.example.com"));
    assert!(!is_loopback_origin("null"));
}

fn request(method: Method, uri: &str, body: Option<Value>) -> Request {
    let builder = Request::builder()
        .method(method)
        .uri(uri)
        .header(header::HOST, "localhost:7860");
    if let Some(body) = body {
        builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body.to_string()))
            .unwrap()
    } else {
        builder.body(Body::empty()).unwrap()
    }
}

async fn send(router: &Router, req: Request) -> Response {
    router.clone().oneshot(req).await.unwrap()
}

async fn read_json(response: Response) -> Value {
    serde_json::from_slice(&to_bytes(response.into_body(), 256 * 1024).await.unwrap()).unwrap()
}

#[tokio::test]
async fn session_list_respects_archive_selection_and_hides_internal_sessions() {
    let temp = TestWorkspace::new();
    let state = temp.app_state();
    for (id, kind, archived) in [
        ("active", SessionKind::Chat, false),
        ("archived", SessionKind::Chat, true),
        ("internal", SessionKind::Internal, false),
    ] {
        state
            .root_store
            .append(&TraceEvent::new(
                id,
                None,
                EventKind::SessionStarted {
                    provider: "mock".into(),
                    model: "mock".into(),
                    workspace: ".".into(),
                    forked_from: None,
                },
            ))
            .unwrap();
        state
            .root_store
            .save_meta(
                id,
                &SessionMeta {
                    kind,
                    archived,
                    ..SessionMeta::default()
                },
            )
            .unwrap();
    }

    let router = build_router(state);
    for (uri, expected_id) in [
        ("/api/sessions", "active"),
        ("/api/sessions?archived=true", "archived"),
    ] {
        let response = send(&router, request(Method::GET, uri, None)).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body = read_json(response).await;
        let sessions = body["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0]["session_id"], expected_id);
    }
}

#[tokio::test]
async fn health_is_loopback_only_and_contains_the_instance_identity() {
    let temp = TestWorkspace::new();
    let router = build_router(temp.app_state());
    let healthy = send(&router, request(Method::GET, "/api/health", None)).await;
    assert_eq!(healthy.status(), StatusCode::OK);
    let body = read_json(healthy).await;
    assert_eq!(body["ok"], true);
    assert_eq!(body["service"], STUDIO_SERVICE);
    assert_eq!(body["instance_id"], "test-instance");
    assert!(body.get("workspace").is_none());

    for (name, value) in [
        ("host", "external.invalid"),
        ("origin", "https://external.invalid"),
        ("origin", "http://localhost:7881"),
        ("sec-fetch-site", "cross-site"),
    ] {
        let mut req = request(Method::GET, "/api/health", None);
        req.headers_mut()
            .insert(name, HeaderValue::from_static(value));
        assert_eq!(
            send(&router, req).await.status(),
            StatusCode::FORBIDDEN,
            "{name}"
        );
    }
}

#[tokio::test]
async fn config_round_trips_preferences_and_keeps_keys_bound_to_their_saved_endpoint() {
    let temp = TestWorkspace::new();
    let state = temp.app_state();
    let router = build_router(state.clone());
    let mut cfg = HarnessConfig::default();
    let profile = cfg
        .profiles
        .iter_mut()
        .find(|profile| profile.id == "openai")
        .unwrap();
    const SYNTHETIC_KEY: &str = "sk-synthetic-for-web-route-tests-12345";
    profile.api_key = SYNTHETIC_KEY.into();
    state.root_store.save_config(&cfg).unwrap();

    let response = send(&router, request(Method::GET, "/api/config", None)).await;
    assert_eq!(response.status(), StatusCode::OK);
    let payload = read_json(response).await;
    assert!(!payload.to_string().contains(SYNTHETIC_KEY));
    let mut inbound: HarnessConfig = serde_json::from_value(payload["config"].clone()).unwrap();
    let incoming = inbound
        .profiles
        .iter()
        .find(|profile| profile.id == "openai")
        .unwrap();
    assert!(is_masked_api_key(&incoming.api_key));
    let mut foreign = incoming.clone();
    foreign.api_base = "http://127.0.0.1:1/v1".into();

    let model_test = send(
        &router,
        request(
            Method::POST,
            "/api/config/test",
            Some(json!({"profile": foreign})),
        ),
    )
    .await;
    assert_eq!(model_test.status(), StatusCode::BAD_REQUEST);
    let model_discovery = send(&router, request(Method::POST, "/api/config/models", Some(json!({
        "profile_id": foreign.id, "provider": foreign.provider, "api_base": foreign.api_base, "api_key": foreign.api_key,
    })))).await;
    assert_eq!(model_discovery.status(), StatusCode::BAD_REQUEST);

    let mut tampered = inbound.clone();
    tampered
        .profiles
        .iter_mut()
        .find(|profile| profile.id == "openai")
        .unwrap()
        .api_base = foreign.api_base;
    let save = send(
        &router,
        request(
            Method::POST,
            "/api/config",
            Some(serde_json::to_value(&tampered).unwrap()),
        ),
    )
    .await;
    assert_eq!(save.status(), StatusCode::BAD_REQUEST);
    inbound.output_detail = OutputDetail::Concise;
    inbound.repo_map_enabled = false;
    let save = send(
        &router,
        request(
            Method::POST,
            "/api/config",
            Some(serde_json::to_value(&inbound).unwrap()),
        ),
    )
    .await;
    assert_eq!(save.status(), StatusCode::OK);
    let body = read_json(save).await;
    assert_eq!(body["config"]["output_detail"], "concise");
    assert_eq!(body["config"]["repo_map_enabled"], false);
    assert!(!body.to_string().contains(SYNTHETIC_KEY));
    let stored = state.root_store.load_config();
    assert_eq!(
        stored
            .profiles
            .iter()
            .find(|profile| profile.id == "openai")
            .unwrap()
            .api_key,
        SYNTHETIC_KEY
    );
}

#[tokio::test]
async fn project_route_switches_workspaces_and_returns_to_general_chat() {
    let temp = TestWorkspace::new();
    let state = temp.app_state();
    let router = build_router(state.clone());
    let mut project_ids = Vec::new();
    for name in ["项目 甲", "项目 乙"] {
        let path = temp.0.join(name);
        fs::create_dir(&path).unwrap();
        let added = send(
            &router,
            request(
                Method::POST,
                "/api/projects",
                Some(json!({ "name": name, "path": path })),
            ),
        )
        .await;
        assert_eq!(added.status(), StatusCode::OK);
        let body = read_json(added).await;
        assert_eq!(body["has_project"], true);
        assert_eq!(body["project"]["name"], name);
        project_ids.push(body["project"]["id"].as_str().unwrap().to_owned());
    }
    let switch = send(
        &router,
        request(
            Method::POST,
            "/api/projects/select",
            Some(json!({"project_id": project_ids[0]})),
        ),
    )
    .await;
    assert_eq!(switch.status(), StatusCode::OK);
    let selected = read_json(switch).await;
    assert_eq!(selected["project"]["name"], "项目 甲");
    assert!(state
        .current_project_workspace()
        .unwrap()
        .ends_with("项目 甲"));
    let exit = send(
        &router,
        request(
            Method::POST,
            "/api/projects/select",
            Some(json!({"project_id": null})),
        ),
    )
    .await;
    assert_eq!(exit.status(), StatusCode::OK);
    let general = read_json(exit).await;
    assert_eq!(general["has_project"], false);
    assert_eq!(general["projects"].as_array().unwrap().len(), 2);
    let cfg = read_json(send(&router, request(Method::GET, "/api/config", None)).await).await;
    assert_eq!(cfg["has_project"], false);
    assert_eq!(cfg["workspace"], "");
    assert!(state.current_project_workspace().is_none());
}

async fn chat_prefix(router: &Router, detail: Option<OutputDetail>) -> String {
    let response = send(
        router,
        request(
            Method::POST,
            "/api/chat/stream",
            Some(json!({
                "prompt": "Hello", "profile_id": "mock", "output_detail": detail,
            })),
        ),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers()[header::CONTENT_TYPE],
        "text/event-stream"
    );
    let body = tokio::time::timeout(
        Duration::from_secs(10),
        to_bytes(response.into_body(), 256 * 1024),
    )
    .await
    .unwrap()
    .unwrap();
    let text = std::str::from_utf8(&body).unwrap();
    let mut prefix = None;
    let mut done = None;
    for frame in text.split("\n\n") {
        let Some((event, payload)) = frame.split_once("\ndata: ") else {
            continue;
        };
        let value: Value = serde_json::from_str(payload).unwrap();
        if event == "event: trace" && value["kind"]["type"] == "llm_request_started" {
            prefix = value["kind"]["prefix_hash"].as_str().map(str::to_owned);
        } else if event == "event: done" {
            done = Some(value);
        }
    }
    assert_eq!(done.unwrap()["status"], "unverified");
    prefix.unwrap()
}

#[tokio::test]
async fn chat_sse_applies_request_detail_override_and_the_saved_default() {
    let temp = TestWorkspace::new();
    let state = temp.app_state();
    let router = build_router(state.clone());
    let mut config = HarnessConfig::default();
    config.output_detail = OutputDetail::Concise;
    state.root_store.save_config(&config).unwrap();

    let concise = chat_prefix(&router, None).await;
    let detailed = chat_prefix(&router, Some(OutputDetail::Detailed)).await;
    assert_ne!(concise, detailed);
    config.output_detail = OutputDetail::Detailed;
    state.root_store.save_config(&config).unwrap();
    assert_eq!(chat_prefix(&router, None).await, detailed);
    assert_eq!(
        chat_prefix(&router, Some(OutputDetail::Concise)).await,
        concise
    );
}

#[tokio::test]
async fn git_diff_omits_private_store_files_and_hard_links_from_working_tree_and_index() {
    let mut probe = std::process::Command::new("git");
    lizi_sandbox::strip_sensitive_process_env(&mut probe);
    if probe
        .arg("--version")
        .output()
        .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
    {
        return;
    }
    let temp = TestWorkspace::new();
    let workspace = temp.0.join("repository");
    fs::create_dir_all(workspace.join(".lizi")).unwrap();
    fs::create_dir_all(workspace.join("nested/.lizi")).unwrap();
    let git = |args: &[&str]| {
        let mut command = std::process::Command::new("git");
        lizi_sandbox::strip_sensitive_process_env(&mut command);
        command
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_CONFIG_GLOBAL",
                if cfg!(windows) { "NUL" } else { "/dev/null" },
            )
            .args([
                "-c",
                "core.fsmonitor=false",
                "-c",
                "core.hooksPath=.git/fixture-hooks",
                "-c",
                "core.autocrlf=false",
            ])
            .args(args)
            .current_dir(&workspace);
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "fixture git command {args:?} failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    };
    git(&["init", "-q"]);
    let files = [
        "public.txt",
        ".lizi/config.json",
        "nested/.lizi/config.json",
    ];
    for file in files {
        fs::write(workspace.join(file), "synthetic-start\n").unwrap();
    }
    fs::hard_link(
        workspace.join(files[2]),
        workspace.join("private-alias.json"),
    )
    .unwrap();
    git(&["add", "--force", "--", "."]);
    git(&[
        "-c",
        "user.name=Fixture",
        "-c",
        "user.email=fixture@example.invalid",
        "-c",
        "commit.gpgsign=false",
        "commit",
        "-qm",
        "fixture",
    ]);
    fs::write(workspace.join("public.txt"), "visible-change\n").unwrap();
    for file in &files[1..] {
        fs::write(workspace.join(file), "synthetic-private-marker\n").unwrap();
    }
    let state = temp.app_state();
    *state.active_workspace.write().unwrap() = Some(workspace.clone());
    let router = build_router(state);
    for staged in [false, true] {
        if staged {
            git(&["add", "--", "."]);
        }
        let response = send(&router, request(Method::GET, "/api/git/diff", None)).await;
        let body = read_json(response).await;
        assert_eq!(body["is_git_repo"], true);
        assert_eq!(body["files"].as_array().unwrap().len(), 1);
        assert_eq!(body["files"][0]["path"], "public.txt");
        let diff = body["diff"].as_str().unwrap();
        assert!(diff.contains("visible-change"));
        assert!(!diff.contains(".lizi"));
        assert!(!diff.contains("synthetic-private-marker"));
    }
}

#[tokio::test]
async fn switching_after_recovery_waits_for_a_refresh_but_never_queues_behind_approval() {
    let temp = TestWorkspace::new();
    let state = temp.app_state();
    let refresh = state.project_lease.read().await;
    let (guard, ()) = tokio::join!(state.change_scope(), async move {
        tokio::task::yield_now().await;
        drop(refresh);
    });
    drop(guard.expect("a short history refresh must not produce a spurious 409"));

    let _live = state.project_lease.read().await;
    state
        .active_runs
        .lock()
        .unwrap()
        .insert("awaiting".into(), RunControl::new());
    let attempt = tokio::time::timeout(Duration::from_millis(150), state.change_scope()).await;
    assert!(matches!(attempt, Ok(Err(()))));
}

#[tokio::test]
async fn workspace_session_isolation_and_projects_tree_payload() {
    let temp = TestWorkspace::new();
    let app_root = temp.0.join("app_root");
    let root_store = EventStore::default_in_workspace(&app_root).unwrap();
    let state = AppState::from_workspace(&app_root, root_store.clone(), "tree-test".into());

    // Register app_root itself as a project (portable mode collision case).
    let proj_id = "prj_root";
    let mut cfg = HarnessConfig::default();
    cfg.projects.push(lizi_store::ProjectEntry {
        id: proj_id.into(),
        name: "AppRoot".into(),
        path: app_root.to_string_lossy().into_owned(),
    });
    root_store.save_config(&cfg).unwrap();

    // Create one General Chat session (workspace = general_workspace) and one project session (workspace = app_root).
    let start_session = |sid: &str, ws: &std::path::Path, title: &str| {
        root_store
            .append(&TraceEvent::new(
                sid,
                None,
                EventKind::SessionStarted {
                    provider: "mock".into(),
                    model: "demo".into(),
                    workspace: ws.to_string_lossy().into_owned(),
                    forked_from: None,
                },
            ))
            .unwrap();
        root_store
            .update_meta(sid, Some(title.into()), None, None)
            .unwrap();
    };
    start_session("ses_general", &state.general_workspace, "通用聊天测试");
    start_session("ses_project", &app_root, "项目开发测试");

    let router = build_router(state);

    // /api/projects returns cleanly separated general_sessions and project sessions + display_path.
    let res = send(&router, request(Method::GET, "/api/projects", None)).await;
    let body = read_json(res).await;
    let gen_ids: Vec<_> = body["general_sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(gen_ids, vec!["ses_general"]);

    let proj = &body["projects"][0];
    assert!(proj["display_path"].as_str().is_some());
    assert!(!proj["display_path"].as_str().unwrap().starts_with(r"\\?\"));
    let proj_ids: Vec<_> = proj["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(proj_ids, vec!["ses_project"]);

    // /api/sessions in General Chat only returns ses_general.
    let res = send(
        &router,
        request(Method::GET, "/api/sessions?archived=false", None),
    )
    .await;
    let body = read_json(res).await;
    let listed: Vec<_> = body["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(listed, vec!["ses_general"]);

    // Select app_root project -> /api/sessions only returns ses_project.
    let res = send(
        &router,
        request(
            Method::POST,
            "/api/projects/select",
            Some(json!({ "project_id": proj_id })),
        ),
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
    let res = send(
        &router,
        request(Method::GET, "/api/sessions?archived=false", None),
    )
    .await;
    let body = read_json(res).await;
    let listed: Vec<_> = body["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(listed, vec!["ses_project"]);

    // Removing the app_root project must NOT leak ses_project into General Chat.
    let res = send(
        &router,
        request(Method::DELETE, &format!("/api/projects/{proj_id}"), None),
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
    let body = read_json(res).await;
    let gen_ids_after: Vec<_> = body["general_sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(gen_ids_after, vec!["ses_general"]);

    let res = send(
        &router,
        request(Method::GET, "/api/sessions?archived=false", None),
    )
    .await;
    let body = read_json(res).await;
    let listed_after: Vec<_> = body["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(listed_after, vec!["ses_general"]);

    // Re-adding app_root restores ses_project under the project while keeping General Chat isolated.
    let res = send(
        &router,
        request(
            Method::POST,
            "/api/projects",
            Some(json!({ "path": app_root.to_string_lossy() })),
        ),
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
    let body = read_json(res).await;
    let gen_ids_readded: Vec<_> = body["general_sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(gen_ids_readded, vec!["ses_general"]);
    let readded_proj_ids: Vec<_> = body["projects"][0]["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|s| s["session_id"].as_str().unwrap())
        .collect();
    assert_eq!(readded_proj_ids, vec!["ses_project"]);
    assert_eq!(body["projects"][0]["total_sessions"].as_u64(), Some(1));
}

#[tokio::test]
async fn direct_session_ids_and_live_controls_respect_shared_store_scope() {
    let temp = TestWorkspace::new();
    let app_root = temp.0.join("app_root");
    let store = EventStore::default_in_workspace(&app_root).unwrap();
    let state = AppState::from_workspace(&app_root, store.clone(), "shared-scope".into());
    let router = build_router(state.clone());
    let added = send(
        &router,
        request(
            Method::POST,
            "/api/projects",
            Some(json!({"path":app_root,"name":"Root"})),
        ),
    )
    .await;
    assert_eq!(added.status(), StatusCode::OK);
    let project_id = read_json(added).await["active_project_id"]
        .as_str()
        .unwrap()
        .to_owned();
    let select = |project_id| {
        request(
            Method::POST,
            "/api/projects/select",
            Some(json!({"project_id":project_id})),
        )
    };
    assert_eq!(
        send(&router, select(None::<&str>)).await.status(),
        StatusCode::OK
    );

    // Both actual paths use a different spelling from the canonical workspace.
    // No metadata file is required for scope or kind to be derived from a trace.
    for (id, workspace) in [
        (
            "general",
            state.general_workspace.join("..").join("scratch"),
        ),
        ("project", app_root.join("..").join("app_root")),
    ] {
        store
            .append(&TraceEvent::new(
                id,
                None,
                EventKind::SessionStarted {
                    provider: "mock".into(),
                    model: "demo".into(),
                    workspace: workspace.to_string_lossy().into_owned(),
                    forked_from: None,
                },
            ))
            .unwrap();
        fs::remove_file(store.meta_path(id)).unwrap();
    }
    // A duplicate SessionStarted must never transfer a chat between scopes.
    let first = store.load_events("project").unwrap()[0].event_id.clone();
    store
        .append(&TraceEvent::new(
            "project",
            Some(first),
            EventKind::SessionStarted {
                provider: "mock".into(),
                model: "demo".into(),
                workspace: state.general_workspace.to_string_lossy().into_owned(),
                forked_from: None,
            },
        ))
        .unwrap();
    let old_scratch = temp.0.join("old-portable").join(".lizi").join("scratch");
    store
        .append(&TraceEvent::new(
            "migrated-general",
            None,
            EventKind::SessionStarted {
                provider: "mock".into(),
                model: "demo".into(),
                workspace: old_scratch.to_string_lossy().into_owned(),
                forked_from: None,
            },
        ))
        .unwrap();
    assert_eq!(
        send(
            &router,
            request(Method::GET, "/api/sessions/migrated-general/events", None)
        )
        .await
        .status(),
        StatusCode::OK
    );
    let general_ctrl = RunControl::new();
    let project_ctrl = RunControl::new();
    let general_approval = general_ctrl.register_approval("general-request");
    let mut project_approval = project_ctrl.register_approval("project-request");
    state.active_runs.lock().unwrap().extend([
        ("general".to_owned(), general_ctrl),
        ("project".to_owned(), project_ctrl),
    ]);

    let list = send(
        &router,
        request(Method::GET, "/api/sessions?project_id=", None),
    )
    .await;
    let data = read_json(list).await;
    assert_eq!(data["running_session_ids"], json!(["general"]));
    let history = send(
        &router,
        request(
            Method::GET,
            "/api/sessions/general/events?project_id=",
            None,
        ),
    )
    .await;
    assert_eq!(history.status(), StatusCode::OK);
    let history = read_json(history).await;
    assert_eq!(history["pending_approval_ids"], json!(["general-request"]));
    assert_eq!(history["running"], true);

    for (method, suffix, body) in [
        (Method::GET, "/events", None),
        (Method::PATCH, "", Some(json!({"title":"wrong"}))),
        (Method::DELETE, "", None),
        (Method::POST, "/fork", Some(json!({}))),
        (Method::GET, "/recovery", None),
        (Method::POST, "/recovery/preview", Some(json!({}))),
        (
            Method::POST,
            "/recovery",
            Some(json!({"mode":"conversation","head_event_id":"stale"})),
        ),
        (
            Method::POST,
            "/rewind",
            Some(json!({"checkpoint_id":"unused"})),
        ),
        (Method::POST, "/abort", None),
        (Method::POST, "/steer", Some(json!({"prompt":"wrong"}))),
        (
            Method::POST,
            "/approve",
            Some(json!({"request_id":"project-request","decision":"allow_once"})),
        ),
    ] {
        let path = format!("/api/sessions/project{suffix}");
        assert_eq!(
            send(&router, request(method, &path, body)).await.status(),
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    assert!(matches!(
        project_approval.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
    assert_eq!(store.load_events("project").unwrap().len(), 2);
    assert_ne!(store.load_meta("project").unwrap().title, "wrong");
    assert_eq!(
        send(
            &router,
            request(
                Method::GET,
                &format!("/api/sessions?project_id={project_id}"),
                None
            )
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(
        send(
            &router,
            request(
                Method::GET,
                &format!("/api/sessions/general/events?project_id={project_id}"),
                None
            )
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(send(&router, request(Method::POST, "/api/sessions/general/approve", Some(json!({"request_id":"general-request","decision":"allow_once","project_id":project_id})))).await.status(), StatusCode::CONFLICT);
    drop(general_approval);
    state.active_runs.lock().unwrap().remove("general");
    assert_eq!(
        send(&router, select(Some(project_id.as_str())))
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        send(
            &router,
            request(Method::GET, "/api/sessions/general/events", None)
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(
            &router,
            request(Method::GET, "/api/sessions/migrated-general/events", None)
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
    let history = send(
        &router,
        request(Method::GET, "/api/sessions/project/events", None),
    )
    .await;
    assert_eq!(
        read_json(history).await["pending_approval_ids"],
        json!(["project-request"])
    );
    assert_eq!(
        send(
            &router,
            request(
                Method::POST,
                "/api/sessions/project/abort?project_id=",
                None
            )
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    state.active_runs.lock().unwrap().remove("project");
    let foreign_turn = store.try_turn_writer("project").unwrap();
    assert_eq!(
        send(
            &router,
            request(Method::DELETE, "/api/sessions/project", None)
        )
        .await
        .status(),
        StatusCode::CONFLICT
    );
    assert_eq!(store.load_events("project").unwrap().len(), 2);
    drop(foreign_turn);
    let history = send(
        &router,
        request(Method::GET, "/api/sessions/project/events", None),
    )
    .await;
    assert_eq!(read_json(history).await["pending_approval_ids"], json!([]));
    let fork = send(
        &router,
        request(Method::POST, "/api/sessions/project/fork", Some(json!({}))),
    )
    .await;
    assert_eq!(fork.status(), StatusCode::OK);
    let fork_id = read_json(fork).await["session_id"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(
        send(
            &router,
            request(
                Method::GET,
                &format!("/api/sessions/{fork_id}/events"),
                None
            )
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert_eq!(send(&router, select(None)).await.status(), StatusCode::OK);
    assert_eq!(
        send(
            &router,
            request(
                Method::GET,
                &format!("/api/sessions/{fork_id}/events"),
                None
            )
        )
        .await
        .status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        send(&router, select(Some(project_id.as_str())))
            .await
            .status(),
        StatusCode::OK
    );
    assert_eq!(
        send(
            &router,
            request(Method::DELETE, &format!("/api/sessions/{fork_id}"), None)
        )
        .await
        .status(),
        StatusCode::OK
    );
    assert!(store.load_events(&fork_id).is_err());
}

#[tokio::test]
async fn project_registration_uses_directory_identity_and_preserves_legacy_traces() {
    let temp = TestWorkspace::new();
    let app_root = temp.0.join("app_root");
    let project_a = temp.0.join("a");
    let project_b = temp.0.join("b");
    fs::create_dir_all(&project_a).unwrap();
    fs::create_dir_all(&project_b).unwrap();
    let store = EventStore::default_in_workspace(&app_root).unwrap();
    let state = AppState::from_workspace(&app_root, store, "legacy-scope".into());
    let router = build_router(state);
    let add = |path: &std::path::Path| {
        request(
            Method::POST,
            "/api/projects",
            Some(json!({"path":path,"name":"Same name"})),
        )
    };
    let first = read_json(send(&router, add(&project_a)).await).await;
    let alias = read_json(send(&router, add(&project_a.join("..").join("a"))).await).await;
    assert_eq!(first["active_project_id"], alias["active_project_id"]);
    let second = read_json(send(&router, add(&project_b)).await).await;
    assert_ne!(first["active_project_id"], second["active_project_id"]);
    assert_eq!(second["projects"].as_array().unwrap().len(), 2);

    // Dedicated project stores can contain old traces lacking a workspace or
    // traces whose old workspace has since been moved. No migration deletes them.
    let project_store = EventStore::default_in_workspace(project_b).unwrap();
    let old = temp.0.join("no-longer-there");
    for (id, workspace) in [
        ("relative-legacy", ".".to_owned()),
        ("moved-legacy", old.to_string_lossy().into_owned()),
    ] {
        project_store
            .append(&TraceEvent::new(
                id,
                None,
                EventKind::SessionStarted {
                    provider: "mock".into(),
                    model: "demo".into(),
                    workspace,
                    forked_from: None,
                },
            ))
            .unwrap();
        fs::remove_file(project_store.meta_path(id)).unwrap();
        assert_eq!(
            send(
                &router,
                request(Method::GET, &format!("/api/sessions/{id}/events"), None)
            )
            .await
            .status(),
            StatusCode::OK
        );
    }
    let listed = read_json(send(&router, request(Method::GET, "/api/sessions", None)).await).await;
    assert_eq!(listed["sessions"].as_array().unwrap().len(), 2);
}

#[tokio::test]
async fn legacy_internal_trace_without_metadata_cannot_be_opened_as_chat() {
    let temp = TestWorkspace::new();
    let app_root = temp.0.join("lizi_eval_legacy");
    let store = EventStore::default_in_workspace(&app_root).unwrap();
    let state = AppState::from_workspace(&app_root, store.clone(), "legacy-internal".into());
    store
        .append(&TraceEvent::new(
            "legacy-internal",
            None,
            EventKind::SessionStarted {
                provider: "mock".into(),
                model: "demo".into(),
                workspace: state.general_workspace.to_string_lossy().into_owned(),
                forked_from: None,
            },
        ))
        .unwrap();
    fs::remove_file(store.meta_path("legacy-internal")).unwrap();
    let router = build_router(state);
    let denied = send(
        &router,
        request(Method::GET, "/api/sessions/legacy-internal/events", None),
    )
    .await;
    assert_eq!(denied.status(), StatusCode::FORBIDDEN);
    assert_eq!(store.load_events("legacy-internal").unwrap().len(), 1);
}

#[tokio::test]
async fn trusted_local_mode_persists_globally_across_saves_switches_and_restart() {
    let temp = TestWorkspace::new();
    let app_root = temp.0.join("app_root");
    let proj_a = temp.0.join("proj_a");
    let proj_b = temp.0.join("proj_b");
    fs::create_dir_all(&proj_a).unwrap();
    fs::create_dir_all(&proj_b).unwrap();
    let root_store = EventStore::default_in_workspace(&app_root).unwrap();
    let state = AppState::from_workspace(&app_root, root_store.clone(), "persist-test".into());
    let router = build_router(state.clone());

    // Register two projects and select proj_a.
    let res = send(
        &router,
        request(
            Method::POST,
            "/api/projects",
            Some(json!({ "path": proj_a.to_string_lossy() })),
        ),
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
    let proj_a_id = read_json(res).await["active_project_id"]
        .as_str()
        .unwrap()
        .to_string();

    let res = send(
        &router,
        request(
            Method::POST,
            "/api/projects",
            Some(json!({ "path": proj_b.to_string_lossy() })),
        ),
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
    let proj_b_id = read_json(res).await["active_project_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Unconfirmed trusted_local must be rejected.
    let res = send(
        &router,
        request(
            Method::POST,
            "/api/execution",
            Some(json!({ "mode": "trusted_local", "project_id": proj_b_id })),
        ),
    )
    .await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    // Enable trusted_local with explicit confirmation.
    let res = send(
        &router,
        request(
            Method::POST,
            "/api/execution",
            Some(json!({ "mode": "trusted_local", "project_id": proj_b_id, "confirm": true })),
        ),
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(read_json(res).await["mode"], "trusted_local");

    // Survives saving unrelated config fields via POST /api/config.
    let mut cfg = root_store.load_config();
    cfg.theme = "dark".into();
    let res = send(
        &router,
        request(
            Method::POST,
            "/api/config",
            Some(serde_json::to_value(&cfg).unwrap()),
        ),
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        read_json(res).await["config"]["sandbox_mode"],
        "trusted_local"
    );

    // Survives switching to proj_a.
    let res = send(
        &router,
        request(
            Method::POST,
            "/api/projects/select",
            Some(json!({ "project_id": proj_a_id })),
        ),
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
    let res = send(&router, request(Method::GET, "/api/execution", None)).await;
    assert_eq!(read_json(res).await["mode"], "trusted_local");

    // Survives simulated app restart (brand new AppState from disk).
    let restarted = AppState::from_workspace(
        &app_root,
        EventStore::default_in_workspace(&app_root).unwrap(),
        "restart".into(),
    );
    let restarted_router = build_router(restarted);
    let res = send(
        &restarted_router,
        request(Method::GET, "/api/execution", None),
    )
    .await;
    assert_eq!(read_json(res).await["mode"], "trusted_local");

    // Can explicitly revert back to os_native.
    let res = send(
        &restarted_router,
        request(
            Method::POST,
            "/api/execution",
            Some(json!({ "mode": "os_native", "project_id": proj_a_id })),
        ),
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(read_json(res).await["mode"], "os_native");
    assert_eq!(
        root_store.load_config().sandbox_mode,
        lizi_protocol::SandboxMode::OsNative
    );
}

#[test]
fn revision_cold_transport_keeps_model_effort_and_binding() {
    use lizi_llm::ModelApi;
    use lizi_protocol::ReasoningEffort;
    let mut cfg = HarnessConfig::default();
    let mut profile = cfg
        .profiles
        .iter()
        .find(|profile| profile.id == "openai")
        .unwrap()
        .clone();
    profile.api_key = "synthetic-secret".into();
    cfg.active_profile_id = profile.id.clone();
    for (model, effort) in [
        ("gpt-5.2", ReasoningEffort::XHigh),
        ("gpt-6", ReasoningEffort::Max),
        ("gpt-5", ReasoningEffort::Off),
        ("o3", ReasoningEffort::High),
    ] {
        profile.model = model.into();
        cfg.profiles = vec![profile.clone()];
        cfg.reasoning_effort = effort;
        cfg.model_policies
            .entry(profile.id.clone())
            .or_default()
            .chat_fallback = true;
        let saved = serde_json::to_value(&cfg).unwrap();
        let binding = policy::binding(&cfg, &profile);
        let selected = policy::doc_transport(&cfg, &profile).unwrap();
        assert_eq!(selected.api, ModelApi::Responses, "{model}");
        assert_eq!(selected.reason, "official_tool_reasoning");
        assert_eq!(selected.effort, effort, "{model}");
        assert_eq!(
            crate::document_transport(&cfg).unwrap(),
            json!({"api":"responses","reason":"official_tool_reasoning","effort":effort})
        );
        assert_eq!(serde_json::to_value(&cfg).unwrap(), saved);
        assert_eq!(policy::binding(&cfg, &profile), binding);
    }
}

#[test]
fn revision_transport_never_infers_official_address_from_compatible_endpoints() {
    use lizi_llm::ModelApi;
    let cfg = HarnessConfig::default();
    let mut profile = cfg
        .profiles
        .iter()
        .find(|profile| profile.id == "openai")
        .unwrap()
        .clone();
    profile.model = "gpt-5.2".into();
    for base in [
        "https://api.openai.com/v1",
        "https://API.OPENAI.COM:443/v1/",
        "", // configured_provider's default is exactly the official base
    ] {
        profile.api_base = base.into();
        assert_eq!(
            policy::doc_transport(&cfg, &profile).unwrap().api,
            ModelApi::Responses,
            "{base}"
        );
    }
    profile.provider = "openai_compat".into();
    for base in [
        "https://api.deepseek.com/v1",
        "http://127.0.0.1:9999/v1",
        "https://gateway.invalid/v1",
        "https://api.openai.com.evil.invalid/v1",
        "https://api.openai.com@evil.invalid/v1",
        "https://evil.invalid/api.openai.com/v1",
        "https://api.openai.com:444/v1",
        "http://api.openai.com/v1",
        "https://api.openai.com/v2",
        "https://api.openai.com/v1?other=1",
        "https://api.openai.com/v1#other",
        "https://name:pass@api.openai.com/v1",
    ] {
        profile.api_base = base.into();
        let selected = policy::doc_transport(&cfg, &profile).unwrap();
        assert_eq!(selected.api, ModelApi::ChatCompletions, "{base}");
        assert_eq!(selected.reason, "configured_api", "{base}");
    }
    profile.api_base = "https://api.openai.com/v1".into();
    assert_eq!(
        policy::doc_transport(&cfg, &profile).unwrap().api,
        ModelApi::Responses
    );
    profile.provider = "openrouter".into();
    assert_eq!(
        policy::doc_transport(&cfg, &profile).unwrap().api,
        ModelApi::ChatCompletions
    );
}

#[test]
fn revision_transport_respects_explicit_protocol_and_model_limits() {
    use lizi_llm::ModelApi;
    let mut cfg = HarnessConfig::default();
    let mut profile = cfg
        .profiles
        .iter()
        .find(|profile| profile.id == "openai")
        .unwrap()
        .clone();
    for model in [
        "gpt-4o",
        "gpt-4.5-preview",
        "gpt-50-unknown",
        "gpt-5-chat-latest",
        "gpt-5-realtime-preview",
        "gpt-5-audio-preview",
        "o1-preview",
        "o1-mini",
        "unknown-alias",
        "vendor/gpt-5.2",
        "deepseek-reasoner",
    ] {
        profile.model = model.into();
        assert_eq!(
            policy::doc_transport(&cfg, &profile).unwrap().api,
            ModelApi::ChatCompletions,
            "{model}"
        );
    }
    profile.model = "gpt-5.2".into();
    cfg.model_policies
        .entry(profile.id.clone())
        .or_default()
        .overrides
        .insert(profile.model.clone(), json!({"tools":false}));
    assert_eq!(
        policy::doc_transport(&cfg, &profile).unwrap().api,
        ModelApi::ChatCompletions
    );
    profile.provider = "openai_responses".into();
    profile.api_base = "https://gateway.invalid/v1".into();
    let selected = policy::doc_transport(&cfg, &profile).unwrap();
    assert_eq!(selected.api, ModelApi::Responses);
    assert_eq!(selected.reason, "configured_api");
    profile.provider = "anthropic".into();
    assert_eq!(
        policy::doc_transport(&cfg, &profile).unwrap().api,
        ModelApi::AnthropicMessages
    );
}

#[test]
fn revision_responses_off_requires_the_reasoning_levels_declaration() {
    use lizi_llm::CapabilitySource;
    use lizi_protocol::ReasoningEffort;
    let mut cfg = HarnessConfig::default();
    let mut profile = cfg
        .profiles
        .iter()
        .find(|profile| profile.id == "openai")
        .unwrap()
        .clone();
    profile.provider = "openai_responses".into();
    profile.model = "gpt-5".into();
    let id = profile.id.clone();
    let model = profile.model.clone();
    assert!(!policy::declared_off_support(&cfg, &profile, &model).unwrap());
    cfg.model_policies
        .entry(id.clone())
        .or_default()
        .discovered
        .insert(model.clone(), json!({"context_window":200000}));
    let caps = policy::capabilities(&cfg, &profile, &model).unwrap();
    assert_eq!(caps.provenance, CapabilitySource::ProviderMetadata);
    assert!(caps
        .reasoning_levels
        .unwrap()
        .contains(&ReasoningEffort::Off));
    assert!(!policy::declared_off_support(&cfg, &profile, &model).unwrap());

    cfg.model_policies
        .get_mut(&id)
        .unwrap()
        .discovered
        .insert(model.clone(), json!({"reasoning_levels":["off","high"]}));
    assert!(policy::declared_off_support(&cfg, &profile, &model).unwrap());
    cfg.model_policies
        .get_mut(&id)
        .unwrap()
        .overrides
        .insert(model.clone(), json!({"context_window":160000}));
    assert!(policy::declared_off_support(&cfg, &profile, &model).unwrap());
    for levels in [json!(["high"]), json!([])] {
        cfg.model_policies
            .get_mut(&id)
            .unwrap()
            .overrides
            .insert(model.clone(), json!({"reasoning_levels":levels}));
        assert!(!policy::declared_off_support(&cfg, &profile, &model).unwrap());
    }
    cfg.model_policies.get_mut(&id).unwrap().discovered.clear();
    cfg.model_policies
        .get_mut(&id)
        .unwrap()
        .overrides
        .insert(model.clone(), json!({"reasoning_levels":["off","high"]}));
    assert!(policy::declared_off_support(&cfg, &profile, &model).unwrap());
    assert_eq!(
        policy::capabilities(&cfg, &profile, &model)
            .unwrap()
            .provenance,
        CapabilitySource::LegacyCompatibility
    );
}

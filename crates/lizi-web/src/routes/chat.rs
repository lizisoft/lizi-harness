use super::config::provider_from_profile;
use crate::{api_error, state::AppState};
use anyhow::{anyhow, Result};
use axum::{
    extract::State,
    http::StatusCode,
    response::{
        sse::{Event as SseEvent, KeepAlive, Sse},
        IntoResponse, Response,
    },
    Json,
};
use lizi_protocol::{
    new_id, ExecutionMode, ImageAttachment, OutputDetail, ReasoningEffort, TraceEvent, TurnStatus,
};
use lizi_runtime::{
    BudgetConfig, LiziRuntime, RunControl, TurnOptions, TurnOutcome, DEFAULT_SYSTEM_PROMPT,
};
use lizi_sandbox::{build_sandbox, SandboxBackend, SandboxPolicy};
use lizi_store::EventStore;
use lizi_tools::ToolRegistry;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{convert::Infallible, fs, sync::Arc};
use tokio::sync::{broadcast, mpsc};
use tokio_stream::wrappers::ReceiverStream;

#[derive(Deserialize)]
struct AttachmentInput {
    name: String,
    content: Option<String>,
    saved_path: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct UploadReq {
    name: String,
    content_base64: String,
}

#[derive(Deserialize)]
pub(super) struct ChatStreamReq {
    session_id: Option<String>,
    prompt: String,
    profile_id: Option<String>,
    model_override: Option<String>,
    reasoning_effort: Option<ReasoningEffort>,
    execution_mode: Option<ExecutionMode>,
    output_detail: Option<OutputDetail>,
    #[serde(default)]
    pinned_constraints: Vec<String>,
    #[serde(default)]
    attachments: Vec<AttachmentInput>,
    #[serde(default)]
    images: Vec<ImageAttachment>,
}

const GENERAL_CHAT_SYSTEM_PROMPT: &str = "\
You are Lizi, a clear, capable, and helpful AI assistant running in General Chat mode (no local project folder is currently open).
Principles:
1. Answer the user's questions directly, clearly, and thoroughly in structured Markdown.
2. Use `web_search` and `web_fetch` whenever up-to-date online information is helpful, and `save_memory` / `recall_memory` for cross-session preferences or facts.
3. If the user asks to inspect, edit, or run commands on a local codebase, politely tell them to click `+` next to「项目」in the left sidebar to choose a local project folder first.";

fn output_detail_instruction(detail: OutputDetail) -> &'static str {
    match detail {
        OutputDetail::Concise => "\nOutput detail preference (Concise): Keep BOTH your tool usage and final reply brief and proportionate to the user's question. For simple or confirmatory questions (e.g. checking whether you can read the repo or checking a quick fact), do at most 1-2 lightweight checks—do NOT exhaustively scan the entire codebase or run long multi-step audits unless explicitly requested. Lead with the direct answer in a few crisp sentences or bullets; skip preambles, filler, and unsolicited deep-dives.",
        OutputDetail::Balanced => "\nOutput detail preference (Balanced): Keep responses clear, well-structured, and moderately concise. Match tool usage to task complexity, and include key takeaways and necessary reasoning without unnecessary verbosity.",
        OutputDetail::Detailed => "\nOutput detail preference (Detailed): Provide thorough explanations, full context, trade-offs, and step-by-step details when answering.",
    }
}

pub(super) async fn upload_file(
    State(state): State<AppState>,
    Json(req): Json<UploadReq>,
) -> Response {
    let sanitized: String = req
        .name
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    let trimmed = sanitized.trim_start_matches('.').replace("..", "_");
    let safe_name = if trimmed.is_empty() {
        format!("{}_upload.bin", new_id("up"))
    } else {
        format!("{}_{}", new_id("up"), trimmed)
    };
    let uploads_dir = state.effective_workspace().join(".lizi").join("uploads");
    if let Err(e) = fs::create_dir_all(&uploads_dir) {
        return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    let out_path = uploads_dir.join(&safe_name);

    match decode_base64(&req.content_base64) {
        Ok(bytes) => {
            if let Err(e) = fs::write(&out_path, &bytes) {
                return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
            }
            let rel = format!(".lizi/uploads/{}", safe_name);
            Json(json!({ "ok": true, "path": rel, "bytes": bytes.len() })).into_response()
        }
        Err(e) => api_error(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

fn decode_base64(input: &str) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    let mut buf = 0u32;
    let mut bits = 0u8;
    for b in input.bytes() {
        let val = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            b'=' | b'\n' | b'\r' | b' ' | b'\t' => continue,
            _ => return Err(anyhow!("invalid base64 character")),
        };
        buf = (buf << 6) | (val as u32);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(((buf >> bits) & 0xff) as u8);
        }
    }
    Ok(out)
}

pub(super) fn chat_done_payload(result: Result<TurnOutcome>, session_id: &str) -> Value {
    match result {
        Ok(outcome) => {
            let ok = matches!(
                outcome.status,
                TurnStatus::Verified | TurnStatus::Unverified
            );
            let aborted = matches!(outcome.status, TurnStatus::Aborted);
            let error = matches!(outcome.status, TurnStatus::Error).then_some(outcome.final_answer);
            json!({
                "ok": ok,
                "session_id": outcome.session_id,
                "steps": outcome.steps,
                "aborted": aborted,
                "status": outcome.status,
                "verification_failure": outcome.verification_failure,
                "usage": outcome.total_usage,
                "error": error,
            })
        }
        Err(e) => json!({
            "ok": false,
            "session_id": session_id,
            "aborted": false,
            "status": TurnStatus::Error,
            "error": e.to_string(),
        }),
    }
}

pub(super) async fn forward_chat_trace(
    mut source: broadcast::Receiver<TraceEvent>,
    client: mpsc::Sender<Result<SseEvent, Infallible>>,
    control: RunControl,
) {
    loop {
        let event = tokio::select! {
            biased;
            _ = client.closed() => break,
            event = source.recv() => event,
        };
        let event = match event {
            Ok(event) => event,
            Err(broadcast::error::RecvError::Lagged(_)) => {
                // A lost event may be the only notification for a pending approval.
                control.deny_pending_approvals();
                continue;
            }
            Err(broadcast::error::RecvError::Closed) => break,
        };
        if let Ok(payload) = serde_json::to_string(&event) {
            if client
                .send(Ok(SseEvent::default().event("trace").data(payload)))
                .await
                .is_err()
            {
                break;
            }
        }
    }
    // Later approval requests observe no receiver; resolve requests already pending now.
    drop(source);
    control.deny_pending_approvals();
}

pub(super) async fn chat_stream(
    State(state): State<AppState>,
    Json(req): Json<ChatStreamReq>,
) -> Response {
    let cfg = state.root_store.load_config();
    let profile = match &req.profile_id {
        Some(pid) => cfg
            .profiles
            .iter()
            .find(|p| &p.id == pid)
            .cloned()
            .unwrap_or_else(|| cfg.active_profile()),
        None => cfg.active_profile(),
    };

    let provider = match provider_from_profile(&profile, req.model_override.as_deref()) {
        Ok(p) => p,
        Err(e) => return api_error(StatusCode::BAD_REQUEST, e.to_string()),
    };

    let project_workspace = state.current_project_workspace();
    let has_project = project_workspace.is_some();
    let (workspace, store) = match project_workspace {
        Some(workspace) => match EventStore::default_in_workspace(&workspace) {
            Ok(store) => (workspace, store),
            Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        },
        None => (state.general_workspace.clone(), state.root_store.clone()),
    };

    let policy = match SandboxPolicy::default_for_workspace(&workspace) {
        Ok(p) => p,
        Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let sandbox: Arc<dyn SandboxBackend> = build_sandbox(cfg.sandbox_mode, policy);

    let tools = if has_project {
        let mut tools = ToolRegistry::with_core_tools_and_processes(state.processes.clone());
        let mut pool = state.mcp_pool.lock().await;
        for remote in pool.resolve_tools(&cfg.mcp_servers).await {
            tools.register(remote);
        }
        tools
    } else {
        ToolRegistry::with_general_tools()
    };
    let tools = Arc::new(tools);

    let budget = BudgetConfig {
        max_steps: cfg.max_steps.max(1),
        ..BudgetConfig::default()
    };
    let detail = req.output_detail.unwrap_or(cfg.output_detail);
    let base_prompt = if has_project {
        DEFAULT_SYSTEM_PROMPT
    } else {
        GENERAL_CHAT_SYSTEM_PROMPT
    };
    let system_prompt = Some(format!(
        "{}{}",
        base_prompt,
        output_detail_instruction(detail)
    ));

    let (mut runtime, control) = {
        let mut active_runs = match state.active_runs.lock() {
            Ok(runs) => runs,
            Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        };
        let runtime = match req.session_id {
            Some(sid) if !sid.trim().is_empty() => {
                if active_runs.contains_key(&sid) {
                    return api_error(StatusCode::CONFLICT, "当前会话已有任务正在运行。");
                }
                match LiziRuntime::resume(
                    sid,
                    store,
                    provider.clone(),
                    tools,
                    sandbox,
                    budget,
                    system_prompt,
                ) {
                    Ok(rt) => rt,
                    Err(e) => return api_error(StatusCode::BAD_REQUEST, e.to_string()),
                }
            }
            _ => match LiziRuntime::start_new(
                workspace,
                store,
                provider.clone(),
                tools,
                sandbox,
                budget,
                system_prompt,
            ) {
                Ok(rt) => rt,
                Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
            },
        }
        .with_repo_map(has_project && cfg.repo_map_enabled);
        let control = RunControl::new();
        active_runs.insert(runtime.session_id.clone(), control.clone());
        (runtime, control)
    };

    for c in req.pinned_constraints {
        let trimmed = c.trim();
        if !trimmed.is_empty() {
            let _ = runtime.pin_constraint(trimmed);
        }
    }

    let session_id = runtime.session_id.clone();
    let rx_broadcast = runtime.subscribe();
    let (tx, rx) = mpsc::channel::<Result<SseEvent, Infallible>>(512);

    let _ = tx.try_send(Ok(SseEvent::default().event("meta").data(
        json!({
            "session_id": session_id,
            "profile": profile.label,
            "model": provider.model_name(),
        })
        .to_string(),
    )));

    let forwarder = tokio::spawn(forward_chat_trace(
        rx_broadcast,
        tx.clone(),
        control.clone(),
    ));

    let active_runs = state.active_runs.clone();
    let sid_cleanup = session_id.clone();
    let verify_command = (has_project && !cfg.auto_verify_command.trim().is_empty())
        .then(|| cfg.auto_verify_command.trim().to_string());
    let turn_opts = TurnOptions {
        reasoning_effort: req.reasoning_effort.unwrap_or(cfg.reasoning_effort),
        execution_mode: req.execution_mode.unwrap_or(cfg.execution_mode),
        images: req.images,
        verify_command,
    };

    let mut full_prompt = req.prompt;
    if !req.attachments.is_empty() {
        let mut att_section = String::from("\n\n[用户上传的附件]\n");
        for att in &req.attachments {
            if let Some(ref content) = att.content {
                att_section.push_str(&format!(
                    "\n--- 附件: {} ---\n{}\n--- 结束 ---\n",
                    att.name, content
                ));
            } else if let Some(ref path) = att.saved_path {
                att_section.push_str(&format!(
                    "- 附件 `{}` 已保存至工作区路径 `{}`\n",
                    att.name, path
                ));
            }
        }
        full_prompt.push_str(&att_section);
    }

    tokio::spawn(async move {
        let run_res = runtime
            .run_turn_with_control(full_prompt, turn_opts, control)
            .await;
        if let Ok(mut guard) = active_runs.lock() {
            guard.remove(&sid_cleanup);
        }
        drop(runtime);
        let _ = forwarder.await;

        let done_payload = chat_done_payload(run_res, &sid_cleanup);
        let _ = tx
            .send(Ok(SseEvent::default()
                .event("done")
                .data(done_payload.to_string())))
            .await;
    });

    Sse::new(ReceiverStream::new(rx))
        .keep_alive(KeepAlive::default())
        .into_response()
}

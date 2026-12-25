use super::config::{autonomy, configured_provider};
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
pub(super) struct AttachmentInput {
    name: String,
    pub(super) content: Option<String>,
    saved_path: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct UploadReq {
    name: String,
    content_base64: String,
}

#[derive(Deserialize)]
pub(super) struct ChatStreamReq {
    pub(super) session_id: Option<String>,
    #[serde(default)]
    pub(super) continue_from: Option<String>,
    #[serde(default)]
    pub(super) parallel_tasks: Vec<WorkerInput>,
    #[serde(default)]
    project_id: Option<String>,
    #[serde(default)]
    pub(super) prompt: String,
    profile_id: Option<String>,
    pub(super) model_override: Option<String>,
    reasoning_effort: Option<ReasoningEffort>,
    execution_mode: Option<ExecutionMode>,
    output_detail: Option<OutputDetail>,
    #[serde(default)]
    pinned_constraints: Vec<String>,
    #[serde(default)]
    pub(super) attachments: Vec<AttachmentInput>,
    #[serde(default)]
    pub(super) images: Vec<ImageAttachment>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct WorkerInput {
    task: String,
    #[serde(default)]
    role: String,
    #[serde(default)]
    writable_paths: Vec<String>,
    #[serde(default)]
    reasoning_effort: ReasoningEffort,
    #[serde(default)]
    max_steps: Option<usize>,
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
    let scope = state.project_lease.clone().read_owned().await;
    let cfg = state.root_store.load_config();
    let profile = match &req.profile_id {
        Some(pid) => match cfg.profiles.iter().find(|p| &p.id == pid) {
            Some(p) => p.clone(),
            None => return api_error(StatusCode::CONFLICT, "模型配置已移除，请重新选择。"),
        },
        None => cfg.active_profile(),
    };

    let project_workspace = state.current_project_workspace();
    let bound = match (cfg.active_project_id.as_ref(), project_workspace.as_ref()) {
        (Some(id), Some(root)) => cfg.projects.iter().any(|p| {
            &p.id == id && std::path::Path::new(&p.path).canonicalize().ok().as_ref() == Some(root)
        }),
        (None, None) => true,
        _ => false,
    };
    if !bound
        || req
            .project_id
            .as_deref()
            .is_some_and(|id| cfg.active_project_id.as_deref().unwrap_or("") != id)
    {
        return api_error(
            StatusCode::CONFLICT,
            "项目已切换或路径已变化，请刷新工作台。",
        );
    }
    let has_project = project_workspace.is_some();
    let (workspace, store) = match project_workspace {
        Some(workspace) => match EventStore::default_in_workspace(&workspace) {
            Ok(store) => (workspace, store),
            Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        },
        None => (state.general_workspace.clone(), state.root_store.clone()),
    };

    let continuing = req.continue_from.is_some();
    let mut mode = req.execution_mode.unwrap_or(cfg.execution_mode);
    let preset = if has_project {
        match lizi_tools::extensions::selected_preset(&workspace) {
            Ok(preset) => preset,
            Err(e) => {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    format!("无法确认当前项目的角色限制。{e}"),
                )
            }
        }
    } else {
        None
    };
    if preset.as_ref().is_some_and(|p| p.read_only) {
        mode = ExecutionMode::Plan;
    }
    let mut history_has_images = false;
    let mut previous_model = None;
    if let Some(sid) = req.session_id.as_deref().filter(|s| !s.is_empty()) {
        let Ok(history) = store.load_events(sid) else {
            return api_error(StatusCode::NOT_FOUND, "找不到当前项目中的会话。");
        };
        if store
            .load_meta(sid)
            .is_some_and(|m| m.kind != lizi_protocol::SessionKind::Chat)
        {
            return api_error(StatusCode::FORBIDDEN, "内部运行记录请从任务面板查看。");
        }
        history_has_images=history.iter().any(|event|matches!(&event.kind, lizi_protocol::EventKind::UserMessage{attachments,..} if !attachments.is_empty()));
        previous_model = history.iter().rev().find_map(|e| match &e.kind {
            lizi_protocol::EventKind::InferenceConfigured { model, .. }
            | lizi_protocol::EventKind::SessionStarted { model, .. } => Some(model.clone()),
            _ => None,
        });
        if let Some(token) = req.continue_from.as_ref() {
            let Some(info) = lizi_runtime::inspect_interruption(&history) else {
                return api_error(StatusCode::CONFLICT, "这个任务已结束。");
            };
            if token != &info.last_event_id
                || !req.pinned_constraints.is_empty()
                || !req.prompt.is_empty()
                || !req.attachments.is_empty()
                || !req.images.is_empty()
            {
                return api_error(
                    StatusCode::CONFLICT,
                    "断点已变化或包含新消息，请重新打开会话。",
                );
            }
            mode = if info.read_only || mode == ExecutionMode::Plan {
                ExecutionMode::Plan
            } else {
                ExecutionMode::Ask
            };
        }
    } else if continuing
        || (req.prompt.trim().is_empty() && req.images.is_empty() && req.attachments.is_empty())
    {
        return api_error(StatusCode::BAD_REQUEST, "请提供会话断点或任务内容。");
    }
    let selected = match super::policy::choose(
        &cfg,
        &profile,
        &req,
        has_project,
        previous_model.as_deref(),
        history_has_images,
    ) {
        Ok(value) => value,
        Err(e) => return api_error(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let provider = match configured_provider(&cfg, &profile, Some(&selected.model)) {
        Ok(p) => p,
        Err(e) => return api_error(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let worker_provider = match selected
        .worker
        .as_deref()
        .map(|m| configured_provider(&cfg, &profile, Some(m)))
        .transpose()
    {
        Ok(p) => p,
        Err(e) => return api_error(StatusCode::BAD_REQUEST, e.to_string()),
    };
    let caps = provider.capabilities();
    let tuning = autonomy(&cfg);
    let max_parallel = if tuning.mode == lizi_runtime::AutonomyMode::Adaptive {
        tuning.max_parallel_workers.clamp(1, 8)
    } else {
        8
    };
    let mut plan = Vec::new();
    if !req.parallel_tasks.is_empty() {
        if continuing
            || !has_project
            || mode == ExecutionMode::Plan
            || !(2..=max_parallel).contains(&req.parallel_tasks.len())
        {
            return api_error(
                StatusCode::BAD_REQUEST,
                format!("请打开可写项目，检查任务数量和并行上限（当前上限 {max_parallel}）。"),
            );
        }
        for input in req.parallel_tasks {
            let steps = input.max_steps.unwrap_or(8.min(cfg.max_steps));
            if !(1..=cfg.max_steps).contains(&steps)
                || input.task.trim().is_empty()
                || input.task.len() > 24_000
                || input.role.chars().count() > 300
                || input.writable_paths.len() > 96
                || input
                    .writable_paths
                    .iter()
                    .any(|p| p.trim().is_empty() || p.len() > 1024)
            {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    "请检查每个子任务的内容、步数和可写范围。",
                );
            }
            plan.push(lizi_protocol::ToolCall{id:new_id("worker"),name:"spawn_subagent".into(),arguments:json!({
                "task":input.task.trim(), "role":input.role.trim(),"max_steps":steps,"reasoning_effort":input.reasoning_effort,
                "writable_paths":input.writable_paths,"read_only":false,"isolation":"workspace"
            })});
        }
    }
    let sandbox_mode = state.execution_mode_for(&workspace);
    let browser_check = if has_project && mode != ExecutionMode::Plan {
        let effective_id = cfg
            .projects
            .iter()
            .find(|p| {
                std::path::Path::new(&p.path).canonicalize().as_ref().ok() == Some(&workspace)
            })
            .map(|p| &p.id);
        match effective_id
            .and_then(|id| cfg.browser_checks.get(id))
            .map(super::evidence::automatic_request)
            .transpose()
        {
            Ok(value) => value,
            Err(e) => {
                return api_error(
                    StatusCode::BAD_REQUEST,
                    format!("请先修正页面验收方案。{e:#}"),
                )
            }
        }
    } else {
        None
    };
    let policy = match SandboxPolicy::default_for_workspace(&workspace) {
        Ok(p) => p,
        Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let sandbox: Arc<dyn SandboxBackend> = build_sandbox(sandbox_mode, policy);

    let tools = if has_project {
        let mut tools = ToolRegistry::with_core_tools_and_processes(state.processes.clone());
        if mode != ExecutionMode::Plan && caps.tools != Some(false) {
            let mut pool = state.mcp_pool.lock().await;
            for remote in pool
                .resolve_tools(&cfg.mcp_servers, &workspace, sandbox_mode)
                .await
            {
                tools.register(remote);
            }
        }
        tools
    } else {
        ToolRegistry::with_general_tools()
    };
    let tools = Arc::new(tools);

    let budget = BudgetConfig {
        max_steps: cfg.max_steps.max(1),
        max_cost_usd: cfg.max_cost_usd,
        max_context_tokens: caps.prompt_budget(BudgetConfig::default().max_context_tokens),
        max_inline_tool_bytes: if tuning.mode == lizi_runtime::AutonomyMode::Basic {
            4096
        } else {
            (caps.prompt_budget(64_000) / 8).clamp(4_096, 64_000)
        },
    };
    let detail = req.output_detail.unwrap_or(cfg.output_detail);
    let base_prompt = if has_project {
        DEFAULT_SYSTEM_PROMPT
    } else {
        GENERAL_CHAT_SYSTEM_PROMPT
    };
    let shell_hint = if has_project {
        format!("\nShell: {}. Use its syntax and relative paths. Mode: {sandbox_mode:?}. In isolated mode shell commands run on a filtered copy with no network. Use apply_patch for tracked edits.",lizi_sandbox::sandbox_shell_name(sandbox_mode))
    } else {
        String::new()
    };
    let preset_hint = preset.as_ref().map(|p| p.prompt()).unwrap_or_default();
    let system_prompt = Some(format!(
        "{base_prompt}{shell_hint}{preset_hint}{}",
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
        .with_autonomy(tuning)
        .with_repo_map(has_project && cfg.repo_map_enabled)
        .with_browser_check(browser_check)
        .with_worker_plan(plan);
        let runtime = if let Some(worker) = worker_provider {
            runtime.with_worker_provider(worker)
        } else {
            runtime
        };
        let control = RunControl::new();
        active_runs.insert(runtime.session_id.clone(), control.clone());
        (runtime, control)
    };

    if has_project {
        runtime.set_personal_store(state.root_store.clone());
    } else {
        runtime.set_general_memory_mode();
    }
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
            "route": selected.reason,
            "mode": mode,
            "worker_model":selected.worker,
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
        reasoning_effort: super::policy::effort(
            &caps,
            req.reasoning_effort.unwrap_or(cfg.reasoning_effort),
        ),
        execution_mode: mode,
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
        let _scope = scope;
        let run_res = if continuing {
            runtime.continue_turn_with_control(turn_opts, control).await
        } else {
            runtime
                .run_turn_with_control(full_prompt, turn_opts, control)
                .await
        };
        if let Ok(mut guard) = active_runs.lock() {
            guard.remove(&sid_cleanup);
        }
        drop(runtime);
        drop(_scope);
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

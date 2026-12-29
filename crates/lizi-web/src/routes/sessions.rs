use crate::{api_error, state::AppState};
use axum::{
    extract::{FromRequestParts, Request},
    middleware::Next,
};
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use lizi_protocol::{ApprovalDecision, EventKind, TraceEvent};
use lizi_runtime::{recovery_actions, rewind_session};
use lizi_sandbox::{CheckpointManager, RecoveryAction, RecoverySelection, SandboxPolicy};
use lizi_store::EventStore;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::HashSet;
use std::path::{Path as FsPath, PathBuf};

#[derive(Deserialize)]
pub(super) struct ProjectBinding {
    #[serde(default)]
    project_id: Option<String>,
}

/// Keep every direct session route in the same scope as the session lists.
pub(super) async fn public_session_only(
    State(state): State<AppState>,
    request: Request,
    next: Next,
) -> Response {
    if !request.uri().path().starts_with("/api/sessions/") {
        return next.run(request).await;
    }
    let _lease = state.project_lease.read().await;
    let Ok(Query(binding)) = Query::<ProjectBinding>::try_from_uri(request.uri()) else {
        return api_error(StatusCode::BAD_REQUEST, "无效项目编号。");
    };
    if !state.project_id_matches(binding.project_id.as_deref()) {
        return api_error(StatusCode::CONFLICT, "项目已切换，请重新打开会话。");
    }
    let (mut parts, body) = request.into_parts();
    let Ok(Path(params)) =
        Path::<std::collections::HashMap<String, String>>::from_request_parts(&mut parts, &state)
            .await
    else {
        return api_error(StatusCode::BAD_REQUEST, "无效会话地址。");
    };
    let Some(id) = params.get("id") else {
        return api_error(StatusCode::BAD_REQUEST, "缺少会话编号。");
    };
    let Ok(store) = state.current_store() else {
        return api_error(StatusCode::NOT_FOUND, "无法定位会话。");
    };
    let workspace = state.current_project_workspace();
    let result = tokio::task::spawn_blocking({
        let state = state.clone();
        let id = id.clone();
        move || state.authorize_session(&store, workspace.as_deref(), &id)
    })
    .await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err((status, message))) => return api_error(status, message),
        Err(error) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
    next.run(Request::from_parts(parts, body)).await
}

#[derive(Deserialize)]
pub(super) struct ApproveToolReq {
    request_id: String,
    decision: ApprovalDecision,
    #[serde(default)]
    project_id: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct SessionsQuery {
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    project_id: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct UpdateSessionReq {
    title: Option<String>,
    archived: Option<bool>,
    pinned: Option<bool>,
}

#[derive(Deserialize)]
pub(super) struct SteerReq {
    prompt: String,
    #[serde(default)]
    project_id: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct ForkReq {
    from_event_id: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct RewindReq {
    pub(super) checkpoint_id: String,
}

#[derive(Deserialize)]
pub(super) struct RecoveryPreviewReq {
    turn_event_id: Option<String>,
    #[serde(default)]
    checkpoint_ids: Vec<String>,
}

#[derive(Deserialize)]
pub(super) struct RecoveryApplyReq {
    head_event_id: String,
    turn_event_id: Option<String>,
    mode: String,
    #[serde(default)]
    selections: Vec<RecoverySelection>,
}

#[derive(Serialize)]
struct RecoveryTurn {
    event_id: String,
    anchor_event_id: Option<String>,
    time: String,
    label: String,
    actions: Vec<RecoveryAction>,
    can_fork: bool,
}

fn recovery_history(events: &[TraceEvent]) -> (Vec<RecoveryTurn>, Vec<RecoveryAction>) {
    let mut turns = Vec::<RecoveryTurn>::new();
    let history = recovery_actions(events);
    let mut created = history.iter().filter(|action| !action.reverse);
    for event in events {
        let time = event.timestamp.to_rfc3339();
        match &event.kind {
            EventKind::UserMessage { content, .. } => turns.push(RecoveryTurn {
                event_id: event.event_id.clone(),
                anchor_event_id: event.parent_id.clone(),
                time: time.clone(),
                label: content.chars().take(120).collect(),
                actions: Vec::new(),
                can_fork: event.parent_id.is_some(),
            }),
            EventKind::CheckpointCreated { .. } => {
                let action = created
                    .next()
                    .expect("every created checkpoint has a recovery action");
                if turns.is_empty() {
                    turns.push(RecoveryTurn {
                        event_id: event.event_id.clone(),
                        anchor_event_id: event.parent_id.clone(),
                        time,
                        label: "历史文件操作".into(),
                        actions: Vec::new(),
                        can_fork: false,
                    });
                }
                turns
                    .last_mut()
                    .expect("turn exists")
                    .actions
                    .push(action.clone());
            }
            _ => {}
        }
    }
    (turns, history)
}

fn recovery_store(state: &AppState, workspace: Option<&PathBuf>) -> anyhow::Result<EventStore> {
    match workspace {
        Some(workspace) => EventStore::default_in_workspace(workspace),
        None => Ok(state.root_store.clone()),
    }
}

pub(super) async fn recovery_catalog(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let workspace = match state.active_workspace.read() {
        Ok(workspace) => workspace,
        Err(error) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    };
    let store = match recovery_store(&state, workspace.as_ref()) {
        Ok(store) => store,
        Err(error) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    };
    let events = match store.load_events(&id) {
        Ok(events) => events,
        Err(error) => return api_error(StatusCode::NOT_FOUND, error.to_string()),
    };
    let (turns, _) = recovery_history(&events);
    Json(json!({
        "turns": turns,
        "head_event_id": events.last().map(|event| &event.event_id),
        "file_recovery_available": workspace.is_some(),
    }))
    .into_response()
}

fn select_turn_targets(
    workspace: &FsPath,
    turns: &[RecoveryTurn],
    turn_event_id: &str,
) -> anyhow::Result<Vec<String>> {
    let index = turns
        .iter()
        .position(|turn| turn.event_id == turn_event_id)
        .ok_or_else(|| anyhow::anyhow!("找不到所选历史回合"))?;
    let policy = SandboxPolicy::default_for_workspace(workspace)?.workspace_search_policy()?;
    let mut seen = HashSet::new();
    let mut targets = Vec::new();
    for action in turns[index..].iter().flat_map(|turn| &turn.actions) {
        let path = policy
            .resolve_path(FsPath::new(&action.path))
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|_| action.path.clone());
        #[cfg(windows)]
        let path = path.replace('/', "\\").to_lowercase();
        if seen.insert(path) {
            targets.push(action.checkpoint_id.clone());
        }
    }
    Ok(targets)
}

pub(super) async fn preview_recovery(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<RecoveryPreviewReq>,
) -> Response {
    let workspace = match state.active_workspace.read() {
        Ok(workspace) => workspace,
        Err(error) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    };
    let Some(workspace) = workspace.as_ref() else {
        return api_error(StatusCode::BAD_REQUEST, "当前为通用对话，无法恢复项目文件");
    };
    let store = match recovery_store(&state, Some(workspace)) {
        Ok(store) => store,
        Err(error) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    };
    let events = match store.load_events(&id) {
        Ok(events) => events,
        Err(error) => return api_error(StatusCode::NOT_FOUND, error.to_string()),
    };
    let (turns, history) = recovery_history(&events);
    let targets = if let Some(turn_id) = req.turn_event_id.as_deref() {
        match select_turn_targets(workspace, &turns, turn_id) {
            Ok(targets) => targets,
            Err(error) => return api_error(StatusCode::BAD_REQUEST, error.to_string()),
        }
    } else {
        req.checkpoint_ids
    };
    let manager = CheckpointManager::new(store.checkpoints_dir(&id));
    match manager.preview_recovery(workspace, &history, &targets) {
        Ok(files) => Json(json!({
            "files": files,
            "head_event_id": events.last().map(|event| &event.event_id),
        }))
        .into_response(),
        Err(error) => api_error(StatusCode::BAD_REQUEST, error.to_string()),
    }
}

pub(super) async fn apply_recovery(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<RecoveryApplyReq>,
) -> Response {
    let restore_files = matches!(req.mode.as_str(), "files" | "both");
    let restore_conversation = matches!(req.mode.as_str(), "conversation" | "both");
    if !restore_files && !restore_conversation {
        return api_error(StatusCode::BAD_REQUEST, "无效恢复方式");
    }
    let workspace = match state.active_workspace.read() {
        Ok(workspace) => workspace,
        Err(error) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    };
    if restore_files && workspace.is_none() {
        return api_error(StatusCode::BAD_REQUEST, "当前为通用对话，无法恢复项目文件");
    }
    let store = match recovery_store(&state, workspace.as_ref()) {
        Ok(store) => store,
        Err(error) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    };
    let active_runs = match state.active_runs.lock() {
        Ok(runs) => runs,
        Err(error) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    };
    if active_runs.contains_key(&id) {
        return api_error(StatusCode::CONFLICT, "请先停止当前任务，再恢复历史版本");
    }
    if let Err((status, message)) =
        state.authorize_session(&store, workspace.as_ref().map(PathBuf::as_path), &id)
    {
        return api_error(status, message);
    }
    let _turn = match store.try_turn_writer(&id) {
        Ok(guard) => guard,
        Err(error) => return api_error(StatusCode::CONFLICT, error.to_string()),
    };
    let _writer = match store.try_writer() {
        Ok(writer) => writer,
        Err(error) => return api_error(StatusCode::CONFLICT, error.to_string()),
    };
    let events = match store.load_events(&id) {
        Ok(events) => events,
        Err(error) => return api_error(StatusCode::NOT_FOUND, error.to_string()),
    };
    if events.last().map(|event| event.event_id.as_str()) != Some(req.head_event_id.as_str()) {
        return api_error(StatusCode::CONFLICT, "对话有新记录，请重新打开恢复预览");
    }
    let (turns, history) = recovery_history(&events);
    // Creating a branch first makes a conversation restore independent of a
    // partial filesystem failure; a branch from a failed operation is removed.
    let fork = if restore_conversation {
        let Some(turn) = turns.iter().find(|turn| {
            Some(turn.event_id.as_str()) == req.turn_event_id.as_deref() && turn.can_fork
        }) else {
            return api_error(StatusCode::BAD_REQUEST, "请选择可恢复的历史回合");
        };
        match store.fork_session(&id, turn.anchor_event_id.as_deref()) {
            Ok((sid, _)) => Some(sid),
            Err(error) => return api_error(StatusCode::BAD_REQUEST, error.to_string()),
        }
    } else {
        None
    };
    let committed = if restore_files {
        let manager = CheckpointManager::new(store.checkpoints_dir(&id));
        match manager.apply_recovery(
            workspace.as_ref().expect("workspace checked"),
            &history,
            &req.selections,
        ) {
            Ok(committed) => committed,
            Err(error) => {
                let cleanup = fork
                    .as_ref()
                    .and_then(|fork| store.delete_session(fork).err());
                let message = format!(
                    "{error:#}{}",
                    cleanup
                        .map(|e| format!("；已创建分支但清理失败：{e}"))
                        .unwrap_or_default()
                );
                return api_error(StatusCode::CONFLICT, message);
            }
        }
    } else {
        Vec::new()
    };
    let mut parent = events.last().map(|event| event.event_id.clone());
    let mut warning = None;
    for file in &committed {
        let kinds = [
            EventKind::CheckpointCreated {
                checkpoint_id: file.recovery_checkpoint_id.clone(),
                path: file.path.clone(),
                reason: format!("recovery: {}", file.checkpoint_id),
            },
            EventKind::CheckpointRewound {
                checkpoint_id: file.checkpoint_id.clone(),
                restored_files: 1,
            },
        ];
        for kind in kinds {
            let event = TraceEvent::new(&id, parent.clone(), kind);
            if let Err(error) = store.append(&event) {
                warning = Some(format!("文件已恢复，记录保存失败，请勿重复执行：{error}"));
                break;
            }
            parent = Some(event.event_id);
        }
        if warning.is_some() {
            break;
        }
    }
    Json(json!({
        "ok": true,
        "restored_files": committed.len(),
        "committed": committed,
        "session_id": fork.unwrap_or(id),
        "warning": warning,
    }))
    .into_response()
}

pub(super) async fn list_sessions(
    State(state): State<AppState>,
    Query(q): Query<SessionsQuery>,
) -> Response {
    let _scope = state.project_lease.read().await;
    if !state.project_id_matches(q.project_id.as_deref()) {
        return api_error(StatusCode::CONFLICT, "项目已切换，请刷新会话列表。");
    }
    let active_ws = state.current_project_workspace();
    let store = match state.current_store() {
        Ok(s) => s,
        Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let state_for_filter = state.clone();
    match tokio::task::spawn_blocking(move || {
        let all = store.list_sessions()?;
        Ok::<_, anyhow::Error>(
            state_for_filter.filter_sessions_for_scope(active_ws.as_deref(), all),
        )
    })
    .await
    {
        Ok(Ok(scoped)) => {
            let running_session_ids: Vec<_> = match state.active_runs.lock() {
                Ok(runs) => scoped
                    .iter()
                    .filter(|s| runs.contains_key(&s.session_id))
                    .map(|s| s.session_id.clone())
                    .collect(),
                Err(error) => {
                    return api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string())
                }
            };
            let filtered: Vec<_> = scoped
                .into_iter()
                .filter(|s| s.archived == q.archived)
                .collect();
            Json(json!({ "sessions": filtered, "running_session_ids": running_session_ids }))
                .into_response()
        }
        Ok(Err(e)) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

pub(super) async fn update_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateSessionReq>,
) -> Response {
    let _guard = match state.active_runs.lock() {
        Ok(guard) => guard,
        Err(error) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    };
    let store = match state.current_store() {
        Ok(s) => s,
        Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    if let Err((status, message)) =
        state.authorize_session(&store, state.current_project_workspace().as_deref(), &id)
    {
        return api_error(status, message);
    }
    match store.update_meta(&id, req.title, req.archived, req.pinned) {
        Ok(meta) => Json(json!({ "ok": true, "meta": meta })).into_response(),
        Err(e) => api_error(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

pub(super) async fn delete_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let Ok(guard) = state.active_runs.lock() else {
        return api_error(StatusCode::CONFLICT, "会话正在使用中。");
    };
    if guard.contains_key(&id) {
        return api_error(StatusCode::CONFLICT, "请先停止当前任务，再删除对话。");
    }
    let store = match state.current_store() {
        Ok(s) => s,
        Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    if let Err((status, message)) =
        state.authorize_session(&store, state.current_project_workspace().as_deref(), &id)
    {
        return api_error(status, message);
    }
    match store.delete_session_if_idle(&id) {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => api_error(StatusCode::CONFLICT, e.to_string()),
    }
}

pub(super) async fn abort_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    body: Option<Json<ProjectBinding>>,
) -> Response {
    if !state.project_id_matches(
        body.as_ref()
            .and_then(|Json(binding)| binding.project_id.as_deref()),
    ) {
        return api_error(StatusCode::CONFLICT, "项目已切换，请重新打开会话。");
    }
    let ctrl = state
        .active_runs
        .lock()
        .ok()
        .and_then(|g| g.get(&id).cloned());
    let aborted = ctrl.is_some_and(|c| c.try_abort());
    Json(json!({ "ok": true, "aborted": aborted })).into_response()
}

pub(super) async fn steer_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<SteerReq>,
) -> Response {
    if !state.project_id_matches(req.project_id.as_deref()) {
        return api_error(StatusCode::CONFLICT, "项目已切换，请重新打开会话。");
    }
    let ctrl = state
        .active_runs
        .lock()
        .ok()
        .and_then(|g| g.get(&id).cloned());
    if req.prompt.trim().is_empty() {
        return api_error(StatusCode::BAD_REQUEST, "插话内容不能为空。");
    }
    if ctrl.is_some_and(|c| c.try_steer(req.prompt)) {
        Json(json!({ "ok": true, "steered": true })).into_response()
    } else {
        api_error(StatusCode::CONFLICT, "任务已停止或正在交付，插话未发送。")
    }
}

pub(super) async fn approve_tool(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<ApproveToolReq>,
) -> Response {
    if !state.project_id_matches(req.project_id.as_deref()) {
        return api_error(StatusCode::CONFLICT, "项目已切换，请重新打开会话。");
    }
    let ctrl = state
        .active_runs
        .lock()
        .ok()
        .and_then(|g| g.get(&id).cloned());
    if let Some(c) = ctrl {
        if c.resolve_approval(&req.request_id, req.decision) {
            Json(json!({ "ok": true, "resolved": true })).into_response()
        } else {
            api_error(StatusCode::NOT_FOUND, "未找到对应的待审批请求或已处理")
        }
    } else {
        api_error(StatusCode::CONFLICT, "当前会话没有等待审批的运行中任务")
    }
}

pub(super) async fn get_session_events(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let store = match state.current_store() {
        Ok(s) => s,
        Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let sid = id.clone();
    match tokio::task::spawn_blocking(move || {
        let events = store.load_events(&sid)?;
        let control = state.active_runs.lock().map_err(|_| anyhow::anyhow!("会话状态暂不可用"))?.get(&sid).cloned();
        let running = control.is_some();
        let pending_approval_ids = control.as_ref().map(|control| control.pending_approval_ids()).unwrap_or_default();
        let interruption = if running {
            None
        } else {
            lizi_runtime::inspect_interruption(&events).map(|mut interruption| {
                if interruption.auto_resume.eligible {
                    match SandboxPolicy::default_for_workspace(&state.effective_workspace()) {
                        Ok(policy) => interruption.check_workspace(&events, &policy, &store.checkpoints_dir(&sid)),
                        Err(_) => interruption.mark_workspace_unverified(),
                    }
                    let cfg = state.root_store.load_config();
                    interruption.check_budget(&events, cfg.max_steps.max(1), cfg.max_cost_usd);
                }
                interruption
            })
        };
        Ok::<_, anyhow::Error>((events, running, pending_approval_ids, interruption))
    })
    .await
    {
        Ok(Ok((events, running, pending_approval_ids, interruption))) => {
            Json(json!({ "session_id": id, "events": events, "running": running, "pending_approval_ids": pending_approval_ids, "interruption": interruption })).into_response()
        }
        Ok(Err(e)) => api_error(StatusCode::NOT_FOUND, e.to_string()),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

pub(super) async fn fork_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<ForkReq>,
) -> Response {
    let _guard = match state.active_runs.lock() {
        Ok(guard) => guard,
        Err(error) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    };
    let store = match state.current_store() {
        Ok(s) => s,
        Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    if let Err((status, message)) =
        state.authorize_session(&store, state.current_project_workspace().as_deref(), &id)
    {
        return api_error(status, message);
    }
    match store.fork_session(&id, req.from_event_id.as_deref()) {
        Ok((new_sid, head)) => Json(json!({
            "ok": true,
            "session_id": new_sid,
            "head_event_id": head,
        }))
        .into_response(),
        Err(e) => api_error(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

pub(super) async fn rewind_checkpoint(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<RewindReq>,
) -> Response {
    if state.current_project_workspace().is_none() {
        return api_error(StatusCode::BAD_REQUEST, "当前为通用对话，无法恢复项目文件");
    }
    let store = match state.current_store() {
        Ok(s) => s,
        Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let active_runs = match state.active_runs.lock() {
        Ok(runs) => runs,
        Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    if active_runs.contains_key(&id) {
        return api_error(StatusCode::CONFLICT, "请先停止当前任务，再回滚文件。");
    }
    if let Err((status, message)) =
        state.authorize_session(&store, state.current_project_workspace().as_deref(), &id)
    {
        return api_error(status, message);
    }
    match rewind_session(&store, &id, &req.checkpoint_id) {
        Ok(restored) => Json(json!({
            "ok": true,
            "checkpoint_id": req.checkpoint_id,
            "restored_files": restored,
        }))
        .into_response(),
        Err(e) => api_error(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

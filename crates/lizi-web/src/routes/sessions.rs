use crate::{api_error, state::AppState};
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use lizi_protocol::ApprovalDecision;
use lizi_runtime::rewind_session;
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize)]
pub(super) struct ApproveToolReq {
    request_id: String,
    decision: ApprovalDecision,
}

#[derive(Deserialize)]
pub(super) struct SessionsQuery {
    #[serde(default)]
    archived: bool,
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
}

#[derive(Deserialize)]
pub(super) struct ForkReq {
    from_event_id: Option<String>,
}

#[derive(Deserialize)]
pub(super) struct RewindReq {
    pub(super) checkpoint_id: String,
}

pub(super) async fn list_sessions(
    State(state): State<AppState>,
    Query(q): Query<SessionsQuery>,
) -> Response {
    let store = match state.current_store() {
        Ok(s) => s,
        Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    match store.list_sessions() {
        Ok(all) => {
            let filtered: Vec<_> = all
                .into_iter()
                .filter(|s| s.archived == q.archived)
                .collect();
            Json(json!({ "sessions": filtered })).into_response()
        }
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

pub(super) async fn update_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<UpdateSessionReq>,
) -> Response {
    let store = match state.current_store() {
        Ok(s) => s,
        Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    match store.update_meta(&id, req.title, req.archived, req.pinned) {
        Ok(meta) => Json(json!({ "ok": true, "meta": meta })).into_response(),
        Err(e) => api_error(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

pub(super) async fn delete_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    if let Ok(mut guard) = state.active_runs.lock() {
        if let Some(ctrl) = guard.remove(&id) {
            ctrl.abort();
        }
    }
    let store = match state.current_store() {
        Ok(s) => s,
        Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    match store.delete_session(&id) {
        Ok(()) => Json(json!({ "ok": true })).into_response(),
        Err(e) => api_error(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

pub(super) async fn abort_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let ctrl = state
        .active_runs
        .lock()
        .ok()
        .and_then(|g| g.get(&id).cloned());
    if let Some(c) = ctrl {
        c.abort();
        Json(json!({ "ok": true, "aborted": true })).into_response()
    } else {
        Json(json!({ "ok": true, "aborted": false })).into_response()
    }
}

pub(super) async fn steer_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<SteerReq>,
) -> Response {
    let ctrl = state
        .active_runs
        .lock()
        .ok()
        .and_then(|g| g.get(&id).cloned());
    if let Some(c) = ctrl {
        c.steer(req.prompt);
        Json(json!({ "ok": true, "steered": true })).into_response()
    } else {
        api_error(
            StatusCode::CONFLICT,
            "当前会话没有运行中的任务，已自动转为正常发送。",
        )
    }
}

pub(super) async fn approve_tool(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<ApproveToolReq>,
) -> Response {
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
    let running = state
        .active_runs
        .lock()
        .is_ok_and(|runs| runs.contains_key(&id));
    match store.load_events(&id) {
        Ok(events) => {
            Json(json!({ "session_id": id, "events": events, "running": running })).into_response()
        }
        Err(e) => api_error(StatusCode::NOT_FOUND, e.to_string()),
    }
}

pub(super) async fn fork_session(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<ForkReq>,
) -> Response {
    let store = match state.current_store() {
        Ok(s) => s,
        Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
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

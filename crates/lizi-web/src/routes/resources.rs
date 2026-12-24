use crate::{api_error, state::AppState};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
pub(super) struct AddMemoryReq {
    #[serde(default = "default_memory_scope")]
    scope: String,
    #[serde(default = "default_memory_category")]
    category: String,
    content: String,
    #[serde(default)]
    tags: Vec<String>,
}

fn default_memory_scope() -> String {
    "project".into()
}

fn default_memory_category() -> String {
    "fact".into()
}

pub(super) async fn list_memories(State(state): State<AppState>) -> Response {
    let store = match state.current_store() {
        Ok(s) => s,
        Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let memories = store.load_memories();
    Json(json!({ "memories": memories })).into_response()
}

pub(super) async fn create_memory(
    State(state): State<AppState>,
    Json(req): Json<AddMemoryReq>,
) -> Response {
    let store = match state.current_store() {
        Ok(s) => s,
        Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    let scope = match req.scope.trim() {
        "global" => "global",
        _ => "project",
    };
    let category = if req.category.trim().is_empty() {
        "fact"
    } else {
        req.category.trim()
    };
    match store.add_memory(scope, category, req.content, req.tags) {
        Ok(entry) => Json(entry).into_response(),
        Err(e) => api_error(StatusCode::BAD_REQUEST, e.to_string()),
    }
}

pub(super) async fn remove_memory(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let store = match state.current_store() {
        Ok(s) => s,
        Err(e) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    };
    match store.delete_memory(&id) {
        Ok(true) => Json(json!({ "ok": true, "deleted": true })).into_response(),
        Ok(false) => api_error(StatusCode::NOT_FOUND, "未找到指定的长期记忆"),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

pub(super) async fn list_processes(State(state): State<AppState>) -> Json<Value> {
    let processes = state.processes.list().await;
    Json(json!({ "processes": processes }))
}

pub(super) async fn stop_process(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    match state.processes.stop(&id).await {
        Ok(stopped) => Json(json!({ "ok": true, "stopped": stopped })).into_response(),
        Err(e) => api_error(StatusCode::NOT_FOUND, e.to_string()),
    }
}

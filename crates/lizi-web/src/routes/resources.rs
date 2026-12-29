use crate::{api_error, state::AppState};
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use lizi_protocol::{EventKind, TurnStatus};
use lizi_store::{EventStore, MemoryUpdate};
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Deserialize)]
pub(super) struct AddMemoryReq {
    #[serde(default)]
    expected_project_id: Option<String>,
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
    let project = state.current_project_workspace();
    let result = (|| -> anyhow::Result<Vec<Value>> {
        let personal = state.root_store.read_memories()?;
        if let Some(project) = &project {
            let project_memories = EventStore::default_in_workspace(project)?.read_memories()?;
            let mut entries: Vec<Value> = project_memories
                .iter()
                .map(|entry| {
                    let mut value = json!(entry);
                    if entry.scope == "global" {
                        // Older versions labelled project-local records as global.
                        // Preserve them in their original store rather than silently
                        // copying project content to every workspace.
                        value["local_legacy"] = json!(true);
                    }
                    value
                })
                .collect();
            entries.extend(
                personal
                    .iter()
                    .filter(|entry| entry.scope == "global")
                    .map(|entry| json!(entry)),
            );
            Ok(entries)
        } else {
            Ok(personal.iter().map(|entry| json!(entry)).collect())
        }
    })();
    match result {
        Ok(memories) => {
            Json(json!({ "memories": memories, "project_available": project.is_some() }))
                .into_response()
        }
        Err(error) => api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

pub(super) async fn create_memory(
    State(state): State<AppState>,
    Json(req): Json<AddMemoryReq>,
) -> Response {
    let _lease = state.project_lease.read().await;
    if req.expected_project_id.as_deref().is_some_and(|expected| {
        state
            .root_store
            .load_config()
            .active_project_id
            .as_deref()
            .unwrap_or("")
            != expected
    }) {
        return api_error(StatusCode::CONFLICT, "当前项目已变化，请重新打开设置。");
    }
    let project = state.current_project_workspace();
    let scope = if req.scope.trim() == "global" || project.is_none() {
        "global"
    } else {
        "project"
    };
    let store = match (scope, project) {
        ("project", Some(path)) => match EventStore::default_in_workspace(path) {
            Ok(store) => store,
            Err(error) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
        },
        _ => state.root_store.clone(),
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

fn memory_store_for_id(state: &AppState, id: &str) -> anyhow::Result<Option<EventStore>> {
    let project = state.current_project_workspace();
    if let Some(path) = project {
        let store = EventStore::default_in_workspace(path)?;
        if store.read_memories()?.iter().any(|entry| entry.id == id) {
            return Ok(Some(store));
        }
        if state
            .root_store
            .read_memories()?
            .iter()
            .any(|entry| entry.id == id && entry.scope == "global")
        {
            return Ok(Some(state.root_store.clone()));
        }
        Ok(None)
    } else {
        Ok(Some(state.root_store.clone()))
    }
}

pub(super) async fn update_memory(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(edit): Json<MemoryUpdate>,
) -> Response {
    let store = match memory_store_for_id(&state, &id) {
        Ok(Some(store)) => store,
        Ok(None) => return api_error(StatusCode::NOT_FOUND, "未找到指定的长期记忆"),
        Err(error) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    };
    match store.update_memory(&id, edit) {
        Ok(Some(entry)) => Json(entry).into_response(),
        Ok(None) => api_error(StatusCode::NOT_FOUND, "未找到指定的长期记忆"),
        Err(error) => api_error(StatusCode::BAD_REQUEST, error.to_string()),
    }
}

pub(super) async fn remove_memory(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let store = match memory_store_for_id(&state, &id) {
        Ok(Some(store)) => store,
        Ok(None) => return api_error(StatusCode::NOT_FOUND, "未找到指定的长期记忆"),
        Err(error) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    };
    match store.delete_memory(&id) {
        Ok(true) => Json(json!({ "ok": true, "deleted": true })).into_response(),
        Ok(false) => api_error(StatusCode::NOT_FOUND, "未找到指定的长期记忆"),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

#[derive(Deserialize)]
pub(super) struct KnowledgeSourceQuery {
    session_id: String,
}

pub(super) async fn list_knowledge_sources(
    State(state): State<AppState>,
    Query(query): Query<KnowledgeSourceQuery>,
) -> Response {
    let _scope = state.project_lease.read().await;
    let workspace = state.current_project_workspace();
    let store = match state.current_store() {
        Ok(store) => store,
        Err(error) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    };
    if let Err((status, message)) =
        state.authorize_session(&store, workspace.as_deref(), &query.session_id)
    {
        return api_error(status, message);
    }
    let events = match store.load_events(&query.session_id) {
        Ok(events) => events,
        Err(_) => return api_error(StatusCode::NOT_FOUND, "未找到会话记录"),
    };
    let mut sources = Vec::new();
    let mut has_goal = false;
    let mut verifier = None;
    for event in events {
        match event.kind {
            EventKind::UserMessage { .. } => {
                has_goal = true;
                verifier = None;
            }
            EventKind::VerifierCompleted { passed, .. } => verifier = Some(passed),
            EventKind::TurnCompleted { status, .. } => {
                if has_goal && status == TurnStatus::Verified && verifier == Some(true) {
                    sources
                        .push(json!({ "event_id": event.event_id, "timestamp": event.timestamp }));
                }
                // A continuation may retain the previous user task, but
                // must record a fresh verifier before it becomes a source.
                verifier = None;
            }
            _ => {}
        }
    }
    sources.reverse();
    Json(json!({ "sources": sources })).into_response()
}

#[derive(Deserialize)]
pub(super) struct DeriveKnowledgeReq {
    session_id: String,
    turn_event_id: Option<String>,
    category: String,
}

pub(super) async fn derive_knowledge(
    State(state): State<AppState>,
    Json(req): Json<DeriveKnowledgeReq>,
) -> Response {
    let _scope = state.project_lease.read().await;
    let project = state.current_project_workspace();
    let (store, scope) = match project.as_ref() {
        Some(path) => match EventStore::default_in_workspace(path) {
            Ok(store) => (store, "project"),
            Err(error) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
        },
        None => (state.root_store.clone(), "global"),
    };
    if let Err((status, message)) =
        state.authorize_session(&store, project.as_deref(), &req.session_id)
    {
        return api_error(status, message);
    }
    match store.derive_knowledge(
        &req.session_id,
        req.turn_event_id.as_deref(),
        &req.category,
        scope,
    ) {
        Ok(entry) => Json(entry).into_response(),
        Err(error) => api_error(StatusCode::BAD_REQUEST, error.to_string()),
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

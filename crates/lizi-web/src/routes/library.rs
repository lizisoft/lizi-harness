use crate::{api_error, state::AppState};
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use lizi_sandbox::SandboxPolicy;
use lizi_store::{EventStore, LibraryEmbeddingConfig};
use serde::Deserialize;
use serde_json::json;
use std::{fs, path::PathBuf};

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/library", get(list))
        .route("/api/library/import", post(import))
        .route("/api/library/search", post(search))
        .route("/api/library/citation", get(citation))
        .route("/api/library/embedding", post(embedding))
        .route("/api/library/documents/{id}/remove", post(remove))
        .route("/api/library/documents/{id}/access", post(access))
        .route("/api/library/skills/{id}/review", post(review_skill))
        .route("/api/library/skills/{id}/rollback", post(rollback_skill))
}

type ScopeError = (StatusCode, String);

fn project_store(state: &AppState, project_id: &str) -> Result<(EventStore, PathBuf), ScopeError> {
    let config = state.root_store.load_config();
    if project_id.is_empty() || config.active_project_id.as_deref() != Some(project_id) {
        return Err((
            StatusCode::CONFLICT,
            "当前项目已变化，请重新打开知识库。".into(),
        ));
    }
    let workspace = state
        .current_project_workspace()
        .ok_or_else(|| (StatusCode::CONFLICT, "请先打开一个项目。".into()))?;
    let root = workspace
        .canonicalize()
        .map_err(|_| (StatusCode::CONFLICT, "项目目录不可用。".into()))?;
    let registered = config
        .projects
        .iter()
        .find(|project| project.id == project_id)
        .and_then(|project| PathBuf::from(&project.path).canonicalize().ok());
    if registered.as_ref() != Some(&root) {
        return Err((StatusCode::CONFLICT, "当前项目目录已经变化。".into()));
    }
    let control = root.join(".lizi");
    if let Ok(meta) = fs::symlink_metadata(&control) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return Err((StatusCode::BAD_REQUEST, "项目控制目录不能使用链接。".into()));
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if meta.file_attributes() & 0x400 != 0 {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "项目控制目录不能使用重解析点。".into(),
                ));
            }
        }
    }
    let store = EventStore::default_in_workspace(&root)
        .map_err(|error| (StatusCode::INTERNAL_SERVER_ERROR, error.to_string()))?;
    Ok((store, root))
}

#[derive(Deserialize)]
struct ProjectQuery {
    project_id: String,
}

fn response<T: serde::Serialize>(result: anyhow::Result<T>) -> Response {
    match result {
        Ok(value) => Json(value).into_response(),
        Err(error) => api_error(StatusCode::BAD_REQUEST, error.to_string()),
    }
}

async fn list(State(state): State<AppState>, Query(req): Query<ProjectQuery>) -> Response {
    let _lease = state.project_lease.read().await;
    let store = match project_store(&state, &req.project_id) {
        Ok((store, _)) => store,
        Err((status, message)) => return api_error(status, message),
    };
    response((|| {
        Ok(json!({
            "project_id": req.project_id,
            "documents": store.library_documents()?,
            "embedding": store.library_embedding_config()?,
            "skills": store.evolved_skills()?,
        }))
    })())
}

#[derive(Deserialize)]
struct ImportRequest {
    project_id: String,
    path: String,
    #[serde(default)]
    model_access: bool,
}

async fn import(State(state): State<AppState>, Json(req): Json<ImportRequest>) -> Response {
    let _lease = state.project_lease.read().await;
    let (store, root) = match project_store(&state, &req.project_id) {
        Ok(scope) => scope,
        Err((status, message)) => return api_error(status, message),
    };
    let policy = match SandboxPolicy::default_for_workspace(root) {
        Ok(policy) => policy,
        Err(error) => return api_error(StatusCode::BAD_REQUEST, error.to_string()),
    };
    response(
        lizi_tools::library::import_workspace(&store, &policy, &req.path, req.model_access).await,
    )
}

#[derive(Deserialize)]
struct SearchRequest {
    project_id: String,
    query: String,
    #[serde(default)]
    limit: Option<usize>,
}
async fn search(State(state): State<AppState>, Json(req): Json<SearchRequest>) -> Response {
    let _lease = state.project_lease.read().await;
    let store = match project_store(&state, &req.project_id) {
        Ok((store, _)) => store,
        Err((status, message)) => return api_error(status, message),
    };
    response(
        store
            .search_library(&req.query, req.limit.unwrap_or(12), false)
            .await,
    )
}

#[derive(Deserialize)]
struct CitationRequest {
    project_id: String,
    document_id: String,
    chunk_id: String,
}
async fn citation(State(state): State<AppState>, Query(req): Query<CitationRequest>) -> Response {
    let _lease = state.project_lease.read().await;
    let store = match project_store(&state, &req.project_id) {
        Ok((store, _)) => store,
        Err((status, message)) => return api_error(status, message),
    };
    match store.library_citation(&req.document_id, &req.chunk_id) {
        Ok(Some(hit)) => Json(hit).into_response(),
        Ok(None) => api_error(
            StatusCode::NOT_FOUND,
            "引用已不存在，文档可能已经删除或重新导入。",
        ),
        Err(error) => api_error(StatusCode::BAD_REQUEST, error.to_string()),
    }
}

#[derive(Deserialize)]
struct EmbeddingRequest {
    project_id: String,
    config: Option<LibraryEmbeddingConfig>,
}
async fn embedding(State(state): State<AppState>, Json(req): Json<EmbeddingRequest>) -> Response {
    let _lease = state.project_lease.read().await;
    let store = match project_store(&state, &req.project_id) {
        Ok((store, _)) => store,
        Err((status, message)) => return api_error(status, message),
    };
    response(
        store
            .set_library_embedding_config(req.config)
            .map(|()| json!({"ok": true})),
    )
}

#[derive(Deserialize)]
struct DocumentRequest {
    project_id: String,
    expected_sha256: String,
}
async fn remove(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<DocumentRequest>,
) -> Response {
    let _lease = state.project_lease.read().await;
    let store = match project_store(&state, &req.project_id) {
        Ok((store, _)) => store,
        Err((status, message)) => return api_error(status, message),
    };
    match store.delete_library_document(&id, &req.expected_sha256) {
        Ok(true) => Json(json!({"ok":true})).into_response(),
        Ok(false) => api_error(StatusCode::NOT_FOUND, "没有找到该文档索引。"),
        Err(error) => api_error(StatusCode::BAD_REQUEST, error.to_string()),
    }
}

#[derive(Deserialize)]
struct AccessRequest {
    project_id: String,
    expected_sha256: String,
    model_access: bool,
}
async fn access(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<AccessRequest>,
) -> Response {
    let _lease = state.project_lease.read().await;
    let store = match project_store(&state, &req.project_id) {
        Ok((store, _)) => store,
        Err((status, message)) => return api_error(status, message),
    };
    response(store.set_library_model_access(&id, &req.expected_sha256, req.model_access))
}

#[derive(Deserialize)]
struct ReviewRequest {
    project_id: String,
    revision_id: String,
    accept: bool,
    content: Option<String>,
    expected_active_revision: Option<String>,
}
async fn review_skill(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<ReviewRequest>,
) -> Response {
    let _lease = state.project_lease.read().await;
    let store = match project_store(&state, &req.project_id) {
        Ok((store, _)) => store,
        Err((status, message)) => return api_error(status, message),
    };
    response(store.review_skill_revision(
        &id,
        &req.revision_id,
        req.accept,
        req.content.as_deref(),
        req.expected_active_revision.as_deref(),
    ))
}

#[derive(Deserialize)]
struct RollbackRequest {
    project_id: String,
    expected_active_revision: Option<String>,
    restore_revision: Option<String>,
}
async fn rollback_skill(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(req): Json<RollbackRequest>,
) -> Response {
    let _lease = state.project_lease.read().await;
    let store = match project_store(&state, &req.project_id) {
        Ok((store, _)) => store,
        Err((status, message)) => return api_error(status, message),
    };
    response(store.rollback_skill_revision(
        &id,
        req.expected_active_revision.as_deref(),
        req.restore_revision.as_deref(),
    ))
}

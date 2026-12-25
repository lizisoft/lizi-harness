use crate::{api_error, state::AppState};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use lizi_tools::extensions::{self, Action, Manifest, Source};
use serde::Deserialize;
use serde_json::json;
use std::path::PathBuf;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/projects/{id}/extensions", get(list))
        .route("/api/projects/{id}/extensions/preview", post(preview))
        .route("/api/projects/{id}/extensions/manage", post(manage))
}

fn bound_workspace(state: &AppState, id: &str) -> Result<PathBuf, Response> {
    let cfg = state.root_store.load_config();
    let Some(workspace) = state.current_project_workspace() else {
        return Err(api_error(StatusCode::CONFLICT, "请先打开项目。"));
    };
    if cfg.active_project_id.as_deref() != Some(id)
        || !cfg.projects.iter().any(|p| {
            p.id == id
                && std::path::Path::new(&p.path).canonicalize().ok().as_ref() == Some(&workspace)
        })
    {
        return Err(api_error(
            StatusCode::CONFLICT,
            "项目已切换，请刷新工作台。",
        ));
    }
    Ok(workspace)
}

async fn list(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    let _lease = state.project_lease.read().await;
    let workspace = match bound_workspace(&state, &id) {
        Ok(value) => value,
        Err(response) => return response,
    };
    match extensions::load(&workspace) {
        Ok(data) => Json(json!({"state":data,"example":extensions::EXAMPLE})).into_response(),
        Err(error) => api_error(StatusCode::BAD_REQUEST, error.to_string()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PreviewInput {
    manifest: String,
    source: Source,
}

async fn preview(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(input): Json<PreviewInput>,
) -> Response {
    let _lease = state.project_lease.read().await;
    let workspace = match bound_workspace(&state, &id) {
        Ok(value) => value,
        Err(response) => return response,
    };
    let manifest = match Manifest::parse(&input.manifest) {
        Ok(value) => value,
        Err(error) => return api_error(StatusCode::BAD_REQUEST, error.to_string()),
    };
    match extensions::preview_install(&workspace, &manifest, input.source) {
        Ok((revision, update)) => Json(
            json!({"revision":revision,"manifest":manifest,"source":input.source,"update":update}),
        )
        .into_response(),
        Err(error) => api_error(StatusCode::BAD_REQUEST, error.to_string()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ManageInput {
    revision: u64,
    confirmed: bool,
    action: Action,
}

async fn manage(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(input): Json<ManageInput>,
) -> Response {
    if !input.confirmed {
        return api_error(StatusCode::FORBIDDEN, "请先检查扩展清单并确认此操作。");
    }
    let Ok(_lease) = state.project_lease.try_write() else {
        return api_error(StatusCode::CONFLICT, "请等待当前项目任务完成后再修改扩展。");
    };
    let workspace = match bound_workspace(&state, &id) {
        Ok(value) => value,
        Err(response) => return response,
    };
    match extensions::manage(&workspace, input.revision, input.action) {
        Ok(data) => Json(json!({"state":data})).into_response(),
        Err(error) => api_error(StatusCode::BAD_REQUEST, error.to_string()),
    }
}

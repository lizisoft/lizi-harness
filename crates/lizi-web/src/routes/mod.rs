mod chat;
mod config;
mod projects;
mod resources;
mod sessions;
#[cfg(test)]
mod tests;

use crate::security::local_origin_guard;
use crate::startup::STUDIO_SERVICE;
use crate::state::AppState;
use axum::{
    extract::State,
    http::header,
    middleware,
    response::{Html, IntoResponse},
    routing::{delete, get, patch, post},
    Json, Router,
};
use chat::*;
use config::*;
use projects::*;
use resources::*;
use serde_json::{json, Value};
use sessions::*;

const INDEX_HTML: &str = include_str!("../../assets/index.html");
const STYLES_CSS: &str = concat!(
    include_str!("../../assets/styles.css"),
    "\n",
    include_str!("../../assets/onboarding.css")
);
const APP_JS: &str = concat!(
    "(() => {\n",
    include_str!("../../assets/js/rendering.js"),
    "\n",
    include_str!("../../assets/js/usage.js"),
    "\n",
    include_str!("../../assets/js/timeline.js"),
    "\n",
    include_str!("../../assets/js/sessions.js"),
    "\n",
    include_str!("../../assets/js/conversation.js"),
    "\n",
    include_str!("../../assets/app.js"),
    "\n})();\n",
);

pub(super) fn build_router(state: AppState) -> Router {
    Router::new()
        .route("/", get(serve_index))
        .route("/styles.css", get(serve_css))
        .route("/app.js", get(serve_js))
        .route("/api/health", get(health))
        .route("/api/config", get(get_config).post(save_config))
        .route("/api/config/test", post(test_model_connection))
        .route("/api/config/models", post(fetch_models_endpoint))
        .route("/api/mcp/status", get(get_mcp_status))
        .route("/api/projects", get(list_projects).post(add_project))
        .route("/api/projects/pick", post(pick_project_folder))
        .route("/api/projects/select", post(select_project))
        .route("/api/projects/{id}", delete(delete_project))
        .route("/api/git/diff", get(get_git_diff))
        .route("/api/memories", get(list_memories).post(create_memory))
        .route("/api/memories/{id}", delete(remove_memory))
        .route("/api/processes", get(list_processes))
        .route("/api/processes/{id}/stop", post(stop_process))
        .route("/api/sessions", get(list_sessions))
        .route(
            "/api/sessions/{id}",
            patch(update_session).delete(delete_session),
        )
        .route("/api/sessions/{id}/events", get(get_session_events))
        .route("/api/sessions/{id}/abort", post(abort_session))
        .route("/api/sessions/{id}/steer", post(steer_session))
        .route("/api/sessions/{id}/approve", post(approve_tool))
        .route("/api/sessions/{id}/fork", post(fork_session))
        .route("/api/sessions/{id}/rewind", post(rewind_checkpoint))
        .route("/api/uploads", post(upload_file))
        .route("/api/chat/stream", post(chat_stream))
        .layer(middleware::from_fn(local_origin_guard))
        .with_state(state)
}

async fn serve_index() -> Html<&'static str> {
    Html(INDEX_HTML)
}

async fn serve_css() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        STYLES_CSS,
    )
}

async fn serve_js() -> impl IntoResponse {
    (
        [(
            header::CONTENT_TYPE,
            "application/javascript; charset=utf-8",
        )],
        APP_JS,
    )
}

async fn health(State(state): State<AppState>) -> Json<Value> {
    Json(json!({
        "ok": true,
        "service": STUDIO_SERVICE,
        "version": env!("CARGO_PKG_VERSION"),
        "instance_id": state.instance_id,
    }))
}

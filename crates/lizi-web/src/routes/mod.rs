mod attachments;
mod channels;
mod chat;
pub(crate) mod config;
mod engineering;
mod evidence;
mod extensions;
mod jobs;
mod library;
mod office;
mod policy;
mod projects;
mod remote;
mod resources;
mod revision;
mod sessions;
#[cfg(test)]
mod tests;

pub(crate) fn document_transport(
    cfg: &lizi_store::HarnessConfig,
) -> anyhow::Result<serde_json::Value> {
    let transport = policy::doc_transport(cfg, &cfg.active_profile())?;
    Ok(serde_json::to_value(transport)?)
}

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
use jobs::*;
use projects::*;
use resources::*;
use serde_json::{json, Value};
use sessions::*;

const INDEX_HTML: &str = include_str!("../../assets/index.html");
const STYLES_CSS: &str = concat!(
    include_str!("../../assets/styles.css"),
    "\n",
    include_str!("../../assets/onboarding.css"),
    "\n",
    include_str!("../../assets/approvals.css"),
    "\n",
    include_str!("../../assets/jobs.css"),
    "\n",
    include_str!("../../assets/knowledge.css"),
    "\n",
    include_str!("../../assets/recovery.css"),
    "\n",
    include_str!("../../assets/workbench.css"),
    "\n",
    include_str!("../../assets/engineering.css"),
    "\n",
    include_str!("../../assets/library.css"),
    "\n",
    include_str!("../../assets/extensions.css"),
    "\n",
    include_str!("../../assets/remote.css"),
    "\n",
    include_str!("../../assets/evals.css"),
    "\n",
    include_str!("../../assets/studio-v2.css"),
    "\n",
    include_str!("../../assets/attachments.css"),
    "\n",
    include_str!("../../assets/office-easy.css"),
    "\n",
    include_str!("../../assets/project-easy.css"),
    "\n",
    include_str!("../../assets/studio-v21.css"),
    "\n",
    include_str!("../../assets/studio-v22.css"),
    "\n",
    include_str!("../../assets/delivery.css"),
    "\n",
    include_str!("../../assets/reconnect.css"),
    "\n",
    include_str!("../../assets/revision.css")
);
const APP_JS: &str = concat!(
    "(() => {\n",
    include_str!("../../assets/js/rendering.js"),
    "\n",
    include_str!("../../assets/js/usage.js"),
    "\n",
    include_str!("../../assets/js/timeline.js"),
    "\n",
    include_str!("../../assets/js/reconnect.js"),
    "\n",
    include_str!("../../assets/js/sessions.js"),
    "\n",
    include_str!("../../assets/js/conversation.js"),
    "\n",
    include_str!("../../assets/js/jobs.js"),
    "\n",
    include_str!("../../assets/js/channels.js"),
    "\n",
    include_str!("../../assets/js/knowledge.js"),
    "\n",
    include_str!("../../assets/js/workbench.js"),
    "\n",
    include_str!("../../assets/js/engineering.js"),
    "\n",
    include_str!("../../assets/js/library.js"),
    "\n",
    include_str!("../../assets/js/extensions.js"),
    "\n",
    include_str!("../../assets/js/remote.js"),
    "\n",
    include_str!("../../assets/js/evals.js"),
    "\n",
    include_str!("../../assets/js/policy.js"),
    "\n",
    include_str!("../../assets/js/office.js"),
    "\n",
    include_str!("../../assets/js/easy.js"),
    "\n",
    include_str!("../../assets/js/revision.js"),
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
        .route("/api/execution", get(execution_info).post(change_execution))
        .route("/api/browser/run", post(evidence::run_check))
        .route(
            "/api/projects/{id}/checks",
            get(evidence::check_suggestions),
        )
        .route(
            "/api/sessions/{id}/screenshots/{shot}",
            get(evidence::screenshot),
        )
        .route(
            "/api/sessions/{id}/proposals/{artifact}",
            get(evidence::merge_preview),
        )
        .route("/api/config/test", post(test_model_connection))
        .route("/api/config/models", post(fetch_models_endpoint))
        .route("/api/config/capabilities", post(lookup_model))
        .merge(attachments::routes())
        .merge(engineering::routes())
        .merge(library::routes())
        .merge(extensions::routes())
        .merge(remote::routes())
        .merge(office::routes())
        .merge(revision::routes())
        .route("/api/mcp/status", get(get_mcp_status))
        .route("/api/projects", get(list_projects).post(add_project))
        .route("/api/projects/pick", post(pick_project_folder))
        .route("/api/projects/select", post(select_project))
        .route("/api/projects/{id}", delete(delete_project))
        .route("/api/git/diff", get(get_git_diff))
        .route("/api/memories", get(list_memories).post(create_memory))
        .route(
            "/api/memories/{id}",
            delete(remove_memory).patch(update_memory),
        )
        .route("/api/memories/derive", post(derive_knowledge))
        .route("/api/memories/sources", get(list_knowledge_sources))
        .route("/api/jobs", get(list_jobs).post(create_job))
        .route("/api/jobs/{id}", get(get_job))
        .route("/api/jobs/{id}/{action}", post(job_action))
        .route("/api/jobs/{id}/runs/{run_id}/events", get(job_run_events))
        .route("/api/jobs/{id}/runs/{run_id}/resume", post(resume_job_run))
        .route("/api/jobs/{id}/runs/{run_id}/abort", post(abort_job_run))
        .merge(channels::routes())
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
        .route(
            "/api/sessions/{id}/recovery",
            get(recovery_catalog).post(apply_recovery),
        )
        .route(
            "/api/sessions/{id}/recovery/preview",
            post(preview_recovery),
        )
        .route(
            "/api/uploads",
            post(upload_file).layer(axum::extract::DefaultBodyLimit::max(18 * 1024 * 1024)),
        )
        .route(
            "/api/chat/stream",
            post(chat_stream).layer(axum::extract::DefaultBodyLimit::max(24 * 1024 * 1024)),
        )
        .layer(middleware::from_fn_with_state(
            state.clone(),
            public_session_only,
        ))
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

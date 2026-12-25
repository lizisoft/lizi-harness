use crate::{
    api_error,
    jobs::{self, CreateJob},
    state::AppState,
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;

pub(super) async fn list_jobs(State(state): State<AppState>) -> Response {
    match state.jobs.jobs() {
        Ok(jobs) => Json(json!({ "jobs": jobs })).into_response(),
        Err(error) => api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

pub(super) async fn create_job(
    State(state): State<AppState>,
    Json(req): Json<CreateJob>,
) -> Response {
    match jobs::create_job(&state, req) {
        Ok(job) => (StatusCode::CREATED, Json(json!({ "ok": true, "job": job }))).into_response(),
        Err(error) => api_error(StatusCode::BAD_REQUEST, error.to_string()),
    }
}

pub(super) async fn get_job(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.jobs.get(&id) {
        Ok(job) => Json(json!({ "job": job })).into_response(),
        Err(error) => api_error(StatusCode::NOT_FOUND, error.to_string()),
    }
}

pub(super) async fn job_action(
    State(state): State<AppState>,
    Path((id, action)): Path<(String, String)>,
) -> Response {
    if let Err(error) = state.jobs.get(&id) {
        return api_error(StatusCode::NOT_FOUND, error.to_string());
    }
    match state.jobs.action(&id, &action) {
        Ok((job, run_id)) => {
            Json(json!({ "ok": true, "job": job, "run_id": run_id })).into_response()
        }
        Err(error) => api_error(StatusCode::CONFLICT, error.to_string()),
    }
}

pub(super) async fn resume_job_run(
    State(state): State<AppState>,
    Path((id, run_id)): Path<(String, String)>,
) -> Response {
    match state.jobs.resume(&id, &run_id) {
        Ok(()) => Json(json!({ "ok": true, "run_id": run_id })).into_response(),
        Err(error) => api_error(StatusCode::CONFLICT, error.to_string()),
    }
}

pub(super) async fn abort_job_run(
    State(state): State<AppState>,
    Path((id, run_id)): Path<(String, String)>,
) -> Response {
    match state.jobs.abort(&id, &run_id) {
        Ok(()) => Json(json!({ "ok": true, "run_id": run_id })).into_response(),
        Err(error) => api_error(StatusCode::CONFLICT, error.to_string()),
    }
}

pub(super) async fn job_run_events(
    State(state): State<AppState>,
    Path((id, run_id)): Path<(String, String)>,
) -> Response {
    let job = match state.jobs.get(&id) {
        Ok(job) => job,
        Err(error) => return api_error(StatusCode::NOT_FOUND, error.to_string()),
    };
    let run = match job.run(&run_id) {
        Ok(run) => run,
        Err(error) => return api_error(StatusCode::NOT_FOUND, error.to_string()),
    };
    let running = run.status == jobs::RunStatus::Running;
    let result = match run.session_id.as_deref() {
        Some(session) => jobs::job_store(&state, &job).and_then(|store| store.load_events(session)),
        None => Ok(Vec::new()),
    };
    match result {
        Ok(events) => {
            Json(json!({ "session_id":run.session_id, "events":events, "running":running }))
                .into_response()
        }
        Err(error) => api_error(StatusCode::NOT_FOUND, error.to_string()),
    }
}

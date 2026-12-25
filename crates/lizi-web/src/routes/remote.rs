use crate::{api_error, channels::remote::BindingInput, state::AppState};
use axum::{
    extract::{DefaultBodyLimit, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/remote", get(view).post(configure))
        .route("/api/remote/revoke", post(revoke))
        .route("/api/remote/pause", post(pause))
        .route("/api/remote/reply", post(reply))
        .route("/api/remote/review", post(review))
        .layer(DefaultBodyLimit::max(16384))
}

fn respond(result: anyhow::Result<()>) -> Response {
    match result {
        Ok(()) => Json(json!({"ok": true})).into_response(),
        Err(error) => api_error(StatusCode::BAD_REQUEST, error.to_string()),
    }
}

async fn view(State(state): State<AppState>) -> Response {
    match state.channels.remote.view(&state) {
        Ok(view) => Json(view).into_response(),
        Err(error) => api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

async fn configure(State(state): State<AppState>, Json(input): Json<BindingInput>) -> Response {
    respond(state.channels.remote.configure(&state, input))
}

async fn pause(State(state): State<AppState>) -> Response {
    respond(state.channels.remote.pause())
}

async fn revoke(State(state): State<AppState>) -> Response {
    respond(state.channels.remote.revoke(&state))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    event_id: String,
    text: String,
}

async fn reply(State(state): State<AppState>, Json(input): Json<Reply>) -> Response {
    respond(state.channels.remote.reply(&input.event_id, input.text))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Review {
    event_id: String,
    approve: bool,
}

async fn review(State(state): State<AppState>, Json(input): Json<Review>) -> Response {
    respond(
        state
            .channels
            .remote
            .review(&state, &input.event_id, input.approve),
    )
}

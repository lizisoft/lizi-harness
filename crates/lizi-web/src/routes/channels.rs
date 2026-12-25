use crate::{
    api_error,
    channels::{ChannelInput, IncomingReservation, SIGNATURE_HEADER},
    jobs,
    state::AppState,
};
use axum::{
    body::Bytes,
    extract::{DefaultBodyLimit, Path, State},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post, put},
    Json, Router,
};
use serde::Deserialize;
use serde_json::json;

pub(super) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/channels", get(list).post(create))
        .route("/api/channels/{id}", put(update).delete(remove))
        .route("/api/channels/{id}/test", post(test))
        .route("/api/channels/{id}/receipts", get(receipts))
        .route("/api/channels/{id}/trigger", post(trigger))
        .layer(DefaultBodyLimit::max(8192))
}

async fn list(State(state): State<AppState>) -> Response {
    match state.channels.list() {
        Ok(channels) => Json(json!({"channels": channels})).into_response(),
        Err(error) => api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

async fn create(State(state): State<AppState>, Json(input): Json<ChannelInput>) -> Response {
    save(&state, None, input)
}

async fn update(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(input): Json<ChannelInput>,
) -> Response {
    save(&state, Some(&id), input)
}

fn save(state: &AppState, id: Option<&str>, input: ChannelInput) -> Response {
    let result = state.channels.save_channel(id, input, |job_id| {
        jobs::channel_trigger_allowed(state, job_id)
            .map_err(|_| anyhow::anyhow!("绑定任务当前不可触发"))
    });
    match result {
        Ok(channel) => Json(json!({"channel": channel})).into_response(),
        Err(error) => api_error(StatusCode::BAD_REQUEST, error.to_string()),
    }
}

async fn remove(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.channels.remove(&id) {
        Ok(()) => Json(json!({"ok":true})).into_response(),
        Err(error) => api_error(StatusCode::BAD_REQUEST, error.to_string()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TestRequest {
    request_id: String,
}

async fn test(
    State(state): State<AppState>,
    Path(id): Path<String>,
    Json(input): Json<TestRequest>,
) -> Response {
    match state.channels.test(&id, &input.request_id).await {
        Ok(receipt) => Json(json!({"receipt":receipt})).into_response(),
        Err(error) => api_error(StatusCode::BAD_REQUEST, error.to_string()),
    }
}

async fn receipts(State(state): State<AppState>, Path(id): Path<String>) -> Response {
    match state.channels.receipts(&id) {
        Ok(receipts) => Json(json!({"receipts":receipts})).into_response(),
        Err(error) => api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

async fn trigger(
    State(state): State<AppState>,
    Path(id): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let Some(signature) = headers
        .get(SIGNATURE_HEADER)
        .and_then(|header| header.to_str().ok())
    else {
        return api_error(StatusCode::UNAUTHORIZED, "入站签名无效");
    };
    let reservation = state
        .channels
        .reserve_incoming(&id, signature, &body, |job_id| {
            jobs::channel_trigger_allowed(&state, job_id)
                .map_err(|_| anyhow::anyhow!("绑定任务当前不可触发"))
        });
    let result = match reservation {
        Ok(IncomingReservation::Complete(receipt)) => Ok(receipt),
        Ok(IncomingReservation::Trigger { receipt, job_id }) => {
            let run = jobs::trigger_channel(state.clone(), &job_id, &id, &receipt.event_id);
            state.channels.finish_trigger(&receipt, run)
        }
        Err(error) => {
            let message = error.to_string();
            let status = if message == "入站签名无效" {
                StatusCode::UNAUTHORIZED
            } else {
                StatusCode::BAD_REQUEST
            };
            return api_error(status, message);
        }
    };
    match result {
        Ok(receipt) => Json(json!({"receipt":receipt})).into_response(),
        Err(error) => api_error(StatusCode::INTERNAL_SERVER_ERROR, error.to_string()),
    }
}

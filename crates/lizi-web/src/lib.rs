mod channels;
mod folder_picker;
mod jobs;
mod routes;
mod security;
mod startup;
mod state;

use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;

pub use security::{is_masked_api_key, mask_api_key};
pub use startup::{launch, serve, Studio};

fn api_error(status: StatusCode, msg: impl Into<String>) -> Response {
    (status, Json(json!({ "error": msg.into() }))).into_response()
}

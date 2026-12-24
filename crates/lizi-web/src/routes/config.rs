use crate::{
    api_error,
    security::{is_masked_api_key, redact_config, resolve_request_key, restore_masked_keys},
    state::AppState,
};
use anyhow::{anyhow, Result};
use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use lizi_context::ContextCompiler;
use lizi_llm::{
    fetch_remote_models, AnthropicProvider, CompletionOptions, LlmProvider, MockProvider,
    OpenAiCompatProvider,
};
use lizi_protocol::Message;
use lizi_store::{HarnessConfig, ModelProfile};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;

#[derive(Serialize)]
pub(super) struct ConfigResponse {
    workspace: String,
    has_project: bool,
    config: HarnessConfig,
}

#[derive(Deserialize)]
pub(super) struct TestModelReq {
    profile: ModelProfile,
}

#[derive(Deserialize)]
pub(super) struct FetchModelsReq {
    provider: String,
    api_base: String,
    api_key: String,
    #[serde(default)]
    profile_id: Option<String>,
}

pub(super) fn provider_from_profile(
    p: &ModelProfile,
    model_override: Option<&str>,
) -> Result<Arc<dyn LlmProvider>> {
    let model = model_override
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or(&p.model);

    match p.provider.to_lowercase().as_str() {
        "mock" => Ok(Arc::new(MockProvider::new(model))),
        "openai" | "openai_compat" | "deepseek" | "gemini" | "openrouter" | "ollama" => {
            let base = if p.api_base.trim().is_empty() {
                "https://api.openai.com/v1".to_string()
            } else {
                p.api_base.trim().to_string()
            };
            let key = p.api_key.trim().to_string();
            if key.is_empty() && !is_local_model_endpoint(&base) {
                return Err(anyhow!(
                    "模型「{}」尚未填写 API Key，请先在设置中配置。",
                    p.label
                ));
            }
            Ok(Arc::new(OpenAiCompatProvider::new(base, key, model)))
        }
        "anthropic" | "claude" => {
            let base = if p.api_base.trim().is_empty() {
                "https://api.anthropic.com".to_string()
            } else {
                p.api_base.trim().to_string()
            };
            let key = p.api_key.trim().to_string();
            if key.is_empty() {
                return Err(anyhow!(
                    "模型「{}」尚未填写 Anthropic API Key，请先在设置中配置。",
                    p.label
                ));
            }
            Ok(Arc::new(AnthropicProvider::new(base, key, model)))
        }
        other => Err(anyhow!("不支持的 provider 类型: {}", other)),
    }
}

fn is_local_model_endpoint(base: &str) -> bool {
    reqwest::Url::parse(base).is_ok_and(|url| {
        matches!(url.scheme(), "http" | "https")
            && matches!(
                url.host_str(),
                Some("localhost" | "127.0.0.1" | "[::1]" | "::1")
            )
    })
}

pub(super) async fn get_config(State(state): State<AppState>) -> Json<ConfigResponse> {
    let cfg = state.root_store.load_config();
    let has_project = state.current_project_workspace().is_some();
    Json(ConfigResponse {
        workspace: state.current_workspace_display(),
        has_project,
        config: redact_config(&cfg),
    })
}

pub(super) async fn save_config(
    State(state): State<AppState>,
    Json(mut cfg): Json<HarnessConfig>,
) -> Response {
    let existing = state.root_store.load_config();
    let mcp_changed = existing.mcp_servers != cfg.mcp_servers;
    if let Err(error) = restore_masked_keys(&mut cfg, &existing) {
        return api_error(StatusCode::BAD_REQUEST, error.to_string());
    }

    match state.root_store.save_config(&cfg) {
        Ok(()) => {
            if mcp_changed {
                state.mcp_pool.lock().await.invalidate();
            }
            let saved = state.root_store.load_config();
            Json(json!({ "ok": true, "config": redact_config(&saved) })).into_response()
        }
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

pub(super) async fn get_mcp_status(State(state): State<AppState>) -> Json<Value> {
    let pool = state.mcp_pool.lock().await;
    Json(json!({
        "initialized": pool.initialized,
        "tool_count": pool.cached_tools.len(),
        "notes": pool.status_notes,
    }))
}

pub(super) async fn test_model_connection(
    State(state): State<AppState>,
    Json(mut req): Json<TestModelReq>,
) -> Response {
    if is_masked_api_key(&req.profile.api_key) {
        let existing = state.root_store.load_config();
        req.profile.api_key = match resolve_request_key(
            &existing,
            Some(&req.profile.id),
            &req.profile.provider,
            &req.profile.api_base,
        ) {
            Ok(key) => key,
            Err(error) => return api_error(StatusCode::BAD_REQUEST, error.to_string()),
        };
    }

    let provider = match provider_from_profile(&req.profile, None) {
        Ok(p) => p,
        Err(e) => return api_error(StatusCode::BAD_REQUEST, e.to_string()),
    };

    let mut cc = ContextCompiler::new("Reply with a short greeting: OK.", 4096);
    cc.push_message(Message::user("Ping"));
    let compiled = cc.compile(&[]);
    let mut noop1 = |_: &str| {};
    let mut noop2 = |_: &str| {};

    match provider
        .complete(
            &compiled,
            &[],
            &CompletionOptions::default(),
            &mut noop1,
            &mut noop2,
        )
        .await
    {
        Ok(res) => Json(json!({
            "ok": true,
            "latency_ms": res.latency_ms,
            "reply": res.content,
            "model": provider.model_name(),
        }))
        .into_response(),
        Err(e) => api_error(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

pub(super) async fn fetch_models_endpoint(
    State(state): State<AppState>,
    Json(mut req): Json<FetchModelsReq>,
) -> Response {
    if is_masked_api_key(&req.api_key) {
        let existing = state.root_store.load_config();
        req.api_key = match resolve_request_key(
            &existing,
            req.profile_id.as_deref(),
            &req.provider,
            &req.api_base,
        ) {
            Ok(key) => key,
            Err(error) => return api_error(StatusCode::BAD_REQUEST, error.to_string()),
        };
    }

    match fetch_remote_models(&req.provider, &req.api_base, &req.api_key).await {
        Ok(models) => Json(json!({ "ok": true, "models": models })).into_response(),
        Err(e) => api_error(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

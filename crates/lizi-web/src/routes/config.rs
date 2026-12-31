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
    fetch_remote_model_detail, fetch_remote_model_details, AnthropicProvider, CompletionOptions,
    LlmProvider, MockProvider, OpenAiCompatProvider, OpenAiResponsesProvider,
};
use lizi_protocol::Message;
use lizi_store::{HarnessConfig, ModelProfile};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;

#[derive(Serialize)]
pub(super) struct ConfigResponse {
    model_binding: String,
    workspace: String,
    has_project: bool,
    config: HarnessConfig,
}

#[derive(Deserialize)]
pub(super) struct TestModelReq {
    profile: ModelProfile,
}

#[derive(Deserialize)]
pub(super) struct Lookup {
    profile_id: String,
    model: String,
}

pub(super) async fn lookup_model(
    State(state): State<AppState>,
    Json(req): Json<Lookup>,
) -> Response {
    let cfg = state.root_store.load_config();
    let Some(p) = cfg.profiles.iter().find(|p| p.id == req.profile_id) else {
        return api_error(StatusCode::NOT_FOUND, "请先保存模型设置。");
    };
    let model = req.model.trim();
    if model.is_empty()
        || model.len() > 1024
        || matches!(model, "." | "..")
        || model.chars().any(char::is_control)
    {
        return api_error(StatusCode::BAD_REQUEST, "模型名称无效。");
    }
    match fetch_remote_model_detail(&p.provider, &p.api_base, &p.api_key, model).await {
        Ok(entry) if entry.id == model => {
            Json(json!({"ok":true,"model":model,"capabilities":entry.capabilities})).into_response()
        }
        Ok(_) => api_error(
            StatusCode::CONFLICT,
            "接口返回的模型编号与选择不一致，未采用元数据。",
        ),
        Err(e) => api_error(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

#[derive(Deserialize)]
pub(super) struct FetchModelsReq {
    provider: String,
    api_base: String,
    api_key: String,
    #[serde(default)]
    profile_id: Option<String>,
}

pub(crate) use super::policy::autonomy;

pub(crate) fn configured_provider(
    cfg: &HarnessConfig,
    p: &ModelProfile,
    model_override: Option<&str>,
) -> Result<Arc<dyn LlmProvider>> {
    let model = model_override
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or(&p.model);

    let caps = super::policy::capabilities(cfg, p, model)?;
    match p.provider.to_lowercase().as_str() {
        "mock" => Ok(Arc::new(MockProvider::new(model))),
        "openai" | "openai_compat" | "openai_responses" | "responses" | "deepseek" | "gemini"
        | "openrouter" | "ollama" => {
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
            if caps.api == lizi_llm::ModelApi::Responses {
                let fallback = cfg
                    .model_policies
                    .get(&p.id)
                    .is_some_and(|s| s.chat_fallback);
                let declared_off_support = super::policy::declared_off_support(cfg, p, model)?;
                Ok(Arc::new(
                    OpenAiResponsesProvider::new(base, key, model)
                        .with_capabilities(caps)
                        .with_declared_off_support(declared_off_support)
                        .with_chat_fallback(fallback),
                ))
            } else {
                Ok(Arc::new(
                    OpenAiCompatProvider::new(base, key, model).with_capabilities(caps),
                ))
            }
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
            Ok(Arc::new(
                AnthropicProvider::new(base, key, model).with_capabilities(caps),
            ))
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
    let mut cfg = state.root_store.load_config();
    cfg.autonomy = json!(autonomy(&cfg));
    let has_project = state.current_project_workspace().is_some();
    Json(ConfigResponse {
        model_binding: super::policy::binding(&cfg, &cfg.active_profile()),
        workspace: state.current_workspace_display(),
        has_project,
        config: redact_config(&cfg),
    })
}

pub(super) async fn save_config(
    State(state): State<AppState>,
    Json(mut cfg): Json<HarnessConfig>,
) -> Response {
    let _scope = state.project_lease.read().await;
    let existing = state.root_store.load_config();
    // Project membership and selection belong exclusively to /api/projects.
    if cfg.active_project_id != existing.active_project_id {
        return api_error(
            StatusCode::CONFLICT,
            "另一个窗口已切换项目，请刷新后再保存。",
        );
    }
    cfg.projects.clone_from(&existing.projects);
    // Compare actual credential identity while validating model candidate authorizations.
    if let Err(error) = restore_masked_keys(&mut cfg, &existing) {
        return api_error(StatusCode::BAD_REQUEST, error.to_string());
    }
    if let Err(error) = super::policy::validate(&mut cfg, &existing) {
        return api_error(StatusCode::BAD_REQUEST, error.to_string());
    }
    cfg.sandbox_mode = existing.sandbox_mode;
    for (id, value) in &cfg.browser_checks {
        if !cfg.projects.iter().any(|p| &p.id == id) {
            return api_error(StatusCode::BAD_REQUEST, "验收方案没有对应的项目。");
        }
        if let Err(e) = super::evidence::automatic_request(value) {
            return api_error(StatusCode::BAD_REQUEST, format!("{e:#}"));
        }
    }
    let mcp_changed =
        existing.mcp_servers != cfg.mcp_servers || existing.sandbox_mode != cfg.sandbox_mode;

    match state.root_store.save_config(&cfg) {
        Ok(()) => {
            if mcp_changed {
                state.mcp_pool.lock().await.invalidate();
            }
            let saved = state.root_store.load_config();
            Json(json!({ "ok": true, "config": redact_config(&saved),"model_binding":super::policy::binding(&saved,&saved.active_profile()) })).into_response()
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

pub(super) async fn execution_info(State(state): State<AppState>) -> Json<Value> {
    use lizi_protocol::SandboxMode;
    let cfg = state.root_store.load_config();
    let project = state.current_project_workspace();
    let mode = project
        .as_ref()
        .map(|p| state.execution_mode_for(p))
        .unwrap_or_else(|| {
            if cfg.sandbox_mode == SandboxMode::TrustedLocal {
                SandboxMode::TrustedLocal
            } else {
                SandboxMode::OsNative
            }
        });
    Json(
        json!({"mode":mode,"shell":lizi_sandbox::sandbox_shell_name(mode),"workspace":state.current_workspace_display(),
        "project_id":cfg.active_project_id}),
    )
}

#[derive(Deserialize)]
pub(super) struct ExecutionRequest {
    #[serde(default)]
    project_id: String,
    mode: lizi_protocol::SandboxMode,
    #[serde(default)]
    confirm: bool,
}

pub(super) async fn change_execution(
    State(state): State<AppState>,
    Json(req): Json<ExecutionRequest>,
) -> Response {
    use lizi_protocol::SandboxMode;
    let Ok(_scope) = state.change_scope().await else {
        return api_error(StatusCode::CONFLICT, "请等待当前任务结束后再修改命令权限。");
    };
    let project = state.current_project_workspace();
    let mut cfg = state.root_store.load_config();
    if !req.project_id.is_empty() && cfg.active_project_id.as_deref() != Some(&req.project_id) {
        return api_error(StatusCode::CONFLICT, "当前项目已变化。");
    }
    if let Some(ref project_path) = project {
        if !req.project_id.is_empty()
            && !cfg.projects.iter().any(|p| {
                p.id == req.project_id
                    && std::path::Path::new(&p.path).canonicalize().ok().as_ref()
                        == Some(project_path)
            })
        {
            return api_error(StatusCode::CONFLICT, "当前项目已变化。");
        }
    }
    if req.mode == SandboxMode::TrustedLocal && !req.confirm {
        return api_error(StatusCode::BAD_REQUEST, "需要明确确认兼容模式。");
    }
    let has_running = state
        .active_runs
        .lock()
        .map_or(true, |runs| !runs.is_empty())
        || match project.as_ref() {
            Some(p) => state.processes.running_in(p).await,
            None => false,
        };
    if has_running {
        return api_error(StatusCode::CONFLICT, "请先停止正在运行的任务和后台进程。");
    }
    cfg.sandbox_mode = req.mode;
    if let Err(e) = state.root_store.save_config(&cfg) {
        return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    if let Ok(mut scope) = state.trusted_workspace.write() {
        *scope = (req.mode == SandboxMode::TrustedLocal)
            .then_some(project)
            .flatten();
    }
    state.mcp_pool.lock().await.invalidate();
    execution_info(State(state.clone())).await.into_response()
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

    let provider = match configured_provider(&state.root_store.load_config(), &req.profile, None) {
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

    match fetch_remote_model_details(&req.provider, &req.api_base, &req.api_key).await {
        Ok(entries) => {
            let models: Vec<_> = entries.iter().map(|m| &m.id).collect();
            let capabilities: std::collections::BTreeMap<_, _> = entries
                .iter()
                .filter(|m| {
                    m.capabilities.provenance == lizi_llm::CapabilitySource::ProviderMetadata
                })
                .take(5000)
                .map(|m| (&m.id, &m.capabilities))
                .collect();
            Json(json!({ "ok": true, "models": models, "capabilities":capabilities }))
                .into_response()
        }
        Err(e) => api_error(StatusCode::BAD_GATEWAY, e.to_string()),
    }
}

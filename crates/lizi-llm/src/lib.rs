use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use futures_util::StreamExt;
use lizi_context::CompiledContext;
use lizi_protocol::{new_id, Message, ReasoningEffort, Role, ToolCall, ToolSpec, Usage};
use pricing::{ProviderUsage, UsageFormat};
use reqwest::Client;
use retry::{is_event_stream, send_request, AttemptError, Retry, SseBuffer, SseData};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::sync::OnceLock;
use std::time::Instant;

mod capabilities;
mod completion_guard;
use completion_guard::{chat_calls, checked_calls, stop_reason, tool_arguments};
mod pricing;
mod responses;
mod retry;
pub use capabilities::{
    fetch_remote_model_detail, fetch_remote_model_details, model_capabilities, CapabilitySource,
    ModelApi, ModelCapabilities, RemoteModel,
};
pub use responses::OpenAiResponsesProvider;
#[cfg(test)]
mod retry_tests;

fn shared_http_client() -> &'static Client {
    static CLIENT: OnceLock<Client> = OnceLock::new();
    // A URL supplied by a provider is never a second authorization to send a credential.
    CLIENT.get_or_init(|| {
        Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(std::time::Duration::from_secs(10))
            .build()
            .expect("could not build model HTTP client")
    })
}

#[derive(Debug, Clone, Default)]
pub struct CompletionOptions {
    pub reasoning_effort: ReasoningEffort,
}

#[derive(Debug, Clone)]
pub struct LlmCompletion {
    pub content: String,
    pub reasoning: Option<String>,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Usage,
    pub latency_ms: u64,
}

#[async_trait]
pub trait LlmProvider: Send + Sync {
    fn provider_name(&self) -> &str;
    fn model_name(&self) -> &str;
    fn capabilities(&self) -> ModelCapabilities {
        model_capabilities(self.provider_name(), "", self.model_name())
    }
    fn negotiated_api(&self) -> ModelApi {
        self.capabilities().api
    }
    async fn complete(
        &self,
        ctx: &CompiledContext,
        tools: &[ToolSpec],
        opts: &CompletionOptions,
        on_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
        on_reasoning_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
    ) -> Result<LlmCompletion>;
}

/// Live model discovery: calls GET {api_base}/models using the user's API key.
pub async fn fetch_remote_models(
    provider: &str,
    api_base: &str,
    api_key: &str,
) -> Result<Vec<String>> {
    Ok(fetch_remote_model_details(provider, api_base, api_key)
        .await?
        .into_iter()
        .map(|model| model.id)
        .collect())
}

/// OpenAI-compatible Chat Completions provider:
/// Supports OpenAI, DeepSeek (incl. `deepseek-reasoner` + `reasoning_content` streaming),
/// DashScope/Qwen, Gemini OpenAI endpoint, OpenRouter, Ollama, vLLM.
pub struct OpenAiCompatProvider {
    client: Client,
    api_base: String,
    api_key: String,
    model: String,
    capabilities: ModelCapabilities,
    history: responses::NativeOutputCache,
    responses_fallback: OnceLock<OpenAiResponsesProvider>,
    responses_fallback_gate: tokio::sync::Mutex<()>,
}

impl OpenAiCompatProvider {
    pub fn new(
        api_base: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        let api_base = api_base.into().trim_end_matches('/').to_string();
        let model = model.into();
        let capabilities = model_capabilities("openai", &api_base, &model);
        Self {
            client: shared_http_client().clone(),
            api_base,
            api_key: api_key.into(),
            model,
            capabilities,
            history: responses::NativeOutputCache::default(),
            responses_fallback: OnceLock::new(),
            responses_fallback_gate: tokio::sync::Mutex::new(()),
        }
    }

    pub fn with_capabilities(mut self, mut capabilities: ModelCapabilities) -> Self {
        capabilities.api = ModelApi::ChatCompletions;
        self.capabilities = capabilities;
        self
    }

    fn effective_model(&self, _effort: ReasoningEffort) -> String {
        self.model.clone()
    }

    fn replays_reasoning_content(&self) -> bool {
        let model = self.model.to_ascii_lowercase();
        model.contains("deepseek-flash")
            || model.contains("deepseek-v4")
            || model.contains("deepseek-v3.2")
    }

    fn build_messages(ctx: &CompiledContext) -> Vec<Value> {
        let mut out = Vec::new();
        out.push(json!({
            "role": "system",
            "content": ctx.immutable_prefix,
        }));
        for m in &ctx.messages {
            match m.role {
                Role::System => out.push(json!({"role": "system", "content": m.content})),
                Role::User => {
                    if m.images.is_empty() {
                        out.push(json!({"role": "user", "content": m.content}));
                    } else {
                        let mut parts = Vec::with_capacity(1 + m.images.len());
                        parts.push(json!({
                            "type": "text",
                            "text": m.content,
                        }));
                        for img in &m.images {
                            parts.push(json!({
                                "type": "image_url",
                                "image_url": {
                                    "url": format!("data:{};base64,{}", img.mime_type, img.data_base64),
                                }
                            }));
                        }
                        out.push(json!({"role": "user", "content": parts}));
                    }
                }
                Role::Assistant => {
                    if m.tool_calls.is_empty() {
                        out.push(json!({"role": "assistant", "content": m.content}));
                    } else {
                        let calls: Vec<Value> = m
                            .tool_calls
                            .iter()
                            .map(|tc| {
                                json!({
                                    "id": tc.id,
                                    "type": "function",
                                    "function": {
                                        "name": tc.name,
                                        "arguments": tc.arguments.to_string(),
                                    }
                                })
                            })
                            .collect();
                        out.push(json!({
                            "role": "assistant",
                            "content": if m.content.is_empty() { Value::Null } else { json!(m.content) },
                            "tool_calls": calls,
                        }));
                    }
                }
                Role::Tool => {
                    out.push(json!({
                        "role": "tool",
                        "tool_call_id": m.tool_call_id.clone().unwrap_or_default(),
                        "content": m.content,
                    }));
                }
            }
        }
        out
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReasoningSpec {
    pub levels: &'static [ReasoningEffort],
    pub fixed_on: bool,
}

const LEVELS_EMPTY: &[ReasoningEffort] = &[];
const LEVELS_LMH: &[ReasoningEffort] = &[
    ReasoningEffort::Low,
    ReasoningEffort::Medium,
    ReasoningEffort::High,
];
const LEVELS_OLMH: &[ReasoningEffort] = &[
    ReasoningEffort::Off,
    ReasoningEffort::Low,
    ReasoningEffort::Medium,
    ReasoningEffort::High,
];
const LEVELS_OLHM: &[ReasoningEffort] = &[
    ReasoningEffort::Off,
    ReasoningEffort::Low,
    ReasoningEffort::High,
    ReasoningEffort::Max,
];
const LEVELS_OLMHX: &[ReasoningEffort] = &[
    ReasoningEffort::Off,
    ReasoningEffort::Low,
    ReasoningEffort::Medium,
    ReasoningEffort::High,
    ReasoningEffort::XHigh,
];
const LEVELS_OLMHXM: &[ReasoningEffort] = &[
    ReasoningEffort::Off,
    ReasoningEffort::Low,
    ReasoningEffort::Medium,
    ReasoningEffort::High,
    ReasoningEffort::XHigh,
    ReasoningEffort::Max,
];

fn reasoning_rank(effort: ReasoningEffort) -> u8 {
    match effort {
        ReasoningEffort::Off => 0,
        ReasoningEffort::Low => 1,
        ReasoningEffort::Medium => 2,
        ReasoningEffort::High => 3,
        ReasoningEffort::XHigh => 4,
        ReasoningEffort::Max => 5,
    }
}

fn reasoning_wire_str(effort: ReasoningEffort) -> &'static str {
    match effort {
        ReasoningEffort::Off => "none",
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        ReasoningEffort::High => "high",
        ReasoningEffort::XHigh => "xhigh",
        ReasoningEffort::Max => "max",
    }
}

/// Resolves the supported reasoning-effort stops for a given provider/endpoint/model.
pub fn resolve_reasoning_spec(provider: &str, api_base: &str, model: &str) -> ReasoningSpec {
    let prov = provider.trim().to_lowercase();
    let base = api_base.trim().to_lowercase();
    let m = model.trim().to_lowercase();
    let tail = m.rsplit('/').next().unwrap_or(m.as_str());

    if prov == "mock" {
        return ReasoningSpec {
            levels: LEVELS_OLMH,
            fixed_on: false,
        };
    }

    // DeepSeek family
    if base.contains("deepseek.com") || tail.starts_with("deepseek") {
        if tail.contains("reasoner") || tail.contains("-r1") || tail.starts_with("deepseek-r1") {
            return ReasoningSpec {
                levels: LEVELS_EMPTY,
                fixed_on: true,
            };
        }
        if tail.contains("flash")
            || tail.contains("v4")
            || tail.contains("v3.2")
            || base.contains("deepseek.com")
        {
            return ReasoningSpec {
                levels: LEVELS_OLHM,
                fixed_on: false,
            };
        }
        return ReasoningSpec {
            levels: LEVELS_EMPTY,
            fixed_on: false,
        };
    }

    // Anthropic Claude family
    if prov == "anthropic" || prov == "claude" || tail.starts_with("claude") {
        if tail.starts_with("claude-3-5")
            || tail.starts_with("claude-3.5")
            || tail.starts_with("claude-3-haiku")
            || tail.starts_with("claude-3-opus")
            || tail.starts_with("claude-3-sonnet")
            || tail.starts_with("claude-2")
        {
            return ReasoningSpec {
                levels: LEVELS_EMPTY,
                fixed_on: false,
            };
        }
        if tail.contains("opus-4-6")
            || tail.contains("opus-4.6")
            || tail.contains("opus-4-5")
            || tail.contains("opus-4.5")
            || tail.contains("sonnet-4-6")
            || tail.contains("sonnet-4.6")
            || tail.contains("claude-4.6")
            || tail.contains("claude-4-6")
            || tail.contains("claude-4.5")
            || tail.contains("claude-4-5")
            || tail.contains("claude-5")
        {
            return ReasoningSpec {
                levels: LEVELS_OLMHXM,
                fixed_on: false,
            };
        }
        return ReasoningSpec {
            levels: LEVELS_OLMH,
            fixed_on: false,
        };
    }

    // OpenAI GPT / o-series / Codex family
    if tail.starts_with("o1") || tail.starts_with("o3") || tail.starts_with("o4") {
        return ReasoningSpec {
            levels: LEVELS_LMH,
            fixed_on: false,
        };
    }
    if tail.starts_with("gpt-4o")
        || tail.starts_with("gpt-4.1")
        || tail.starts_with("gpt-4-turbo")
        || tail.starts_with("gpt-4-")
        || tail == "gpt-4"
        || tail.starts_with("gpt-3.5")
    {
        return ReasoningSpec {
            levels: LEVELS_EMPTY,
            fixed_on: false,
        };
    }
    if tail.starts_with("gpt-6")
        || ((tail.starts_with("gpt-5") || tail.contains("codex")) && tail.contains("pro"))
    {
        return ReasoningSpec {
            levels: LEVELS_OLMHXM,
            fixed_on: false,
        };
    }
    if tail.starts_with("gpt-5.2")
        || tail.starts_with("gpt-5.3")
        || tail.starts_with("gpt-5.4")
        || tail.contains("codex")
    {
        return ReasoningSpec {
            levels: LEVELS_OLMHX,
            fixed_on: false,
        };
    }
    if tail.starts_with("gpt-5") {
        return ReasoningSpec {
            levels: LEVELS_OLMH,
            fixed_on: false,
        };
    }

    // Google Gemini family
    if tail.starts_with("gemini") {
        if tail.contains("2.0-flash-thinking") {
            return ReasoningSpec {
                levels: LEVELS_EMPTY,
                fixed_on: true,
            };
        }
        if tail.contains("gemini-2.0") || tail.contains("gemini-1.5") || tail.contains("gemini-1.0")
        {
            return ReasoningSpec {
                levels: LEVELS_EMPTY,
                fixed_on: false,
            };
        }
        if tail.contains("gemini-2.5-pro")
            || tail.contains("gemini-3-pro")
            || tail.contains("gemini-3.0-pro")
        {
            return ReasoningSpec {
                levels: LEVELS_LMH,
                fixed_on: false,
            };
        }
        return ReasoningSpec {
            levels: LEVELS_OLMH,
            fixed_on: false,
        };
    }

    // Qwen / DashScope family
    if tail.starts_with("qwq") {
        return ReasoningSpec {
            levels: LEVELS_EMPTY,
            fixed_on: true,
        };
    }
    if tail.starts_with("qwen") {
        if tail.starts_with("qwen2") || tail.starts_with("qwen-2") {
            return ReasoningSpec {
                levels: LEVELS_EMPTY,
                fixed_on: false,
            };
        }
        return ReasoningSpec {
            levels: LEVELS_OLMH,
            fixed_on: false,
        };
    }

    // Known non-reasoning open-weights families
    if tail.starts_with("llama-3") || tail.starts_with("mistral") || tail.starts_with("gemma-2") {
        return ReasoningSpec {
            levels: LEVELS_EMPTY,
            fixed_on: false,
        };
    }

    ReasoningSpec {
        levels: LEVELS_OLMH,
        fixed_on: false,
    }
}

/// Maps any requested effort to the closest supported stop (ties break upward).
pub fn clamp_reasoning_effort(
    requested: ReasoningEffort,
    levels: &[ReasoningEffort],
) -> Option<ReasoningEffort> {
    let target = reasoning_rank(requested);
    let mut best: Option<ReasoningEffort> = None;
    let mut best_dist = u8::MAX;
    for &lvl in levels {
        let r = reasoning_rank(lvl);
        let dist = r.abs_diff(target);
        if best.is_none()
            || dist < best_dist
            || (dist == best_dist && r > reasoning_rank(best.unwrap()))
        {
            best = Some(lvl);
            best_dist = dist;
        }
    }
    best
}

#[cfg(test)]
fn apply_openai_reasoning_params(
    body: &mut Value,
    api_base: &str,
    model: &str,
    effort: ReasoningEffort,
) {
    apply_openai_reasoning_params_with_caps(
        body,
        api_base,
        model,
        effort,
        &model_capabilities("openai", api_base, model),
    );
}

fn apply_openai_reasoning_params_with_caps(
    body: &mut Value,
    api_base: &str,
    model: &str,
    effort: ReasoningEffort,
    caps: &ModelCapabilities,
) {
    let spec = resolve_reasoning_spec("openai", api_base, model);
    let fixed_on = caps.reasoning_fixed_on.unwrap_or(spec.fixed_on);
    let clamped =
        clamp_reasoning_effort(effort, caps.reasoning_levels.as_deref().unwrap_or_default());
    let base_lower = api_base.to_lowercase();
    let lower = model.to_lowercase();
    let tail = lower.rsplit('/').next().unwrap_or(lower.as_str());

    if base_lower.contains("api.deepseek.com") || tail.starts_with("deepseek") {
        if fixed_on {
            return;
        }
        match clamped {
            None => {}
            Some(ReasoningEffort::Off) => {
                body["thinking"] = json!({"type": "disabled"});
            }
            Some(eff) => {
                body["thinking"] = json!({"type": "enabled"});
                body["reasoning_effort"] = json!(reasoning_wire_str(eff));
            }
        }
        return;
    }

    if base_lower.contains("dashscope") || tail.starts_with("qwen") {
        if fixed_on {
            return;
        }
        match clamped {
            None => {}
            Some(ReasoningEffort::Off) => {
                body["enable_thinking"] = json!(false);
            }
            Some(eff) => {
                body["enable_thinking"] = json!(true);
                body["reasoning_effort"] = json!(reasoning_wire_str(eff));
            }
        }
        return;
    }

    if let Some(eff) = clamped {
        if eff != ReasoningEffort::Off
            || (caps.provenance == CapabilitySource::ProviderMetadata
                && caps
                    .reasoning_levels
                    .as_deref()
                    .is_some_and(|levels| levels.contains(&ReasoningEffort::Off)))
        {
            body["reasoning_effort"] = json!(reasoning_wire_str(eff));
        }
    }
}

#[async_trait]
impl LlmProvider for OpenAiCompatProvider {
    fn provider_name(&self) -> &str {
        "openai_compat"
    }

    fn model_name(&self) -> &str {
        &self.model
    }

    fn capabilities(&self) -> ModelCapabilities {
        self.capabilities.clone()
    }

    fn negotiated_api(&self) -> ModelApi {
        if self.responses_fallback.get().is_some() {
            ModelApi::Responses
        } else {
            ModelApi::ChatCompletions
        }
    }

    async fn complete(
        &self,
        ctx: &CompiledContext,
        tools: &[ToolSpec],
        opts: &CompletionOptions,
        on_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
        on_reasoning_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
    ) -> Result<LlmCompletion> {
        self.capabilities.validate_input(ctx, tools)?;
        {
            let _guard = self.responses_fallback_gate.lock().await;
            if let Some(native) = self.responses_fallback.get() {
                return native
                    .complete(ctx, tools, opts, on_delta, on_reasoning_delta)
                    .await;
            }
        }
        let start = Instant::now();
        let url = format!("{}/chat/completions", self.api_base);
        let eff_model = self.effective_model(opts.reasoning_effort);

        let tool_defs: Vec<Value> = tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.input_schema,
                    }
                })
            })
            .collect();

        let mut messages = Self::build_messages(ctx);
        if self.replays_reasoning_content() && !tools.is_empty() {
            for (index, message) in ctx.messages.iter().enumerate() {
                if message.role == Role::Assistant {
                    if let Some(items) = self.history.get_any(ctx, index, message) {
                        if let Some(reasoning) = items.first().and_then(Value::as_str) {
                            messages[index + 1]["reasoning_content"] = json!(reasoning);
                        }
                    }
                }
            }
        }
        let mut body = json!({
            "model": eff_model,
            "messages": messages,
            "stream": true,
            "stream_options": { "include_usage": true },
        });
        if !tool_defs.is_empty() {
            body["tools"] = json!(tool_defs);
            if let Some(parallel) = self.capabilities.parallel_tools {
                body["parallel_tool_calls"] = json!(parallel);
            }
        }

        if let Some(limit) = self.capabilities.output_limit(ctx.estimated_tokens) {
            let model = eff_model
                .rsplit('/')
                .next()
                .unwrap_or(&eff_model)
                .to_ascii_lowercase();
            let preferred = if model.starts_with("gpt-5")
                || model.starts_with("gpt-6")
                || model.starts_with("o1")
                || model.starts_with("o3")
                || model.starts_with("o4")
            {
                "max_completion_tokens"
            } else {
                "max_tokens"
            };
            let field = self
                .capabilities
                .output_token_parameter
                .as_deref()
                .filter(|param| matches!(*param, "max_tokens" | "max_completion_tokens"))
                .unwrap_or(preferred);
            body[field] = json!(limit);
        }

        // Attach model-aware reasoning parameters (DeepSeek thinking + effort, Qwen enable_thinking, OpenAI/Gemini/OpenRouter effort)
        apply_openai_reasoning_params_with_caps(
            &mut body,
            &self.api_base,
            &eff_model,
            opts.reasoning_effort,
            &self.capabilities,
        );

        let has_tools = !tools.is_empty();
        let has_reasoning_effort = body.get("reasoning_effort").is_some();
        let mut retry = Retry::new();
        loop {
            let request = self
                .client
                .post(&url)
                .bearer_auth(&self.api_key)
                .json(&body);
            let attempt = async {
                let response = send_request(request).await?;
                read_openai_response(
                    response,
                    &eff_model,
                    &self.api_base,
                    ctx.estimated_tokens,
                    start,
                    on_delta,
                    on_reasoning_delta,
                )
                .await
            };
            let result = retry.attempt(attempt).await;
            match result {
                Ok(Some(mut completion)) => {
                    // Failed requests have no reliable usage receipt.
                    completion.usage.estimated |= retry.retried();
                    if self.replays_reasoning_content() {
                        if let Some(reasoning) = &completion.reasoning {
                            self.history
                                .record_all(ctx, &completion, vec![json!(reasoning)]);
                        }
                    }
                    return Ok(completion);
                }
                Ok(None) => continue,
                Err(err)
                    if should_upgrade_to_responses(&err, has_tools, has_reasoning_effort) =>
                {
                    let _guard = self.responses_fallback_gate.lock().await;
                    // A concurrent request may already have negotiated this instance's transport.
                    let candidate = self.responses_fallback.get().is_none().then(|| {
                        OpenAiResponsesProvider::new(&self.api_base, &self.api_key, &eff_model)
                            .with_capabilities(self.capabilities.clone())
                            .with_client(self.client.clone())
                    });
                    let native = self
                        .responses_fallback
                        .get()
                        .or(candidate.as_ref())
                        .expect("existing or candidate Responses provider");
                    match native
                        .complete(ctx, tools, opts, on_delta, on_reasoning_delta)
                        .await
                    {
                        Ok(mut completion) => {
                            if let Some(candidate) = candidate {
                                let _ = self.responses_fallback.set(candidate);
                            }
                            // The unsuccessful Chat attempt has no reliable usage receipt.
                            completion.usage.estimated = true;
                            return Ok(completion);
                        }
                        Err(fallback_err) => {
                            return Err(anyhow!(
                                "{err}\n已尝试自动切换至 /v1/responses，但仍失败：{fallback_err}\n建议在「设置 → 模型连接」中将兼容格式改为「OpenAI · Responses」，或关闭思考强度。"
                            ));
                        }
                    }
                }
                Err(err) => return Err(err),
            }
        }
    }
}

fn should_upgrade_to_responses(
    err: &anyhow::Error,
    has_tools: bool,
    has_reasoning_effort: bool,
) -> bool {
    if !has_tools {
        return false;
    }
    // This prefix is produced by check_response for an actual HTTP status before
    // a completion stream starts. Provider events and network errors cannot qualify.
    let diagnostic = err.to_string();
    let Some(body) = diagnostic.strip_prefix("LLM HTTP 400 Bad Request: ") else {
        return false;
    };
    let text = body.to_ascii_lowercase();
    if has_reasoning_effort
        && text.contains("reasoning_effort")
        && (text.contains("responses") || text.contains("conflict"))
    {
        return true;
    }
    // When the request omitted reasoning_effort, require the server to identify
    // that parameter and direct the client to the other protocol explicitly.
    let Ok(parsed) = serde_json::from_str::<Value>(body) else {
        return false;
    };
    let error = &parsed["error"];
    error["type"] == "invalid_request_error"
        && error["param"] == "reasoning_effort"
        && error["message"].as_str().is_some_and(|message| {
            message
                .split(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
                .any(|word| word.eq_ignore_ascii_case("responses"))
        })
}

fn estimated_output_tokens(content: &str, reasoning: &str, tools: &[ToolCall]) -> u64 {
    let tool_chars: usize = tools
        .iter()
        .map(|tool| tool.name.chars().count() + tool.arguments.to_string().chars().count())
        .sum();
    (content.chars().count() + reasoning.chars().count() + tool_chars).div_ceil(3) as u64
}

async fn read_openai_response(
    response: reqwest::Response,
    model: &str,
    api_base: &str,
    estimated_input: usize,
    start: Instant,
    on_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
    on_reasoning_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
) -> Result<LlmCompletion, AttemptError> {
    let format = UsageFormat::OpenAiCompatible;
    let mut usage = ProviderUsage::default();
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut partial_calls: BTreeMap<usize, (String, String, String)> = BTreeMap::new();

    if !is_event_stream(&response) {
        let text = response
            .text()
            .await
            .map_err(|err| AttemptError::transport(err, false))?;
        let parsed: Value =
            serde_json::from_str(&text).context("invalid OpenAI-compatible JSON response")?;
        if let Some(error) = parsed.get("error").filter(|error| !error.is_null()) {
            return Err(AttemptError::provider_error(error, false));
        }
        let choice = &parsed["choices"][0];
        stop_reason(&choice["finish_reason"], false)?;
        let msg = &choice["message"];
        if !msg.is_object() {
            return Err(anyhow!("OpenAI-compatible response has no completion message").into());
        }
        if let Some(value) = msg["reasoning_content"]
            .as_str()
            .filter(|text| !text.is_empty())
        {
            reasoning.push_str(value);
            on_reasoning_delta(value);
        }
        if let Some(value) = msg["content"].as_str().filter(|text| !text.is_empty()) {
            content.push_str(value);
            on_delta(value);
        }
        if let Some(calls) = chat_calls(msg)? {
            for (index, call) in calls.iter().enumerate() {
                partial_calls.insert(
                    index,
                    (
                        call["id"].as_str().unwrap_or_default().into(),
                        call["function"]["name"].as_str().unwrap_or_default().into(),
                        match &call["function"]["arguments"] {
                            Value::String(raw) => raw.clone(),
                            input @ Value::Object(_) => input.to_string(),
                            _ => return Err(anyhow!("工具调用缺少有效参数。 ").into()),
                        },
                    ),
                );
            }
        }
        usage.update(format, &parsed["usage"]);
    } else {
        let mut stream = response.bytes_stream();
        let mut buffer = SseBuffer::default();
        let mut received_output = false;
        let mut completed = false;

        'stream: loop {
            let ended = match stream.next().await {
                Some(chunk) => {
                    let bytes =
                        chunk.map_err(|err| AttemptError::transport(err, received_output))?;
                    buffer.push(&bytes);
                    false
                }
                None => {
                    buffer.finish();
                    true
                }
            };
            while let Some(data) = buffer.next()? {
                let SseData::Json(parsed) = data else {
                    completed = true;
                    break 'stream;
                };
                if let Some(error) = parsed.get("error").filter(|error| !error.is_null()) {
                    return Err(AttemptError::provider_error(error, received_output));
                }
                usage.update(format, &parsed["usage"]);
                let choice = &parsed["choices"][0];
                completed |= stop_reason(&choice["finish_reason"], false)?;
                let delta = &choice["delta"];
                if let Some(value) = delta["reasoning_content"]
                    .as_str()
                    .or_else(|| delta["reasoning"].as_str())
                    .filter(|text| !text.is_empty())
                {
                    received_output = true;
                    reasoning.push_str(value);
                    on_reasoning_delta(value);
                }
                if let Some(value) = delta["content"].as_str().filter(|text| !text.is_empty()) {
                    received_output = true;
                    content.push_str(value);
                    on_delta(value);
                }
                if let Some(calls) = chat_calls(delta)? {
                    for call in calls {
                        let index = completion_guard::stream_index(call, calls.len())?;
                        let entry = partial_calls.entry(index).or_default();
                        for (target, field) in [
                            (&mut entry.0, &call["id"]),
                            (&mut entry.1, &call["function"]["name"]),
                            (&mut entry.2, &call["function"]["arguments"]),
                        ] {
                            if !field.is_null() && !field.is_string() {
                                return Err(anyhow!("工具调用增量格式错误。").into());
                            }
                            if let Some(value) = field.as_str().filter(|text| !text.is_empty()) {
                                received_output = true;
                                target.push_str(value);
                            }
                        }
                    }
                }
            }
            if ended {
                break;
            }
        }
        if !completed {
            return Err(AttemptError::incomplete_stream(received_output));
        }
    }

    let tool_calls = checked_calls(partial_calls.into_values().map(|(id, name, raw)| {
        Ok((id, name, tool_arguments(&raw)?))
    }))?;
    let approximate_output = estimated_output_tokens(&content, &reasoning, &tool_calls);
    let usage = usage.finish(format, model, api_base, estimated_input, approximate_output);
    Ok(LlmCompletion {
        content,
        reasoning: (!reasoning.is_empty()).then_some(reasoning),
        tool_calls,
        usage,
        latency_ms: start.elapsed().as_millis() as u64,
    })
}

/// Anthropic Messages API Provider with native ephemeral Prompt Cache & Extended Thinking support.
pub struct AnthropicProvider {
    client: Client,
    api_base: String,
    api_key: String,
    model: String,
    capabilities: ModelCapabilities,
    history: responses::NativeOutputCache,
}

impl AnthropicProvider {
    pub fn new(
        api_base: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        let api_base = api_base.into().trim_end_matches('/').to_string();
        let model = model.into();
        let capabilities = model_capabilities("anthropic", &api_base, &model);
        Self {
            client: shared_http_client().clone(),
            api_base,
            api_key: api_key.into(),
            model,
            capabilities,
            history: responses::NativeOutputCache::default(),
        }
    }

    pub fn with_capabilities(mut self, mut capabilities: ModelCapabilities) -> Self {
        capabilities.api = ModelApi::AnthropicMessages;
        self.capabilities = capabilities;
        self
    }

    fn push_merged_blocks(messages: &mut Vec<Value>, role: &str, mut new_blocks: Vec<Value>) {
        if new_blocks.is_empty() {
            return;
        }
        if let Some(last) = messages.last_mut() {
            if last["role"].as_str() == Some(role) {
                if let Some(arr) = last["content"].as_array_mut() {
                    arr.append(&mut new_blocks);
                    return;
                } else if let Some(prev_text) = last["content"].as_str().map(|s| s.to_string()) {
                    let mut combined = Vec::with_capacity(1 + new_blocks.len());
                    if !prev_text.is_empty() {
                        combined.push(json!({"type": "text", "text": prev_text}));
                    }
                    combined.append(&mut new_blocks);
                    last["content"] = Value::Array(combined);
                    return;
                }
            }
        }
        messages.push(json!({"role": role, "content": new_blocks}));
    }

    #[cfg(test)]
    fn build_messages(ctx: &CompiledContext) -> Vec<Value> {
        Self::build_messages_with_history(ctx, None)
    }

    fn build_messages_with_history(
        ctx: &CompiledContext,
        history: Option<&responses::NativeOutputCache>,
    ) -> Vec<Value> {
        let mut messages: Vec<Value> = Vec::new();
        for (index, m) in ctx.messages.iter().enumerate() {
            match m.role {
                Role::User => {
                    if m.images.is_empty() {
                        // Merge consecutive user turns (e.g. Layer 1 working set + user prompt)
                        // so Anthropic's strict alternating role constraint is always satisfied.
                        let block = json!({"type": "text", "text": m.content});
                        if messages.last().and_then(|last| last["role"].as_str()) == Some("user") {
                            Self::push_merged_blocks(&mut messages, "user", vec![block]);
                        } else {
                            messages.push(json!({"role": "user", "content": m.content}));
                        }
                    } else {
                        let mut blocks = Vec::with_capacity(m.images.len() + 1);
                        for img in &m.images {
                            blocks.push(json!({
                                "type": "image",
                                "source": {
                                    "type": "base64",
                                    "media_type": img.mime_type,
                                    "data": img.data_base64,
                                }
                            }));
                        }
                        if !m.content.is_empty() {
                            blocks.push(json!({
                                "type": "text",
                                "text": m.content,
                            }));
                        }
                        Self::push_merged_blocks(&mut messages, "user", blocks);
                    }
                }
                Role::Assistant => {
                    if let Some(blocks) = history.and_then(|cache| cache.get(ctx, index, m)) {
                        Self::push_merged_blocks(&mut messages, "assistant", blocks);
                        continue;
                    }
                    let mut blocks = Vec::new();
                    if !m.content.is_empty() {
                        blocks.push(json!({"type": "text", "text": m.content}));
                    }
                    for tc in &m.tool_calls {
                        blocks.push(json!({
                            "type": "tool_use",
                            "id": tc.id,
                            "name": tc.name,
                            "input": tc.arguments,
                        }));
                    }
                    if blocks.is_empty() {
                        blocks.push(json!({"type": "text", "text": ""}));
                    }
                    Self::push_merged_blocks(&mut messages, "assistant", blocks);
                }
                Role::Tool => {
                    let block = json!({
                        "type": "tool_result",
                        "tool_use_id": m.tool_call_id.clone().unwrap_or_default(),
                        "content": m.content,
                    });
                    Self::push_merged_blocks(&mut messages, "user", vec![block]);
                }
                Role::System => {}
            }
        }
        messages
    }
}

#[derive(Default)]
struct AnthropicStreamState {
    content: String,
    reasoning: String,
    /// Block index -> (id, name, partial_json, fallback_input)
    tool_blocks: BTreeMap<usize, (String, String, String, Option<Value>)>,
    usage: ProviderUsage,
    completed: bool,
    has_redacted_thinking: bool,
    native_blocks: BTreeMap<usize, Value>,
}

impl AnthropicStreamState {
    fn received_output(&self) -> bool {
        !self.content.is_empty()
            || !self.reasoning.is_empty()
            || !self.tool_blocks.is_empty()
            || self.has_redacted_thinking
    }

    fn feed_block(
        &mut self,
        index: usize,
        block: &Value,
        on_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
        on_reasoning_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
    ) {
        self.native_blocks.insert(index, block.clone());
        match block["type"].as_str() {
            Some("text") => {
                if let Some(text) = block["text"].as_str().filter(|text| !text.is_empty()) {
                    self.content.push_str(text);
                    on_delta(text);
                }
            }
            Some("thinking") => {
                if let Some(text) = block["thinking"].as_str().filter(|text| !text.is_empty()) {
                    self.reasoning.push_str(text);
                    on_reasoning_delta(text);
                }
            }
            Some("redacted_thinking") => self.has_redacted_thinking = true,
            Some("tool_use") => {
                let id = block["id"].as_str().unwrap_or_default().into();
                let name = block["name"].as_str().unwrap_or_default().into();
                let input = block.get("input").cloned();
                self.tool_blocks
                    .insert(index, (id, name, String::new(), input));
            }
            _ => {}
        }
    }

    fn feed_event(
        &mut self,
        parsed: &Value,
        on_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
        on_reasoning_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
    ) -> Result<(), AttemptError> {
        let format = UsageFormat::Anthropic;
        match parsed["type"].as_str() {
            Some("message_start") => self.usage.update(format, &parsed["message"]["usage"]),
            Some("content_block_start") => self.feed_block(
                parsed["index"].as_u64().unwrap_or(0) as usize,
                &parsed["content_block"],
                on_delta,
                on_reasoning_delta,
            ),
            Some("content_block_delta") => {
                let idx = parsed["index"].as_u64().unwrap_or(0) as usize;
                let delta = &parsed["delta"];
                match delta["type"].as_str() {
                    Some("text_delta") => {
                        if let Some(text) = delta["text"].as_str().filter(|text| !text.is_empty()) {
                            self.content.push_str(text);
                            on_delta(text);
                            self.append_native_delta(idx, "text", text);
                        }
                    }
                    Some("thinking_delta") => {
                        if let Some(text) =
                            delta["thinking"].as_str().filter(|text| !text.is_empty())
                        {
                            self.reasoning.push_str(text);
                            on_reasoning_delta(text);
                            self.append_native_delta(idx, "thinking", text);
                        }
                    }
                    Some("signature_delta") => {
                        if let Some(signature) = delta["signature"].as_str() {
                            self.append_native_delta(idx, "signature", signature);
                        }
                    }
                    Some("input_json_delta") => {
                        let value = delta["partial_json"]
                            .as_str()
                            .context("工具参数增量不是字符串。")?;
                        let entry = self.tool_blocks.get_mut(&idx).context("缺少工具调用起始块。")?;
                        entry.2.push_str(value);
                    }
                    _ => {}
                }
            }
            Some("message_delta") => {
                self.usage.update(format, &parsed["usage"]);
                self.completed |= stop_reason(&parsed["delta"]["stop_reason"], true)?;
            }
            Some("message_stop") => self.completed = true,
            Some("error") => {
                return Err(AttemptError::provider_error(
                    &parsed["error"],
                    self.received_output(),
                ))
            }
            _ => {}
        }
        Ok(())
    }

    fn append_native_delta(&mut self, index: usize, field: &str, value: &str) {
        if let Some(block) = self.native_blocks.get_mut(&index) {
            let mut text = block[field].as_str().unwrap_or_default().to_string();
            text.push_str(value);
            block[field] = json!(text);
        }
    }

    fn native_items(&self) -> Vec<Value> {
        let mut blocks = self.native_blocks.clone();
        for (index, (_, _, partial_json, _)) in &self.tool_blocks {
            if !partial_json.trim().is_empty() {
                let Ok(input) = serde_json::from_str::<Value>(partial_json) else {
                    return Vec::new();
                };
                if let Some(block) = blocks.get_mut(index) {
                    block["input"] = input;
                }
            }
        }
        // A thinking block without its signature cannot be replayed as a native block.
        if blocks
            .values()
            .any(|b| b["type"] == "thinking" && b["signature"].as_str().is_none_or(str::is_empty))
        {
            return Vec::new();
        }
        if blocks.values().any(|b| {
            !matches!(
                b["type"].as_str(),
                Some("text" | "thinking" | "redacted_thinking" | "tool_use")
            )
        }) {
            return Vec::new();
        }
        blocks.into_values().collect()
    }

    fn finish(
        self,
        model: &str,
        api_base: &str,
        estimated_input: usize,
        latency_ms: u64,
    ) -> Result<LlmCompletion> {
        let tool_calls = checked_calls(self.tool_blocks.into_values().map(
            |(id, name, raw, input)| {
                let arguments = if raw.is_empty() {
                    input.context("工具调用缺少 input。")?
                } else {
                    tool_arguments(&raw)?
                };
                Ok((id, name, arguments))
            },
        ))?;
        let approximate_output =
            estimated_output_tokens(&self.content, &self.reasoning, &tool_calls);

        Ok(LlmCompletion {
            content: self.content,
            reasoning: (!self.reasoning.is_empty()).then_some(self.reasoning),
            tool_calls,
            usage: self.usage.finish(
                UsageFormat::Anthropic,
                model,
                api_base,
                estimated_input,
                approximate_output,
            ),
            latency_ms,
        })
    }
}

#[async_trait]
impl LlmProvider for AnthropicProvider {
    fn provider_name(&self) -> &str {
        "anthropic"
    }

    fn model_name(&self) -> &str {
        &self.model
    }

    fn capabilities(&self) -> ModelCapabilities {
        self.capabilities.clone()
    }

    async fn complete(
        &self,
        ctx: &CompiledContext,
        tools: &[ToolSpec],
        opts: &CompletionOptions,
        on_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
        on_reasoning_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
    ) -> Result<LlmCompletion> {
        self.capabilities.validate_input(ctx, tools)?;
        let start = Instant::now();
        let url = if self.api_base.ends_with("/v1") {
            format!("{}/messages", self.api_base)
        } else {
            format!("{}/v1/messages", self.api_base)
        };

        let messages = Self::build_messages_with_history(ctx, Some(&self.history));

        let tool_defs: Vec<Value> = tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "input_schema": t.input_schema,
                })
            })
            .collect();

        let effort = clamp_reasoning_effort(
            opts.reasoning_effort,
            self.capabilities
                .reasoning_levels
                .as_deref()
                .unwrap_or_default(),
        );
        let (mut max_tokens, mut thinking_cfg) = match effort {
            None | Some(ReasoningEffort::Off) => (4096u64, None),
            Some(ReasoningEffort::Low) => (
                6144u64,
                Some(json!({"type": "enabled", "budget_tokens": 2048})),
            ),
            Some(ReasoningEffort::Medium) => (
                12288u64,
                Some(json!({"type": "enabled", "budget_tokens": 6144})),
            ),
            Some(ReasoningEffort::High) => (
                20480u64,
                Some(json!({"type": "enabled", "budget_tokens": 14336})),
            ),
            Some(ReasoningEffort::XHigh) => (
                32768u64,
                Some(json!({"type": "enabled", "budget_tokens": 24576})),
            ),
            Some(ReasoningEffort::Max) => (
                40960u64,
                Some(json!({"type": "enabled", "budget_tokens": 32768})),
            ),
        };
        if let Some(limit) = self.capabilities.output_limit(ctx.estimated_tokens) {
            max_tokens = limit.max(1);
            if let Some(thinking) = &mut thinking_cfg {
                let budget = thinking["budget_tokens"]
                    .as_u64()
                    .unwrap_or(0)
                    .min(max_tokens.saturating_sub(1));
                if budget < 1024 {
                    thinking_cfg = None;
                } else {
                    thinking["budget_tokens"] = json!(budget);
                }
            }
        }

        let mut body = json!({
            "model": self.model,
            "max_tokens": max_tokens,
            "stream": true,
            "system": [{
                "type": "text",
                "text": ctx.immutable_prefix,
                "cache_control": {"type": "ephemeral"},
            }],
            "messages": messages,
        });
        if !tool_defs.is_empty() {
            body["tools"] = json!(tool_defs);
            if self.capabilities.parallel_tools == Some(false) {
                body["tool_choice"] = json!({"type":"auto","disable_parallel_tool_use":true});
            }
        }
        if self.capabilities.adaptive_thinking == Some(true) {
            if let Some(effort) = effort.filter(|level| *level != ReasoningEffort::Off) {
                body["thinking"] = json!({"type":"adaptive"});
                body["output_config"] = json!({"effort":reasoning_wire_str(effort)});
            } else if self.capabilities.reasoning_fixed_on == Some(true) {
                body["thinking"] = json!({"type":"adaptive"});
            } else if effort == Some(ReasoningEffort::Off)
                && self.capabilities.reasoning_fixed_on == Some(false)
            {
                body["thinking"] = json!({"type":"disabled"});
            }
        } else if let Some(t) = thinking_cfg {
            body["thinking"] = t;
        }

        let mut retry = Retry::new();
        loop {
            let request = self
                .client
                .post(&url)
                .header("x-api-key", &self.api_key)
                .header("anthropic-version", "2023-06-01")
                .json(&body);
            let attempt = async {
                let response = send_request(request).await?;
                read_anthropic_response(
                    response,
                    &self.model,
                    &self.api_base,
                    ctx.estimated_tokens,
                    start,
                    on_delta,
                    on_reasoning_delta,
                )
                .await
            };
            if let Some((mut completion, items)) = retry.attempt(attempt).await? {
                // Failed requests have no reliable usage receipt.
                completion.usage.estimated |= retry.retried();
                self.history.record(ctx, &completion, items);
                return Ok(completion);
            }
        }
    }
}

async fn read_anthropic_response(
    response: reqwest::Response,
    model: &str,
    api_base: &str,
    estimated_input: usize,
    start: Instant,
    on_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
    on_reasoning_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
) -> Result<(LlmCompletion, Vec<Value>), AttemptError> {
    let mut state = AnthropicStreamState::default();
    if !is_event_stream(&response) {
        let text = response
            .text()
            .await
            .map_err(|err| AttemptError::transport(err, false))?;
        let parsed: Value =
            serde_json::from_str(&text).context("invalid Anthropic JSON response")?;
        if let Some(error) = parsed.get("error").filter(|error| !error.is_null()) {
            return Err(AttemptError::provider_error(error, false));
        }
        stop_reason(&parsed["stop_reason"], true)?;
        let blocks = parsed["content"]
            .as_array()
            .ok_or_else(|| anyhow!("Anthropic response has no content blocks"))?;
        for (index, block) in blocks.iter().enumerate() {
            state.feed_block(index, block, on_delta, on_reasoning_delta);
        }
        state.usage.update(UsageFormat::Anthropic, &parsed["usage"]);
    } else {
        let mut stream = response.bytes_stream();
        let mut buffer = SseBuffer::default();
        'stream: loop {
            let ended = match stream.next().await {
                Some(chunk) => {
                    let bytes = chunk
                        .map_err(|err| AttemptError::transport(err, state.received_output()))?;
                    buffer.push(&bytes);
                    false
                }
                None => {
                    buffer.finish();
                    true
                }
            };
            while let Some(data) = buffer.next()? {
                let SseData::Json(parsed) = data else {
                    break 'stream;
                };
                state.feed_event(&parsed, on_delta, on_reasoning_delta)?;
                if parsed["type"].as_str() == Some("message_stop") {
                    break 'stream;
                }
            }
            if ended {
                break;
            }
        }
        if !state.completed {
            return Err(AttemptError::incomplete_stream(state.received_output()));
        }
    }

    let native_items = state.native_items();
    Ok((
        state.finish(
            model,
            api_base,
            estimated_input,
            start.elapsed().as_millis() as u64,
        )?,
        native_items,
    ))
}

/// Deterministic mock LLM provider for offline verification and unit tests.
pub struct MockProvider {
    model: String,
}

impl MockProvider {
    pub fn new(model: impl Into<String>) -> Self {
        Self {
            model: model.into(),
        }
    }

    fn last_user_prompt(messages: &[Message]) -> String {
        messages
            .iter()
            .rev()
            .find(|m| m.role == Role::User && !m.content.starts_with("<lizi_working_set>"))
            .map(|m| m.content.clone())
            .unwrap_or_default()
    }
}

#[async_trait]
impl LlmProvider for MockProvider {
    fn provider_name(&self) -> &str {
        "mock"
    }

    fn model_name(&self) -> &str {
        &self.model
    }

    async fn complete(
        &self,
        ctx: &CompiledContext,
        _tools: &[ToolSpec],
        opts: &CompletionOptions,
        on_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
        on_reasoning_delta: &mut (dyn for<'a> FnMut(&'a str) + Send),
    ) -> Result<LlmCompletion> {
        let start = Instant::now();
        let prompt = Self::last_user_prompt(&ctx.messages);
        let lower = prompt.to_lowercase();
        let recent = ctx
            .messages
            .iter()
            .rev()
            .take_while(|m| m.role != Role::User);
        let tool_turns = recent.clone().filter(|m| m.role == Role::Tool).count();
        let patch_applied = recent.filter(|m| m.role == Role::Tool).any(|m| {
            m.tool_name.as_deref() == Some("apply_patch") && m.content.starts_with("Patched '")
        });

        let reasoning = if opts.reasoning_effort != ReasoningEffort::Off {
            let r = format!(
                "[思考强度: {:?}] 分析请求“{}”，检查是否需要调用工具并规划最小变更步骤。",
                opts.reasoning_effort, prompt
            );
            on_reasoning_delta(&r);
            Some(r)
        } else {
            None
        };

        let (content, tool_calls) = if lower.contains("fix") && lower.contains("bug.txt") {
            if tool_turns == 0 {
                (
                    "Inspecting bug.txt first to locate the defect.".to_string(),
                    vec![ToolCall {
                        id: new_id("call"),
                        name: "read_file".into(),
                        arguments: json!({"path": "bug.txt", "start_line": 1, "end_line": 50}),
                    }],
                )
            } else if tool_turns == 1 {
                (
                    "Found the typo 'BROKEN'. Applying surgical patch to fix it.".to_string(),
                    vec![ToolCall {
                        id: new_id("call"),
                        name: "apply_patch".into(),
                        arguments: json!({
                            "path": "bug.txt",
                            "target": "STATUS=BROKEN",
                            "replacement": "STATUS=FIXED"
                        }),
                    }],
                )
            } else {
                (
                    if patch_applied {
                        "Updated bug.txt to STATUS=FIXED. See the verification result below.".into()
                    } else {
                        "Could not apply STATUS=FIXED to bug.txt. Check the tool result.".into()
                    },
                    vec![],
                )
            }
        } else if lower.contains("create") && lower.contains("hello.txt") {
            if tool_turns == 0 {
                (
                    "Creating hello.txt with the requested greeting.".to_string(),
                    vec![ToolCall {
                        id: new_id("call"),
                        name: "apply_patch".into(),
                        arguments: json!({
                            "path": "hello.txt",
                            "full_content": "Hello from Lizi Harness!\n"
                        }),
                    }],
                )
            } else {
                (
                    if patch_applied {
                        "Created hello.txt.".into()
                    } else {
                        "Could not create hello.txt. Check the tool result.".into()
                    },
                    vec![],
                )
            }
        } else if lower.contains("search") || lower.contains("find") {
            if tool_turns == 0 {
                (
                    "Searching workspace files for matches.".to_string(),
                    vec![ToolCall {
                        id: new_id("call"),
                        name: "search_files".into(),
                        arguments: json!({"query": "LIZI_TOKEN"}),
                    }],
                )
            } else {
                let last_tool = ctx
                    .messages
                    .iter()
                    .rev()
                    .find(|m| m.role == Role::Tool)
                    .map(|m| m.content.clone())
                    .unwrap_or_default();
                (
                    format!(
                        "Search completed. Observed results:\n```\n{}\n```",
                        last_tool
                    ),
                    vec![],
                )
            }
        } else {
            (
                format!(
                    "当前处于「离线体验模式」（尚未连接真实大模型），收到了你的消息：“{}”。\n\n要接入真实大模型，请点击左下角 **设置 → 模型管理**，或直接点击输入框右下角的 **离线体验** 选择「管理模型」，选好平台并填入密钥保存即可。",
                    prompt
                ),
                vec![],
            )
        };

        if !content.is_empty() {
            on_delta(&content);
        }

        let input_tokens = ctx.estimated_tokens as u64;
        let cache_read_tokens = if tool_turns > 0 {
            (input_tokens * 65) / 100
        } else {
            0
        };
        let cache_write_tokens = if tool_turns == 0 { input_tokens / 2 } else { 0 };
        let output_tokens = (content.chars().count() as u64 / 3).max(8);

        Ok(LlmCompletion {
            content,
            reasoning,
            tool_calls,
            usage: Usage {
                raw_input_tokens: input_tokens,
                input_tokens: input_tokens
                    .saturating_sub(cache_read_tokens)
                    .saturating_sub(cache_write_tokens),
                output_tokens,
                cache_read_tokens,
                cache_write_tokens,
                estimated_cost_usd: 0.0001,
                price_table_version: Some("mock".into()),
                estimated: true,
            },
            latency_ms: start.elapsed().as_millis() as u64,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lizi_protocol::ImageAttachment;

    #[tokio::test]
    async fn mock_provider_offline_echo_uses_model_management_guidance() {
        let provider = MockProvider::new("mock");
        let mut ctx = sample_multimodal_ctx();
        ctx.messages = vec![Message::user("你好")];
        let mut streamed = String::new();
        let completion = provider
            .complete(
                &ctx,
                &[],
                &CompletionOptions {
                    reasoning_effort: ReasoningEffort::Off,
                },
                &mut |delta| streamed.push_str(delta),
                &mut |_| {},
            )
            .await
            .unwrap();
        assert_eq!(
            completion.content,
            "当前处于「离线体验模式」（尚未连接真实大模型），收到了你的消息：“你好”。\n\n要接入真实大模型，请点击左下角 **设置 → 模型管理**，或直接点击输入框右下角的 **离线体验** 选择「管理模型」，选好平台并填入密钥保存即可。"
        );
        assert_eq!(streamed, completion.content);
        assert!(completion.tool_calls.is_empty());
    }

    fn sample_multimodal_ctx() -> CompiledContext {
        let img1 = ImageAttachment {
            name: "screen.png".into(),
            mime_type: "image/png".into(),
            data_base64: "iVBORw0KGgo=".into(),
        };
        let img2 = ImageAttachment {
            name: "diagram.jpg".into(),
            mime_type: "image/jpeg".into(),
            data_base64: "/9j/4AAQSkZJRg==".into(),
        };
        CompiledContext {
            immutable_prefix: "You are Lizi.".into(),
            prefix_hash: "0123456789abcdef".into(),
            messages: vec![
                Message::user("plain text turn"),
                Message::user_with_images("describe these images", vec![img1, img2]),
            ],
            estimated_tokens: 42,
        }
    }

    #[test]
    fn anthropic_signed_thinking_is_preserved_with_native_tool_arguments() {
        let mut state = AnthropicStreamState::default();
        for event in [
            json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"Inspect fixture"}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"synthetic-signature"}}),
            json!({"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_fixture","name":"read_file","input":{}}}),
            json!({"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":\"fixture.txt\"}"}}),
        ] {
            state.feed_event(&event, &mut |_| {}, &mut |_| {}).unwrap();
        }
        let items = state.native_items();
        assert_eq!(
            items[0],
            json!({"type":"thinking","thinking":"Inspect fixture","signature":"synthetic-signature"})
        );
        assert_eq!(items[1]["input"], json!({"path":"fixture.txt"}));
        let completion = state.finish("fixture", "", 10, 0).unwrap();
        let mut ctx = sample_multimodal_ctx();
        let history = responses::NativeOutputCache::default();
        history.record(&ctx, &completion, items.clone());
        ctx.messages.push(Message::assistant(
            &completion.content,
            completion.tool_calls,
        ));
        ctx.messages.push(Message::tool(
            "toolu_fixture",
            "read_file",
            "synthetic content",
        ));
        let messages = AnthropicProvider::build_messages_with_history(&ctx, Some(&history));
        assert_eq!(messages[1]["content"], Value::Array(items));
    }

    #[test]
    fn openai_build_messages_formats_multimodal_user_turn() {
        let ctx = sample_multimodal_ctx();
        let msgs = OpenAiCompatProvider::build_messages(&ctx);

        // Index 0 = system, 1 = plain user, 2 = multimodal user
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[1]["role"], "user");
        assert_eq!(msgs[1]["content"], "plain text turn");

        assert_eq!(msgs[2]["role"], "user");
        let parts = msgs[2]["content"]
            .as_array()
            .expect("multimodal content should be an array");
        assert_eq!(parts.len(), 3);
        assert_eq!(
            parts[0],
            json!({"type": "text", "text": "describe these images"})
        );
        assert_eq!(
            parts[1],
            json!({
                "type": "image_url",
                "image_url": { "url": "data:image/png;base64,iVBORw0KGgo=" }
            })
        );
        assert_eq!(
            parts[2],
            json!({
                "type": "image_url",
                "image_url": { "url": "data:image/jpeg;base64,/9j/4AAQSkZJRg==" }
            })
        );
    }

    #[test]
    fn anthropic_build_messages_formats_multimodal_user_turn() {
        let ctx = sample_multimodal_ctx();
        let msgs = AnthropicProvider::build_messages(&ctx);

        // Two consecutive user turns in sample_multimodal_ctx must be merged into a single
        // Anthropic user message to satisfy Anthropic's strict alternating role requirement.
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["role"], "user");
        let blocks = msgs[0]["content"]
            .as_array()
            .expect("merged multimodal content should be an array");
        assert_eq!(blocks.len(), 4);
        assert_eq!(
            blocks[0],
            json!({"type": "text", "text": "plain text turn"})
        );
        assert_eq!(
            blocks[1],
            json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": "image/png",
                    "data": "iVBORw0KGgo="
                }
            })
        );
        assert_eq!(
            blocks[2],
            json!({
                "type": "image",
                "source": {
                    "type": "base64",
                    "media_type": "image/jpeg",
                    "data": "/9j/4AAQSkZJRg=="
                }
            })
        );
        assert_eq!(
            blocks[3],
            json!({"type": "text", "text": "describe these images"})
        );
    }

    #[test]
    fn anthropic_build_messages_merges_parallel_tool_results_and_working_set() {
        let ctx = CompiledContext {
            immutable_prefix: "You are Lizi.".into(),
            prefix_hash: "0123456789abcdef".into(),
            messages: vec![
                Message::user("<lizi_working_set>\nRule 1\n</lizi_working_set>"),
                Message::user("Inspect two files"),
                Message::assistant(
                    "Reading both files.",
                    vec![
                        ToolCall {
                            id: "toolu_1".into(),
                            name: "read_file".into(),
                            arguments: json!({"path": "a.rs"}),
                        },
                        ToolCall {
                            id: "toolu_2".into(),
                            name: "read_file".into(),
                            arguments: json!({"path": "b.rs"}),
                        },
                    ],
                ),
                Message::tool("toolu_1", "read_file", "content A"),
                Message::tool("toolu_2", "read_file", "content B"),
                Message::user("[Mid-turn steering]: focus on errors"),
            ],
            estimated_tokens: 100,
        };

        let msgs = AnthropicProvider::build_messages(&ctx);
        // Must strictly alternate: user -> assistant -> user
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[0]["role"], "user");
        assert_eq!(msgs[0]["content"].as_array().unwrap().len(), 2);
        assert_eq!(msgs[1]["role"], "assistant");
        assert_eq!(msgs[1]["content"].as_array().unwrap().len(), 3);
        assert_eq!(msgs[2]["role"], "user");
        let last_blocks = msgs[2]["content"].as_array().unwrap();
        assert_eq!(last_blocks.len(), 3);
        assert_eq!(last_blocks[0]["type"], "tool_result");
        assert_eq!(last_blocks[0]["tool_use_id"], "toolu_1");
        assert_eq!(last_blocks[1]["type"], "tool_result");
        assert_eq!(last_blocks[1]["tool_use_id"], "toolu_2");
        assert_eq!(last_blocks[2]["type"], "text");
    }

    #[test]
    fn anthropic_sse_state_parses_thinking_text_tools_and_usage() {
        let mut state = AnthropicStreamState::default();
        let mut streamed_text = String::new();
        let mut streamed_reason = String::new();

        let events = vec![
            json!({
                "type": "message_start",
                "message": {
                    "usage": {
                        "input_tokens": 120,
                        "cache_read_input_tokens": 80,
                        "cache_creation_input_tokens": 20
                    }
                }
            }),
            json!({
                "type": "content_block_start",
                "index": 0,
                "content_block": {"type": "thinking", "thinking": ""}
            }),
            json!({
                "type": "content_block_delta",
                "index": 0,
                "delta": {"type": "thinking_delta", "thinking": "Step 1. "}
            }),
            json!({
                "type": "content_block_start",
                "index": 1,
                "content_block": {"type": "text", "text": ""}
            }),
            json!({
                "type": "content_block_delta",
                "index": 1,
                "delta": {"type": "text_delta", "text": "Hello "}
            }),
            json!({
                "type": "content_block_delta",
                "index": 1,
                "delta": {"type": "text_delta", "text": "Claude!"}
            }),
            json!({
                "type": "content_block_start",
                "index": 2,
                "content_block": {"type": "tool_use", "id": "toolu_abc", "name": "read_file", "input": {}}
            }),
            json!({
                "type": "content_block_delta",
                "index": 2,
                "delta": {"type": "input_json_delta", "partial_json": "{\"path\":"}
            }),
            json!({
                "type": "content_block_delta",
                "index": 2,
                "delta": {"type": "input_json_delta", "partial_json": "\"src/lib.rs\"}"}
            }),
            json!({
                "type": "message_delta",
                "usage": {"output_tokens": 45}
            }),
        ];

        for ev in &events {
            state
                .feed_event(ev, &mut |s| streamed_text.push_str(s), &mut |r| {
                    streamed_reason.push_str(r)
                })
                .unwrap();
        }

        let comp = state.finish("claude-sonnet-4-6", "https://api.anthropic.com", 100, 250).unwrap();
        assert_eq!(streamed_text, "Hello Claude!");
        assert_eq!(streamed_reason, "Step 1. ");
        assert_eq!(comp.content, "Hello Claude!");
        assert_eq!(comp.reasoning.as_deref(), Some("Step 1. "));
        assert_eq!(comp.tool_calls.len(), 1);
        assert_eq!(comp.tool_calls[0].id, "toolu_abc");
        assert_eq!(comp.tool_calls[0].name, "read_file");
        assert_eq!(comp.tool_calls[0].arguments["path"], "src/lib.rs");
        assert_eq!(comp.usage.input_tokens, 120);
        assert_eq!(comp.usage.output_tokens, 45);
        assert_eq!(comp.usage.cache_read_tokens, 80);
        assert_eq!(comp.usage.cache_write_tokens, 20);
    }

    #[test]
    fn reasoning_spec_and_clamp_match_model_capabilities() {
        let ds_flash =
            resolve_reasoning_spec("openai", "https://api.deepseek.com/v1", "deepseek-flash");
        assert_eq!(ds_flash.levels, LEVELS_OLHM);
        assert!(!ds_flash.fixed_on);
        assert_eq!(
            clamp_reasoning_effort(ReasoningEffort::Medium, ds_flash.levels),
            Some(ReasoningEffort::High)
        );
        assert_eq!(
            clamp_reasoning_effort(ReasoningEffort::Max, ds_flash.levels),
            Some(ReasoningEffort::Max)
        );

        let ds_pro =
            resolve_reasoning_spec("openai", "https://api.deepseek.com/v1", "deepseek-v4-pro");
        assert_eq!(ds_pro.levels, LEVELS_OLHM);

        let ds_r1 =
            resolve_reasoning_spec("openai", "https://api.deepseek.com/v1", "deepseek-reasoner");
        assert!(ds_r1.levels.is_empty());
        assert!(ds_r1.fixed_on);

        let gpt4o = resolve_reasoning_spec("openai", "https://api.openai.com/v1", "gpt-4o");
        assert!(gpt4o.levels.is_empty());
        assert!(!gpt4o.fixed_on);

        let o3 = resolve_reasoning_spec("openai", "https://api.openai.com/v1", "o3");
        assert_eq!(o3.levels, LEVELS_LMH);
        assert_eq!(
            clamp_reasoning_effort(ReasoningEffort::Off, o3.levels),
            Some(ReasoningEffort::Low)
        );

        let gpt54 = resolve_reasoning_spec("openai", "https://api.openai.com/v1", "gpt-5.4");
        assert_eq!(gpt54.levels, LEVELS_OLMHX);

        let gpt6 = resolve_reasoning_spec("openai", "https://api.openai.com/v1", "gpt-6");
        assert_eq!(gpt6.levels, LEVELS_OLMHXM);

        let claude35 = resolve_reasoning_spec(
            "anthropic",
            "https://api.anthropic.com",
            "claude-3-5-sonnet-20241022",
        );
        assert!(claude35.levels.is_empty());
        assert!(!claude35.fixed_on);

        let claude4 =
            resolve_reasoning_spec("anthropic", "https://api.anthropic.com", "claude-sonnet-4");
        assert_eq!(claude4.levels, LEVELS_OLMH);

        let claude46 =
            resolve_reasoning_spec("anthropic", "https://api.anthropic.com", "claude-opus-4-6");
        assert_eq!(claude46.levels, LEVELS_OLMHXM);

        let gem_pro = resolve_reasoning_spec(
            "openai",
            "https://generativelanguage.googleapis.com/v1beta/openai",
            "gemini-2.5-pro",
        );
        assert_eq!(gem_pro.levels, LEVELS_LMH);

        let gem_flash = resolve_reasoning_spec(
            "openai",
            "https://generativelanguage.googleapis.com/v1beta/openai",
            "gemini-2.5-flash",
        );
        assert_eq!(gem_flash.levels, LEVELS_OLMH);

        let mut body = json!({});
        apply_openai_reasoning_params(
            &mut body,
            "https://api.deepseek.com/v1",
            "deepseek-flash",
            ReasoningEffort::Off,
        );
        assert_eq!(body["thinking"], json!({"type": "disabled"}));
        assert!(body.get("reasoning_effort").is_none());

        let mut body2 = json!({});
        apply_openai_reasoning_params(
            &mut body2,
            "https://api.deepseek.com/v1",
            "deepseek-flash",
            ReasoningEffort::Max,
        );
        assert_eq!(body2["thinking"], json!({"type": "enabled"}));
        assert_eq!(body2["reasoning_effort"], json!("max"));
    }
}

use super::pricing::{ProviderUsage, UsageFormat};
use super::retry::{check_response, is_event_stream, AttemptError, Retry, SseBuffer, SseData};
use super::{
    clamp_reasoning_effort, estimated_output_tokens, model_capabilities, reasoning_wire_str,
    shared_http_client, CapabilitySource, CompletionOptions, LlmCompletion, LlmProvider, ModelApi,
    ModelCapabilities, OpenAiCompatProvider,
};
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use futures_util::StreamExt;
use lizi_context::CompiledContext;
use lizi_protocol::{Message, Role, ToolCall, ToolSpec};
use reqwest::{Client, RequestBuilder, Response};
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// Native Responses transport. Server-side response storage is disabled; function execution
/// always remains the responsibility of the harness's existing tool policy and runtime.
pub struct OpenAiResponsesProvider {
    client: Client,
    api_base: String,
    api_key: String,
    model: String,
    capabilities: ModelCapabilities,
    declared_off_support: Option<bool>,
    chat_fallback: bool,
    history: NativeOutputCache,
}

impl OpenAiResponsesProvider {
    pub fn new(
        api_base: impl Into<String>,
        api_key: impl Into<String>,
        model: impl Into<String>,
    ) -> Self {
        let api_base = api_base.into().trim_end_matches('/').to_string();
        let model = model.into();
        let capabilities = model_capabilities("openai_responses", &api_base, &model);
        Self {
            client: shared_http_client().clone(),
            api_base,
            api_key: api_key.into(),
            model,
            capabilities,
            declared_off_support: None,
            chat_fallback: false,
            history: NativeOutputCache::default(),
        }
    }

    pub fn with_capabilities(mut self, mut capabilities: ModelCapabilities) -> Self {
        capabilities.api = ModelApi::Responses;
        self.capabilities = capabilities;
        self
    }

    /// The merged Web capabilities may contain inherited reasoning levels even
    /// when only unrelated metadata was declared. Use the actual declaration.
    #[doc(hidden)]
    pub fn with_declared_off_support(mut self, supported: bool) -> Self {
        self.declared_off_support = Some(supported);
        self
    }

    pub(crate) fn with_client(mut self, client: Client) -> Self {
        self.client = client;
        self
    }

    /// Explicit opt-in. Only a clearly unavailable endpoint permits a Chat retry.
    pub fn with_chat_fallback(mut self, enabled: bool) -> Self {
        self.chat_fallback = enabled;
        self
    }

    fn build_body(
        &self,
        ctx: &CompiledContext,
        tools: &[ToolSpec],
        opts: &CompletionOptions,
    ) -> Value {
        let mut input = Vec::new();
        for (index, message) in ctx.messages.iter().enumerate() {
            match message.role {
                Role::System => input.push(json!({"role":"system", "content":message.content})),
                Role::User => {
                    if message.images.is_empty() {
                        input.push(json!({"role":"user", "content":message.content}));
                    } else {
                        let mut parts = vec![json!({"type":"input_text", "text":message.content})];
                        for image in &message.images {
                            parts.push(json!({"type":"input_image", "image_url":format!("data:{};base64,{}", image.mime_type, image.data_base64), "detail":"auto"}));
                        }
                        input.push(json!({"role":"user", "content":parts}));
                    }
                }
                Role::Assistant => {
                    if let Some(items) = self.history.get(ctx, index, message) {
                        input.extend(items);
                        continue;
                    }
                    if !message.content.is_empty() {
                        input.push(json!({"role":"assistant", "content":message.content}));
                    }
                    for call in &message.tool_calls {
                        input.push(json!({"type":"function_call", "call_id":call.id, "name":call.name, "arguments":call.arguments.to_string()}));
                    }
                }
                Role::Tool => input.push(json!({"type":"function_call_output", "call_id":message.tool_call_id.as_deref().unwrap_or_default(), "output":message.content})),
            }
        }
        let mut body = json!({
            "model":self.model, "instructions":ctx.immutable_prefix, "input":input,
            "stream":true, "store":false,
        });
        let levels = self
            .capabilities
            .reasoning_levels
            .as_deref()
            .unwrap_or_default();
        if let Some(effort) = clamp_reasoning_effort(opts.reasoning_effort, levels) {
            let declared_off_support = self.declared_off_support.unwrap_or(
                self.capabilities.provenance == CapabilitySource::ProviderMetadata
                    && levels.contains(&lizi_protocol::ReasoningEffort::Off),
            );
            if effort != lizi_protocol::ReasoningEffort::Off || declared_off_support {
                body["reasoning"] = json!({"effort":reasoning_wire_str(effort)});
                // Encrypted reasoning content is included by default on current native APIs. Also
                // request it explicitly for earlier implementations of the Responses protocol.
                if effort != lizi_protocol::ReasoningEffort::Off {
                    let deepseek = self.model.to_ascii_lowercase().contains("deepseek")
                        || self.api_base.to_ascii_lowercase().contains("deepseek.com");
                    if !deepseek {
                        body["reasoning"]["summary"] = json!("auto");
                        body["include"] = json!(["reasoning.encrypted_content"]);
                    }
                }
            }
        }
        if let Some(limit) = self.capabilities.output_limit(ctx.estimated_tokens) {
            body["max_output_tokens"] = json!(limit);
        }
        if !tools.is_empty() {
            // Do not rewrite user/MCP JSON schemas to satisfy strict structured outputs.
            body["tools"] = json!(tools
                .iter()
                .map(|tool| json!({
                    "type":"function", "name":tool.name, "description":tool.description,
                    "parameters":tool.input_schema, "strict":false,
                }))
                .collect::<Vec<_>>());
            if let Some(parallel) = self.capabilities.parallel_tools {
                body["parallel_tool_calls"] = json!(parallel);
            }
        }
        body
    }
}

#[async_trait]
impl LlmProvider for OpenAiResponsesProvider {
    fn provider_name(&self) -> &str {
        "openai_responses"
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
        if self
            .capabilities
            .output_limit(ctx.estimated_tokens)
            .is_some_and(|limit| limit < 16)
        {
            return Err(anyhow!(
                "Responses API 剩余输出额度少于 16 token，请压缩上下文或调整输出上限。"
            ));
        }
        let body = self.build_body(ctx, tools, opts);
        let start = Instant::now();
        let mut retry = Retry::new();
        loop {
            let request = self
                .client
                .post(format!("{}/responses", self.api_base))
                .bearer_auth(&self.api_key)
                .json(&body);
            let attempt = async {
                let response = send_responses_request(request).await?;
                read_response(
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
            match retry.attempt(attempt).await {
                Ok(Some((mut completion, native_items))) => {
                    completion.usage.estimated |= retry.retried();
                    self.history.record(ctx, &completion, native_items);
                    return Ok(completion);
                }
                Ok(None) => continue,
                Err(error) if self.chat_fallback && error.is::<UnavailableEndpoint>() => {
                    let fallback =
                        OpenAiCompatProvider::new(&self.api_base, &self.api_key, &self.model)
                            .with_capabilities(self.capabilities.clone());
                    return fallback
                        .complete(ctx, tools, opts, on_delta, on_reasoning_delta)
                        .await;
                }
                Err(error) => return Err(error),
            }
        }
    }
}

#[derive(Debug)]
struct UnavailableEndpoint;
impl std::fmt::Display for UnavailableEndpoint {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("服务端不提供 Responses API，请检查地址或选择兼容 Chat Completions 接口。")
    }
}
impl std::error::Error for UnavailableEndpoint {}

async fn send_responses_request(request: RequestBuilder) -> Result<Response, AttemptError> {
    let response = request
        .send()
        .await
        .map_err(|err| AttemptError::transport(err, false))?;
    let status = response.status().as_u16();
    if matches!(status, 405 | 501) {
        return Err(anyhow!(UnavailableEndpoint).into());
    }
    if status == 404 {
        let body = tokio::time::timeout(Duration::from_secs(1), response.text())
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default();
        let parsed: Value = serde_json::from_str(&body).unwrap_or_default();
        let code = parsed["error"]["code"].as_str().unwrap_or_default();
        let message = parsed["error"]["message"]
            .as_str()
            .unwrap_or(&body)
            .to_ascii_lowercase();
        if matches!(
            code,
            "unsupported_endpoint" | "route_not_found" | "endpoint_not_found"
        ) || (code.is_empty()
            && (message.contains("cannot post") || message.contains("unknown endpoint"))
            && message.contains("/responses"))
        {
            return Err(anyhow!(UnavailableEndpoint).into());
        }
        return Err(anyhow!("Responses API HTTP 404：服务端未找到请求的资源或模型。").into());
    }
    check_response(response).await
}

/// Keep native output only when the exact preceding context and assistant tool receipt match.
/// Without protocol changes this cache is process-local and intentionally bounded.
#[derive(Default)]
pub(crate) struct NativeOutputCache {
    entries: Mutex<VecDeque<(u64, String, Vec<Value>)>>,
}

impl NativeOutputCache {
    fn prefix(ctx: &CompiledContext, boundary: usize) -> u64 {
        let mut hasher = DefaultHasher::new();
        ctx.immutable_prefix.hash(&mut hasher);
        serde_json::to_string(&ctx.messages[..boundary])
            .unwrap_or_default()
            .hash(&mut hasher);
        hasher.finish()
    }

    fn signature(message: &Message) -> String {
        serde_json::to_string(message).unwrap_or_default()
    }

    pub(crate) fn record(
        &self,
        ctx: &CompiledContext,
        completion: &LlmCompletion,
        items: Vec<Value>,
    ) {
        if completion.tool_calls.is_empty() {
            return;
        }
        self.record_all(ctx, completion, items);
    }

    pub(crate) fn record_all(
        &self,
        ctx: &CompiledContext,
        completion: &LlmCompletion,
        items: Vec<Value>,
    ) {
        if items.is_empty() {
            return;
        }
        let signature = Self::signature(&Message::assistant(
            &completion.content,
            completion.tool_calls.clone(),
        ));
        if let Ok(mut entries) = self.entries.lock() {
            entries.push_back((Self::prefix(ctx, ctx.messages.len()), signature, items));
            if entries.len() > 32 {
                entries.pop_front();
            }
        }
    }

    pub(crate) fn get(
        &self,
        ctx: &CompiledContext,
        index: usize,
        message: &Message,
    ) -> Option<Vec<Value>> {
        if message.tool_calls.is_empty() {
            return None;
        }
        self.get_any(ctx, index, message)
    }

    pub(crate) fn get_any(
        &self,
        ctx: &CompiledContext,
        index: usize,
        message: &Message,
    ) -> Option<Vec<Value>> {
        let prefix = Self::prefix(ctx, index);
        let signature = Self::signature(message);
        self.entries
            .lock()
            .ok()?
            .iter()
            .rev()
            .find(|(key, receipt, _)| *key == prefix && receipt == &signature)
            .map(|(_, _, items)| items.clone())
    }
}

#[derive(Default)]
struct ResponseStream {
    content: String,
    reasoning: String,
    received_output: bool,
    final_response: Option<Value>,
}

impl ResponseStream {
    fn event(
        &mut self,
        event: Value,
        on_delta: &mut (dyn FnMut(&str) + Send),
        on_reasoning: &mut (dyn FnMut(&str) + Send),
    ) -> Result<(), AttemptError> {
        match event["type"].as_str() {
            Some("response.output_text.delta" | "response.refusal.delta") => {
                if let Some(text) = event["delta"].as_str().filter(|text| !text.is_empty()) {
                    self.content.push_str(text);
                    self.received_output = true;
                    on_delta(text);
                }
            }
            Some("response.reasoning_summary_text.delta" | "response.reasoning_text.delta") => {
                if let Some(text) = event["delta"].as_str().filter(|text| !text.is_empty()) {
                    self.reasoning.push_str(text);
                    self.received_output = true;
                    on_reasoning(text);
                }
            }
            Some(
                "response.output_item.added"
                | "response.output_item.done"
                | "response.function_call_arguments.delta"
                | "response.function_call_arguments.done",
            ) => self.received_output = true,
            Some("response.completed") => self.final_response = Some(event["response"].clone()),
            Some("response.incomplete") => {
                return Err(anyhow!(
                    "Responses API 输出未完整完成：{}",
                    event["response"]["incomplete_details"]["reason"]
                        .as_str()
                        .unwrap_or("unknown reason")
                )
                .into())
            }
            Some("response.failed") => {
                return Err(AttemptError::provider_error(
                    &event["response"]["error"],
                    self.received_output,
                ))
            }
            Some("error") => {
                let error = event.get("error").unwrap_or(&event);
                return Err(AttemptError::provider_error(error, self.received_output));
            }
            _ => {}
        }
        Ok(())
    }
}

fn finish_response(
    response: Value,
    state: &ResponseStream,
    model: &str,
    base: &str,
    estimated_input: usize,
    start: Instant,
    on_delta: &mut (dyn FnMut(&str) + Send),
    on_reasoning: &mut (dyn FnMut(&str) + Send),
) -> Result<(LlmCompletion, Vec<Value>), AttemptError> {
    if let Some(error) = response.get("error").filter(|error| !error.is_null()) {
        return Err(AttemptError::provider_error(error, state.received_output));
    }
    if response["status"].as_str() != Some("completed") {
        return Err(anyhow!(
            "Responses API 未返回已完成的响应 (status: {})。",
            response["status"].as_str().unwrap_or("missing")
        )
        .into());
    }
    let items = response["output"]
        .as_array()
        .ok_or_else(|| anyhow!("Responses API 响应缺少 output 数组。"))?;
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut tool_calls = Vec::new();
    for item in items {
        match item["type"].as_str() {
            Some("message") => {
                if item.get("status").is_some_and(|s| s != "completed") {
                    return Err(anyhow!("Responses API 返回了未完成的消息。").into());
                }
                if let Some(blocks) = item["content"].as_array() {
                    for block in blocks {
                        match block["type"].as_str() {
                            Some("output_text") => {
                                content.push_str(block["text"].as_str().unwrap_or_default())
                            }
                            Some("refusal") => {
                                content.push_str(block["refusal"].as_str().unwrap_or_default())
                            }
                            _ => {}
                        }
                    }
                }
            }
            Some("reasoning") => {
                if let Some(parts) = item["summary"].as_array() {
                    for part in parts {
                        if part["type"].as_str() == Some("summary_text") {
                            reasoning.push_str(part["text"].as_str().unwrap_or_default());
                        }
                    }
                }
                if let Some(parts) = item["content"].as_array() {
                    for part in parts {
                        if part["type"].as_str() == Some("reasoning_text") {
                            reasoning.push_str(part["text"].as_str().unwrap_or_default());
                        }
                    }
                }
            }
            Some("function_call") => {
                let id = item["call_id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| anyhow!("Responses API 函数调用缺少 call_id。"))?;
                let name = item["name"]
                    .as_str()
                    .filter(|name| !name.is_empty())
                    .ok_or_else(|| anyhow!("Responses API 函数调用缺少 name。"))?;
                let args = item["arguments"]
                    .as_str()
                    .ok_or_else(|| anyhow!("Responses API 函数调用缺少 arguments。"))?;
                let arguments: Value =
                    serde_json::from_str(args).context("Responses API 函数参数不是有效 JSON")?;
                if !arguments.is_object() || tool_calls.iter().any(|call: &ToolCall| call.id == id)
                {
                    return Err(anyhow!("Responses API 函数参数格式错误或 call_id 重复。").into());
                }
                if item["status"]
                    .as_str()
                    .is_some_and(|status| status != "completed")
                {
                    return Err(anyhow!("Responses API 返回了未完成的函数调用。").into());
                }
                tool_calls.push(ToolCall {
                    id: id.into(),
                    name: name.into(),
                    arguments,
                });
            }
            _ => {
                return Err(
                    anyhow!("Responses API 返回了当前适配器不支持的输出项，已停止该回合。").into(),
                )
            }
        }
    }
    let text_suffix = content
        .strip_prefix(state.content.as_str())
        .ok_or_else(|| anyhow!("Responses API 最终文本与流式文本不一致。"))?;
    let reasoning_suffix = reasoning
        .strip_prefix(state.reasoning.as_str())
        .ok_or_else(|| anyhow!("Responses API 最终推理摘要与流式摘要不一致。"))?;
    if !text_suffix.is_empty() {
        on_delta(text_suffix);
    }
    if !reasoning_suffix.is_empty() {
        on_reasoning(reasoning_suffix);
    }
    let mut usage = ProviderUsage::default();
    let format = UsageFormat::OpenAiResponses;
    usage.update(format, &response["usage"]);
    let usage = usage.finish(
        format,
        model,
        base,
        estimated_input,
        estimated_output_tokens(&content, &reasoning, &tool_calls),
    );
    Ok((
        LlmCompletion {
            content,
            reasoning: (!reasoning.is_empty()).then_some(reasoning),
            tool_calls,
            usage,
            latency_ms: start.elapsed().as_millis() as u64,
        },
        items.clone(),
    ))
}

async fn read_response(
    response: Response,
    model: &str,
    base: &str,
    estimated_input: usize,
    start: Instant,
    on_delta: &mut (dyn FnMut(&str) + Send),
    on_reasoning: &mut (dyn FnMut(&str) + Send),
) -> Result<(LlmCompletion, Vec<Value>), AttemptError> {
    let mut state = ResponseStream::default();
    let result = if !is_event_stream(&response) {
        let text = response
            .text()
            .await
            .map_err(|err| AttemptError::transport(err, false))?;
        serde_json::from_str(&text).context("invalid Responses API JSON")?
    } else {
        let mut stream = response.bytes_stream();
        let mut buffer = SseBuffer::default();
        'stream: loop {
            let ended = match stream.next().await {
                Some(chunk) => {
                    buffer.push(
                        &chunk
                            .map_err(|err| AttemptError::transport(err, state.received_output))?,
                    );
                    false
                }
                None => {
                    buffer.finish();
                    true
                }
            };
            while let Some(event) = buffer.next()? {
                match event {
                    SseData::Json(event) => state.event(event, on_delta, on_reasoning)?,
                    SseData::Done => break 'stream,
                }
                if state.final_response.is_some() {
                    break 'stream;
                }
            }
            if ended {
                break;
            }
        }
        state
            .final_response
            .take()
            .ok_or_else(|| AttemptError::incomplete_stream(state.received_output))?
    };
    finish_response(
        result,
        &state,
        model,
        base,
        estimated_input,
        start,
        on_delta,
        on_reasoning,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use lizi_protocol::{ImageAttachment, ReasoningEffort};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    fn context() -> CompiledContext {
        CompiledContext {
            immutable_prefix: "fixture instructions".into(),
            prefix_hash: "fixture".into(),
            messages: vec![Message::user("Read this file")],
            estimated_tokens: 80,
        }
    }

    fn tool() -> ToolSpec {
        ToolSpec {
            name: "read_file".into(),
            description: "read locally".into(),
            input_schema: json!({"type":"object","properties":{"path":{"type":"string"}},"required":["path"]}),
        }
    }

    fn reasoning_item() -> Value {
        json!({"type":"reasoning","id":"rs_1","summary":[{"type":"summary_text","text":"Inspect fixture"}],"encrypted_content":"synthetic-opaque-token"})
    }

    fn call_item(id: &str, file: &str) -> Value {
        json!({"type":"function_call","id":format!("fc_{id}"),"call_id":id,"name":"read_file","arguments":json!({"path":file}).to_string(),"status":"completed"})
    }

    fn result(items: Vec<Value>) -> Value {
        json!({"status":"completed","output":items,"usage":{"input_tokens":500,"output_tokens":99,"input_tokens_details":{"cached_tokens":200},"output_tokens_details":{"reasoning_tokens":20}}})
    }

    fn message(text: &str) -> Value {
        json!({"type":"message","id":"msg_1","role":"assistant","status":"completed","content":[{"type":"output_text","text":text,"annotations":[]}]})
    }

    fn reply(status: &str, mime: &str, body: &str) -> String {
        format!("HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
    }

    async fn fixture(
        replies: Vec<String>,
    ) -> (String, tokio::task::JoinHandle<Vec<(String, Value)>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = format!("http://{}/v1", listener.local_addr().unwrap());
        let task = tokio::spawn(async move {
            let mut requests = Vec::new();
            for reply in replies {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut bytes = Vec::new();
                let mut buffer = [0; 4096];
                loop {
                    let count = stream.read(&mut buffer).await.unwrap();
                    assert_ne!(count, 0);
                    bytes.extend_from_slice(&buffer[..count]);
                    if let Some(index) = bytes.windows(4).position(|window| window == b"\r\n\r\n") {
                        let headers = std::str::from_utf8(&bytes[..index]).unwrap();
                        let body_length = headers
                            .lines()
                            .filter_map(|line| line.split_once(':'))
                            .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                            .and_then(|(_, value)| value.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        if bytes.len() >= index + 4 + body_length {
                            assert!(headers
                                .to_ascii_lowercase()
                                .contains("authorization: bearer synthetic-placeholder"));
                            requests.push((
                                headers.lines().next().unwrap().to_string(),
                                serde_json::from_slice(&bytes[index + 4..index + 4 + body_length])
                                    .unwrap(),
                            ));
                            break;
                        }
                    }
                }
                stream.write_all(reply.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
            }
            requests
        });
        (address, task)
    }

    #[tokio::test]
    async fn native_roundtrip_replays_encrypted_reasoning_and_parallel_function_outputs() {
        let call_a = call_item("call_a", "a.txt");
        let call_b = call_item("call_b", "b.txt");
        let final_response = result(vec![reasoning_item(), call_a.clone(), call_b.clone()]);
        let sse = [
            json!({"type":"response.reasoning_summary_text.delta","delta":"Inspect fixture"}),
            json!({"type":"response.output_item.added","item":call_a}),
            json!({"type":"response.function_call_arguments.delta","delta":"{\"path\":"}),
            json!({"type":"response.completed","response":final_response}),
        ]
        .into_iter()
        .map(|value| format!("data: {value}\n\n"))
        .collect::<String>();
        let (base, task) = fixture(vec![
            reply("200 OK", "text/event-stream", &sse),
            reply(
                "200 OK",
                "application/json",
                &result(vec![message("All done")]).to_string(),
            ),
        ])
        .await;
        let caps = ModelCapabilities {
            context_window: Some(5000),
            max_output_tokens: Some(3000),
            parallel_tools: Some(true),
            reasoning_levels: Some(vec![ReasoningEffort::Max]),
            vision: Some(true),
            ..Default::default()
        };
        let mut provider = OpenAiResponsesProvider::new(base, "synthetic-placeholder", "fixture")
            .with_capabilities(caps);
        provider.client = Client::builder().no_proxy().build().unwrap();
        let mut ctx = context();
        ctx.messages[0].images.push(ImageAttachment {
            name: "fixture.png".into(),
            mime_type: "image/png".into(),
            data_base64: "iVBORw0KGgo=".into(),
        });
        let tools = [tool()];
        let opts = CompletionOptions {
            reasoning_effort: ReasoningEffort::Max,
        };
        let mut streamed_reasoning = String::new();
        let first = provider
            .complete(&ctx, &tools, &opts, &mut |_| {}, &mut |s| {
                streamed_reasoning.push_str(s)
            })
            .await
            .unwrap();
        assert_eq!(first.tool_calls.len(), 2);
        assert_eq!(first.tool_calls[0].id, "call_a");
        assert_eq!(first.usage.raw_input_tokens, 500);
        assert_eq!(first.usage.input_tokens, 300);
        assert_eq!(first.usage.cache_read_tokens, 200);
        assert_eq!(first.usage.output_tokens, 99);
        assert_eq!(streamed_reasoning, "Inspect fixture");
        ctx.messages
            .push(Message::assistant(&first.content, first.tool_calls));
        ctx.messages.push(Message::tool("call_a", "read_file", "A"));
        ctx.messages.push(Message::tool("call_b", "read_file", "B"));
        let mut streamed_text = String::new();
        let second = provider
            .complete(
                &ctx,
                &tools,
                &opts,
                &mut |s| streamed_text.push_str(s),
                &mut |_| {},
            )
            .await
            .unwrap();
        assert_eq!(second.content, "All done");
        assert_eq!(streamed_text, "All done");
        let requests = task.await.unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests
            .iter()
            .all(|(path, _)| path == "POST /v1/responses HTTP/1.1"));
        assert_eq!(requests[0].1["store"], false);
        assert_eq!(requests[0].1["reasoning"]["effort"], "max");
        assert_eq!(requests[0].1["max_output_tokens"], 3000);
        assert_eq!(requests[0].1["parallel_tool_calls"], true);
        assert_eq!(
            requests[0].1["input"][0]["content"][1]["type"],
            "input_image"
        );
        assert_eq!(requests[1].1["input"][1], reasoning_item());
        assert_eq!(requests[1].1["input"][2], call_a);
        assert_eq!(requests[1].1["input"][3], call_b);
        assert_eq!(requests[1].1["input"][4]["call_id"], "call_a");
        assert_eq!(requests[1].1["input"][5]["call_id"], "call_b");
    }

    #[tokio::test]
    async fn explicit_fallback_only_for_unavailable_endpoint() {
        let (base, task) = fixture(vec![
            reply("405 Method Not Allowed", "text/plain", ""),
            reply(
                "200 OK",
                "application/json",
                "{\"choices\":[{\"message\":{\"content\":\"Chat fixture\"}}]}",
            ),
        ])
        .await;
        let provider = OpenAiResponsesProvider::new(base, "synthetic-placeholder", "fixture")
            .with_chat_fallback(true);
        let completion = provider
            .complete(
                &context(),
                &[],
                &CompletionOptions::default(),
                &mut |_| {},
                &mut |_| {},
            )
            .await
            .unwrap();
        assert_eq!(completion.content, "Chat fixture");
        let requests = task.await.unwrap();
        assert_eq!(requests[1].0, "POST /v1/chat/completions HTTP/1.1");
        let (base, task) = fixture(vec![reply(
            "404 Not Found",
            "application/json",
            "{\"error\":{\"code\":\"model_not_found\"}}",
        )])
        .await;
        let provider = OpenAiResponsesProvider::new(base, "synthetic-placeholder", "fixture")
            .with_chat_fallback(true);
        assert!(provider
            .complete(
                &context(),
                &[],
                &CompletionOptions::default(),
                &mut |_| {},
                &mut |_| {}
            )
            .await
            .is_err());
        assert_eq!(task.await.unwrap().len(), 1);
    }

    #[test]
    fn rejects_incomplete_calls_without_executing_them_and_skips_wrong_history() {
        let mut invalid = call_item("call_a", "a.txt");
        invalid["arguments"] = json!("{");
        assert!(finish_response(
            result(vec![invalid]),
            &ResponseStream::default(),
            "fixture",
            "",
            0,
            Instant::now(),
            &mut |_| {},
            &mut |_| {}
        )
        .is_err());
        let cache = NativeOutputCache::default();
        let ctx = context();
        let (completion, items) = finish_response(
            result(vec![reasoning_item(), call_item("call_a", "a.txt")]),
            &ResponseStream::default(),
            "fixture",
            "",
            0,
            Instant::now(),
            &mut |_| {},
            &mut |_| {},
        )
        .unwrap();
        cache.record(&ctx, &completion, items);
        let assistant = Message::assistant(completion.content, completion.tool_calls);
        let mut extended = ctx.clone();
        extended.messages.push(assistant.clone());
        assert!(cache.get(&extended, 1, &assistant).is_some());
        extended.messages[0].content.push_str(" changed");
        assert!(cache.get(&extended, 1, &assistant).is_none());
    }

    #[test]
    fn web_declaration_controls_only_the_explicit_off_parameter() {
        let ctx = context();
        let tools = [tool()];
        let off = CompletionOptions {
            reasoning_effort: ReasoningEffort::Off,
        };
        let high = CompletionOptions {
            reasoning_effort: ReasoningEffort::High,
        };
        let mut caps = ModelCapabilities {
            reasoning_levels: Some(vec![ReasoningEffort::Off, ReasoningEffort::High]),
            provenance: CapabilitySource::ProviderMetadata,
            context_window: Some(100_000),
            ..Default::default()
        };
        let provider = OpenAiResponsesProvider::new(
            "http://127.0.0.1:9999/v1",
            "synthetic-placeholder",
            "gpt-5",
        )
        .with_capabilities(caps.clone());
        // Non-Web callers keep the pre-existing behaviour.
        assert_eq!(
            provider.build_body(&ctx, &tools, &off)["reasoning"]["effort"],
            "none"
        );
        let inferred = provider.with_declared_off_support(false);
        let body = inferred.build_body(&ctx, &tools, &off);
        assert!(body.get("reasoning").is_none());
        assert!(body.get("include").is_none());
        assert_eq!(body["tools"].as_array().unwrap().len(), 1);
        let body = inferred.build_body(&ctx, &tools, &high);
        assert_eq!(body["reasoning"]["effort"], "high");
        assert_eq!(body["include"], json!(["reasoning.encrypted_content"]));

        // A user override can explicitly declare Off without discovery metadata.
        caps.provenance = CapabilitySource::LegacyCompatibility;
        let declared = inferred
            .with_capabilities(caps.clone())
            .with_declared_off_support(true);
        let body = declared.build_body(&ctx, &tools, &off);
        assert_eq!(body["reasoning"]["effort"], "none");
        assert!(body.get("include").is_none());
        caps.reasoning_levels = Some(vec![ReasoningEffort::High]);
        let fixed = declared.with_capabilities(caps);
        assert_eq!(
            fixed.build_body(&ctx, &tools, &off)["reasoning"]["effort"],
            "high"
        );
    }

    #[tokio::test]
    async fn off_effort_omits_reasoning_unless_declared_by_provider_metadata() {
        let (base, task) = fixture(vec![
            reply(
                "200 OK",
                "application/json",
                "{\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok-off\"}]}]}",
            ),
            reply(
                "200 OK",
                "application/json",
                "{\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"ok-low\"}]}]}",
            ),
        ])
        .await;
        let provider = OpenAiResponsesProvider::new(base, "synthetic-placeholder", "gpt-6.3-astra");
        let off = provider
            .complete(
                &context(),
                &[],
                &CompletionOptions {
                    reasoning_effort: ReasoningEffort::Off,
                },
                &mut |_| {},
                &mut |_| {},
            )
            .await
            .unwrap();
        assert_eq!(off.content, "ok-off");
        let low = provider
            .complete(
                &context(),
                &[],
                &CompletionOptions {
                    reasoning_effort: ReasoningEffort::Low,
                },
                &mut |_| {},
                &mut |_| {},
            )
            .await
            .unwrap();
        assert_eq!(low.content, "ok-low");
        let requests = task.await.unwrap();
        assert_eq!(requests.len(), 2);
        assert!(requests[0].1.get("reasoning").is_none());
        assert_eq!(requests[1].1["reasoning"]["effort"], "low");
    }
}

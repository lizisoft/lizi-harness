use super::{resolve_reasoning_spec, shared_http_client};
use anyhow::{anyhow, Result};
use lizi_context::CompiledContext;
use lizi_protocol::{ReasoningEffort, ToolSpec};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::Duration;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelApi {
    #[default]
    ChatCompletions,
    Responses,
    AnthropicMessages,
    Mock,
}

impl ModelApi {
    pub fn for_provider(provider: &str) -> Self {
        match provider.trim().to_ascii_lowercase().as_str() {
            "openai_responses" | "responses" => Self::Responses,
            "anthropic" | "claude" => Self::AnthropicMessages,
            "mock" => Self::Mock,
            _ => Self::ChatCompletions,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CapabilitySource {
    #[default]
    Unknown,
    LegacyCompatibility,
    ProviderMetadata,
    Mock,
}

/// Optional values distinguish a server declaration from a merely usable API transport.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelCapabilities {
    pub api: ModelApi,
    pub context_window: Option<usize>,
    pub max_output_tokens: Option<u64>,
    pub tools: Option<bool>,
    pub parallel_tools: Option<bool>,
    pub vision: Option<bool>,
    pub reasoning_levels: Option<Vec<ReasoningEffort>>,
    pub reasoning_fixed_on: Option<bool>,
    pub adaptive_thinking: Option<bool>,
    pub output_token_parameter: Option<String>,
    pub provenance: CapabilitySource,
}

impl ModelCapabilities {
    pub fn prompt_budget(&self, fallback: usize) -> usize {
        self.context_window
            .filter(|window| *window > 0)
            .map_or(fallback, |window| {
                // Reserve generation space on the combined OpenAI context window. Anthropic's
                // max_input_tokens is an input limit, so its output budget is independent.
                let reserve = if self.api == ModelApi::AnthropicMessages {
                    0
                } else {
                    self.max_output_tokens
                        .and_then(|n| usize::try_from(n).ok())
                        .unwrap_or(window / 8)
                        .min(window / 4)
                };
                window.saturating_sub(reserve).max(1)
            })
    }

    pub(crate) fn output_limit(&self, input: usize) -> Option<u64> {
        let limit = self.max_output_tokens.filter(|limit| *limit > 0)?;
        if self.api != ModelApi::AnthropicMessages {
            if let Some(window) = self.context_window {
                return Some(limit.min(window.saturating_sub(input).max(1) as u64));
            }
        }
        Some(limit)
    }

    pub(crate) fn validate_input(&self, ctx: &CompiledContext, tools: &[ToolSpec]) -> Result<()> {
        if self.vision == Some(false) && ctx.messages.iter().any(|m| !m.images.is_empty()) {
            return Err(anyhow!(
                "服务商声明该模型不支持图像输入，请选择支持图像的模型。"
            ));
        }
        if self.tools == Some(false) && !tools.is_empty() {
            return Err(anyhow!(
                "服务商声明该模型不支持工具调用，请选择支持工具的模型。"
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteModel {
    pub id: String,
    pub capabilities: ModelCapabilities,
}

/// Legacy reasoning controls are kept for old profiles and explicitly identified as estimates.
pub fn model_capabilities(provider: &str, api_base: &str, model: &str) -> ModelCapabilities {
    let api = ModelApi::for_provider(provider);
    let reasoning = resolve_reasoning_spec(provider, api_base, model);
    if api == ModelApi::Mock {
        return ModelCapabilities {
            api,
            tools: Some(true),
            parallel_tools: Some(true),
            reasoning_levels: Some(reasoning.levels.to_vec()),
            reasoning_fixed_on: Some(false),
            provenance: CapabilitySource::Mock,
            ..Default::default()
        };
    }
    if api == ModelApi::Responses {
        let lower = model.to_ascii_lowercase();
        let tail = lower.rsplit('/').next().unwrap_or(&lower);
        // Native transport has no old profile behavior to preserve. Unknown aliases should
        // work without guessing optional reasoning parameters until metadata or configuration
        // establishes support. Keep known families' existing user effort controls.
        if !["gpt-", "o1", "o3", "o4", "deepseek", "codex"]
            .iter()
            .any(|prefix| tail.starts_with(*prefix))
        {
            return ModelCapabilities {
                api,
                ..Default::default()
            };
        }
    }
    ModelCapabilities {
        api,
        reasoning_levels: Some(reasoning.levels.to_vec()),
        reasoning_fixed_on: Some(reasoning.fixed_on),
        provenance: CapabilitySource::LegacyCompatibility,
        ..Default::default()
    }
}

fn model_url(provider: &str, api_base: &str) -> Result<Url> {
    let base = api_base.trim_end_matches('/');
    let path = if ModelApi::for_provider(provider) == ModelApi::AnthropicMessages
        && !base.ends_with("/v1")
    {
        format!("{base}/v1/models")
    } else {
        format!("{base}/models")
    };
    Url::parse(&path).map_err(|_| anyhow!("模型服务地址无效。"))
}

async fn get_metadata(provider: &str, url: Url, api_key: &str) -> Result<Value> {
    let request = shared_http_client()
        .get(url)
        .timeout(Duration::from_secs(20));
    let request = if ModelApi::for_provider(provider) == ModelApi::AnthropicMessages {
        request
            .header("x-api-key", api_key)
            .header("anthropic-version", "2023-06-01")
    } else {
        request.bearer_auth(api_key)
    };
    let response = request.send().await.map_err(|error| error.without_url())?;
    let status = response.status();
    if !status.is_success() {
        return Err(anyhow!(MetadataHttpError(status)));
    }
    response
        .json()
        .await
        .map_err(|error| error.without_url().into())
}

#[derive(Debug)]
struct MetadataHttpError(reqwest::StatusCode);
impl std::fmt::Display for MetadataHttpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "拉取模型信息失败 (HTTP {})，请检查服务地址、密钥与访问权限。",
            self.0
        )
    }
}
impl std::error::Error for MetadataHttpError {}

pub async fn fetch_remote_model_details(
    provider: &str,
    api_base: &str,
    api_key: &str,
) -> Result<Vec<RemoteModel>> {
    if ModelApi::for_provider(provider) == ModelApi::Mock {
        return Ok(vec![RemoteModel {
            id: "lizi-mock-v1".into(),
            capabilities: model_capabilities(provider, api_base, "lizi-mock-v1"),
        }]);
    }
    let url = model_url(provider, api_base)?;
    let mut result = BTreeMap::new();
    let mut after_id = None::<String>;
    // Anthropic's list API uses cursors. Never follow a server-supplied URL with credentials.
    for _ in 0..100 {
        let mut page_url = url.clone();
        if let Some(cursor) = &after_id {
            page_url.query_pairs_mut().append_pair("after_id", cursor);
        }
        let page = get_metadata(provider, page_url, api_key).await?;
        let models = page["data"]
            .as_array()
            .or_else(|| page["models"].as_array())
            .ok_or_else(|| anyhow!("服务商未返回有效模型列表。"))?;
        for item in models {
            if let Some(entry) = parse_model(ModelApi::for_provider(provider), item) {
                result.insert(entry.id.clone(), entry);
            }
        }
        if ModelApi::for_provider(provider) != ModelApi::AnthropicMessages
            || page["has_more"].as_bool() != Some(true)
        {
            return Ok(result.into_values().collect());
        }
        let next = page["last_id"]
            .as_str()
            .filter(|cursor| !cursor.is_empty() && after_id.as_deref() != Some(*cursor));
        after_id = Some(
            next.ok_or_else(|| anyhow!("模型列表分页缺少有效游标。"))?
                .to_string(),
        );
    }
    Err(anyhow!("模型列表分页数量超出限制。"))
}

pub async fn fetch_remote_model_detail(
    provider: &str,
    api_base: &str,
    api_key: &str,
    model: &str,
) -> Result<RemoteModel> {
    if ModelApi::for_provider(provider) == ModelApi::Mock {
        return Ok(RemoteModel {
            id: model.to_string(),
            capabilities: model_capabilities(provider, api_base, model),
        });
    }
    let mut url = model_url(provider, api_base)?;
    url.path_segments_mut()
        .map_err(|_| anyhow!("模型服务地址无效。"))?
        .push(model);
    let value = match get_metadata(provider, url, api_key).await {
        Ok(value) => value,
        Err(error)
            if error
                .downcast_ref::<MetadataHttpError>()
                .is_some_and(|error| matches!(error.0.as_u16(), 404 | 405 | 501)) =>
        {
            return fetch_remote_model_details(provider, api_base, api_key)
                .await?
                .into_iter()
                .find(|entry| entry.id == model)
                .ok_or_else(|| anyhow!("服务商模型列表没有匹配的模型。"));
        }
        Err(error) => return Err(error),
    };
    parse_model(ModelApi::for_provider(provider), &value)
        .ok_or_else(|| anyhow!("服务商未返回有效模型信息。"))
}

fn flag(value: &Value) -> Option<bool> {
    value.as_bool().or_else(|| value["supported"].as_bool())
}

fn positive(value: &Value) -> Option<u64> {
    value.as_u64().filter(|n| *n > 0)
}

fn effort(value: &str) -> Option<ReasoningEffort> {
    if matches!(value, "none" | "off" | "disabled") {
        Some(ReasoningEffort::Off)
    } else {
        serde_json::from_value(Value::String(value.to_string())).ok()
    }
}

fn parse_model(api: ModelApi, item: &Value) -> Option<RemoteModel> {
    let id = item["id"]
        .as_str()
        .or_else(|| item["name"].as_str())?
        .to_string();
    let c = &item["capabilities"];
    let supported = item["supported_parameters"].as_array();
    let has_parameter =
        |name: &str| supported.map(|params| params.iter().any(|p| p.as_str() == Some(name)));
    let modalities = item["input_modalities"]
        .as_array()
        .or_else(|| item["architecture"]["input_modalities"].as_array());
    let vision = flag(&c["vision"])
        .or_else(|| flag(&c["image_input"]))
        .or_else(|| flag(&item["vision"]))
        .or_else(|| modalities.map(|m| m.iter().any(|v| v.as_str() == Some("image"))));
    let context_window = [
        &item["context_window"],
        &item["context_length"],
        &item["max_input_tokens"],
        &c["context_window"],
    ]
    .into_iter()
    .find_map(positive)
    .and_then(|n| usize::try_from(n).ok());
    let max_output_tokens = [
        &item["max_output_tokens"],
        &item["max_completion_tokens"],
        &item["top_provider"]["max_completion_tokens"],
        &item["max_tokens"],
        &c["max_output_tokens"],
    ]
    .into_iter()
    .find_map(positive);
    let tools = flag(&c["tools"])
        .or_else(|| flag(&c["function_calling"]))
        .or_else(|| flag(&item["tools"]))
        .or_else(|| has_parameter("tools"));
    let parallel_tools = flag(&c["parallel_tools"])
        .or_else(|| flag(&c["parallel_tool_calls"]))
        .or_else(|| flag(&item["parallel_tool_calls"]))
        .or_else(|| has_parameter("parallel_tool_calls").filter(|supported| *supported));

    let mut reasoning_levels = c["reasoning_levels"]
        .as_array()
        .or_else(|| item["reasoning_levels"].as_array())
        .or_else(|| item["effort"]["supported_levels"].as_array())
        .map(|levels| {
            levels
                .iter()
                .filter_map(|level| effort(level.as_str()?))
                .collect::<Vec<_>>()
        });
    if item["owned_by"].as_str() == Some("deepseek")
        && item["effort"]["supported_levels"].is_array()
    {
        // The DeepSeek list schema reports active thinking levels only; its thinking API
        // documents a separate disabled/none mode for these listed models.
        if let Some(levels) = &mut reasoning_levels {
            if !levels.contains(&ReasoningEffort::Off) {
                levels.insert(0, ReasoningEffort::Off);
            }
        }
    }
    if reasoning_levels.is_none() && flag(&c["effort"]).is_some() {
        reasoning_levels = Some(
            ["low", "medium", "high", "xhigh", "max"]
                .into_iter()
                .filter(|level| flag(&c["effort"][level]) == Some(true))
                .filter_map(effort)
                .collect(),
        );
    }
    let adaptive_thinking =
        flag(&c["thinking"]["types"]["adaptive"]).or_else(|| flag(&c["adaptive_thinking"]));
    let disabled = flag(&c["thinking"]["types"]["disabled"]);
    if disabled == Some(true) {
        if let Some(levels) = &mut reasoning_levels {
            if !levels.contains(&ReasoningEffort::Off) {
                levels.insert(0, ReasoningEffort::Off);
            }
        }
    }
    let reasoning_fixed_on = flag(&c["reasoning_fixed_on"]).or_else(|| {
        (flag(&c["thinking"]) == Some(true))
            .then(|| disabled.map(|can_disable| !can_disable))
            .flatten()
    });
    let output_token_parameter = ["max_completion_tokens", "max_tokens"]
        .into_iter()
        .find(|param| has_parameter(param) == Some(true))
        .map(str::to_string);
    let mut capabilities = ModelCapabilities {
        api,
        context_window,
        max_output_tokens,
        tools,
        parallel_tools,
        vision,
        reasoning_levels,
        reasoning_fixed_on,
        adaptive_thinking,
        output_token_parameter,
        ..Default::default()
    };
    if capabilities
        != (ModelCapabilities {
            api,
            ..Default::default()
        })
    {
        capabilities.provenance = CapabilitySource::ProviderMetadata;
    }
    Some(RemoteModel { id, capabilities })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn metadata_does_not_invent_missing_fields_or_infer_from_model_id() {
        let unknown = parse_model(ModelApi::Responses, &json!({"id": "gpt-6.3-astra"})).unwrap();
        assert_eq!(
            unknown.capabilities,
            ModelCapabilities {
                api: ModelApi::Responses,
                ..Default::default()
            }
        );
        let reported = parse_model(ModelApi::AnthropicMessages, &json!({
            "id":"arbitrary-alias", "max_input_tokens": 1_000_000, "max_tokens": 128_000,
            "capabilities": { "image_input": {"supported":false},
                "thinking":{"supported":true,"types":{"adaptive":{"supported":true},"disabled":{"supported":false}}},
                "effort":{"supported":true,"high":{"supported":true},"max":{"supported":true}}}
        })).unwrap().capabilities;
        assert_eq!(reported.provenance, CapabilitySource::ProviderMetadata);
        assert_eq!(reported.context_window, Some(1_000_000));
        assert_eq!(reported.prompt_budget(16_000), 1_000_000);
        assert_eq!(reported.vision, Some(false));
        assert_eq!(reported.tools, None);
        assert_eq!(
            reported.reasoning_levels,
            Some(vec![ReasoningEffort::High, ReasoningEffort::Max])
        );
        assert_eq!(reported.reasoning_fixed_on, Some(true));
        assert_eq!(reported.adaptive_thinking, Some(true));
    }

    #[test]
    fn compatible_metadata_reserves_generation_and_respects_explicit_support() {
        let caps = parse_model(ModelApi::ChatCompletions, &json!({"id":"alias",
            "context_length":100_000,"top_provider":{"max_completion_tokens":20_000},
            "supported_parameters":["tools","reasoning"],"architecture":{"input_modalities":["text","image"]}
        })).unwrap().capabilities;
        assert_eq!(caps.prompt_budget(16_000), 80_000);
        assert_eq!(caps.output_limit(96_000), Some(4_000));
        assert_eq!(caps.tools, Some(true));
        assert_eq!(caps.parallel_tools, None);
        assert_eq!(caps.vision, Some(true));
        let large_output = ModelCapabilities {
            max_output_tokens: Some(100_000),
            ..caps
        };
        assert_eq!(large_output.prompt_budget(16_000), 75_000);
        assert_eq!(large_output.output_limit(10_000), Some(90_000));
    }

    #[test]
    fn deepseek_metadata_exposes_reported_vision_and_native_effort_levels() {
        let entry = parse_model(
            ModelApi::Responses,
            &json!({
                "id":"deepseek-flash", "owned_by":"deepseek", "context_window":1_048_576,
                "max_output_tokens":393_216,"input_modalities":["text","image"],
                "effort":{"supported_levels":["low","high","max"],"default_level":"high"}
            }),
        )
        .unwrap();
        assert_eq!(
            entry.capabilities.reasoning_levels,
            Some(vec![
                ReasoningEffort::Off,
                ReasoningEffort::Low,
                ReasoningEffort::High,
                ReasoningEffort::Max
            ])
        );
        assert_eq!(entry.capabilities.vision, Some(true));
        assert_eq!(entry.capabilities.context_window, Some(1_048_576));
        assert_eq!(entry.capabilities.max_output_tokens, Some(393_216));
    }

    #[tokio::test]
    async fn model_detail_falls_back_to_same_endpoint_list_when_detail_is_unavailable() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/v1", listener.local_addr().unwrap());
        let fixture = tokio::spawn(async move {
            for (expected_path, status, body) in [
                (
                    "GET /v1/models/fixture HTTP/1.1",
                    "405 Method Not Allowed",
                    "",
                ),
                (
                    "GET /v1/models HTTP/1.1",
                    "200 OK",
                    r#"{"data":[{"id":"fixture","context_window":90000,"max_output_tokens":20000}]}"#,
                ),
            ] {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                let mut buffer = [0; 1024];
                while !request.windows(4).any(|bytes| bytes == b"\r\n\r\n") {
                    let count = stream.read(&mut buffer).await.unwrap();
                    assert_ne!(count, 0);
                    request.extend_from_slice(&buffer[..count]);
                }
                let headers = std::str::from_utf8(&request).unwrap();
                assert_eq!(headers.lines().next().unwrap(), expected_path);
                assert!(headers
                    .to_ascii_lowercase()
                    .contains("authorization: bearer synthetic-placeholder"));
                let reply = format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                stream.write_all(reply.as_bytes()).await.unwrap();
                stream.shutdown().await.unwrap();
            }
        });
        let entry = tokio::time::timeout(
            Duration::from_secs(5),
            fetch_remote_model_detail(
                "openai_responses",
                &base,
                "synthetic-placeholder",
                "fixture",
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(entry.capabilities.context_window, Some(90_000));
        assert_eq!(entry.capabilities.max_output_tokens, Some(20_000));
        fixture.await.unwrap();
    }
}

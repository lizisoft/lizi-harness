use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

fn response(status: &str, mime: &str, headers: &str, body: &str) -> String {
    format!(
        "HTTP/1.1 {status}\r\nContent-Type: {mime}\r\nContent-Length: {}\r\n\
         Connection: close\r\n{headers}\r\n{body}",
        body.len(),
    )
}

async fn consume_request(stream: &mut TcpStream) {
    let mut request = Vec::new();
    let mut buffer = [0; 4096];
    loop {
        let count = stream.read(&mut buffer).await.unwrap();
        assert_ne!(count, 0, "client closed before sending a request");
        request.extend_from_slice(&buffer[..count]);
        if let Some(index) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n") {
            let headers = String::from_utf8_lossy(&request[..index]);
            let body_len = headers
                .lines()
                .filter_map(|line| line.split_once(':'))
                .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                .map(|(_, value)| value.trim().parse::<usize>().unwrap())
                .unwrap_or(0);
            if request.len() >= index + 4 + body_len {
                break;
            }
        }
    }
}

async fn serve(responses: Vec<String>) -> (String, Arc<AtomicUsize>, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let count = Arc::new(AtomicUsize::new(0));
    let count_task = count.clone();
    let task = tokio::spawn(async move {
        for response in responses {
            let (mut socket, _) = listener.accept().await.unwrap();
            consume_request(&mut socket).await;
            count_task.fetch_add(1, Ordering::SeqCst);
            socket.write_all(response.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
        }
    });
    (base, count, task)
}

fn fail_503() -> String {
    response(
        "503 Service Unavailable",
        "text/plain",
        "Retry-After: 0\r\n",
        "try again",
    )
}

fn openai_json() -> String {
    response(
        "200 OK",
        "application/json",
        "",
        r#"{
        "choices":[{"message":{"content":"recovered"}}],
        "usage":{"prompt_tokens":1000,"prompt_tokens_details":{"cached_tokens":600},"completion_tokens":100}
    }"#,
    )
}

fn openai_sse(content: &str) -> String {
    response("200 OK", "text/event-stream", "", content)
}

fn anthropic_sse() -> String {
    response("200 OK", "text/event-stream", "", concat!(
        "data: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":120,\"cache_read_input_tokens\":80,\"cache_creation_input_tokens\":20}}}\n\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"recovered\"}}\n\n",
        "data: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":45}}\n\n",
        "data: {\"type\":\"message_stop\"}\n\n",
    ))
}

fn no_proxy_client() -> Client {
    Client::builder().no_proxy().build().unwrap()
}

async fn complete(provider: &dyn LlmProvider, output: &mut String) -> Result<LlmCompletion> {
    let ctx = lizi_context::ContextCompiler::new("offline LLM adapter test", 8_000).compile(&[]);
    let options = CompletionOptions::default();
    tokio::time::timeout(
        Duration::from_secs(6),
        provider.complete(
            &ctx,
            &[],
            &options,
            &mut |text| output.push_str(text),
            &mut |_| {},
        ),
    )
    .await
    .expect("loopback attempt timed out")
}

#[tokio::test]
async fn both_providers_retry_503_before_output() {
    let (base, count, server) = serve(vec![fail_503(), openai_json()]).await;
    let mut provider = OpenAiCompatProvider::new(base, "offline-placeholder", "gpt-6.2-sol");
    provider.client = no_proxy_client();
    let mut output = String::new();
    let completion = complete(&provider, &mut output).await.unwrap();
    assert_eq!(output, "recovered");
    assert_eq!(completion.usage.raw_input_tokens, 1000);
    assert_eq!(completion.usage.cache_hit_ratio(), 0.6);
    assert_eq!(count.load(Ordering::SeqCst), 2);
    server.await.unwrap();

    let (base, count, server) = serve(vec![fail_503(), anthropic_sse()]).await;
    let mut provider = AnthropicProvider::new(base, "offline-placeholder", "claude-sonnet-4-6");
    provider.client = no_proxy_client();
    let mut output = String::new();
    let completion = complete(&provider, &mut output).await.unwrap();
    assert_eq!(output, "recovered");
    assert_eq!(completion.usage.raw_input_tokens, 120);
    assert_eq!(completion.usage.cache_write_tokens, 20);
    assert_eq!(count.load(Ordering::SeqCst), 2);
    server.await.unwrap();
}

#[tokio::test]
async fn openai_retries_truncated_stream_only_before_generating_content() {
    let empty_stream = openai_sse("data: {\"choices\":[{\"delta\":{\"role\":\"assistant\"}}]}\n\n");
    let (base, count, server) = serve(vec![empty_stream, openai_json()]).await;
    let mut provider = OpenAiCompatProvider::new(base, "offline-placeholder", "gpt-6.2-sol");
    provider.client = no_proxy_client();
    let mut output = String::new();
    let completion = complete(&provider, &mut output).await.unwrap();
    assert_eq!(completion.content, "recovered");
    assert_eq!(output, "recovered");
    assert_eq!(count.load(Ordering::SeqCst), 2);
    server.await.unwrap();

    let partial_stream = openai_sse("data: {\"choices\":[{\"delta\":{\"content\":\"prefix\"}}]}\n\n");
    let (base, count, server) = serve(vec![partial_stream, openai_json()]).await;
    let mut provider = OpenAiCompatProvider::new(base, "offline-placeholder", "gpt-6.2-sol");
    provider.client = no_proxy_client();
    let mut output = String::new();
    let error = complete(&provider, &mut output).await.unwrap_err();
    assert!(error.to_string().contains("closed before its completion marker"));
    assert_eq!(output, "prefix");
    assert_eq!(count.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn anthropic_does_not_retry_an_interrupted_tool_call() {
    let partial_stream = response(
        "200 OK",
        "text/event-stream",
        "",
        concat!(
            "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"tool_use\",\"id\":\"tool_1\",\"name\":\"read_file\",\"input\":{}}}\n\n",
            "data: {\"type\":\"error\",\"error\":{\"type\":\"overloaded_error\",\"message\":\"interrupted\"}}\n\n",
        ),
    );
    let (base, count, server) = serve(vec![partial_stream, anthropic_sse()]).await;
    let mut provider = AnthropicProvider::new(base, "offline-placeholder", "claude-sonnet-4-6");
    provider.client = no_proxy_client();
    let error = complete(&provider, &mut String::new()).await.unwrap_err();
    assert!(error.to_string().contains("overloaded_error"));
    assert_eq!(count.load(Ordering::SeqCst), 1);
    server.abort();
}

#[tokio::test]
async fn retry_after_respects_deadline_and_retries_are_capped() {
    let (base, count, server) = serve(vec![
        response(
            "429 Too Many Requests",
            "text/plain",
            "Retry-After: 3600\r\n",
            "rate limited",
        ),
        openai_json(),
    ])
    .await;
    let mut provider = OpenAiCompatProvider::new(base, "offline-placeholder", "gpt-6.2-sol");
    provider.client = no_proxy_client();
    let error = complete(&provider, &mut String::new()).await.unwrap_err();
    assert!(format!("{error:#}").contains("retry delay exceeds"));
    assert_eq!(count.load(Ordering::SeqCst), 1);
    server.abort();

    let (base, count, server) = serve(vec![
        fail_503(),
        fail_503(),
        fail_503(),
        fail_503(),
        openai_json(),
    ])
    .await;
    let mut provider = OpenAiCompatProvider::new(base, "offline-placeholder", "gpt-6.2-sol");
    provider.client = no_proxy_client();
    let error = complete(&provider, &mut String::new()).await.unwrap_err();
    assert!(error.to_string().contains("503"));
    assert_eq!(count.load(Ordering::SeqCst), 4);
    server.abort();
}

#[tokio::test]
async fn model_discovery_does_not_forward_credentials_or_echo_error_bodies() {
    let redirect = response("307 Temporary Redirect", "text/plain", "Location: /other\r\n", "private-test-value");
    let (base, count, task) = serve(vec![redirect, response("200 OK","application/json","",r#"{"data":[]}"#)]).await;
    let err = fetch_remote_models("anthropic", &base, "private-test-value").await.unwrap_err().to_string();
    assert!(err.contains("307") && !err.contains("private-test-value"));
    assert_eq!(count.load(Ordering::SeqCst), 1);
    task.abort();
}

fn reasoning_tool_conflict() -> String {
    response(
        "400 Bad Request",
        "application/json",
        "",
        r#"{"error":{"message":"On this model, function tools conflict with the requested 'reasoning_effort' in Chat Completions. For reasoning across tool turns, check whether /v1/responses supports your model and settings.","type":"invalid_request_error","param":"reasoning_effort","code":null}}"#,
    )
}

#[tokio::test]
async fn chat_completions_upgrades_to_responses_on_reasoning_tool_conflict() {
    assert_reasoning_tool_conflict_upgrades(ReasoningEffort::Low).await;
}

#[tokio::test]
async fn chat_completions_upgrades_when_server_applies_implicit_reasoning() {
    assert_reasoning_tool_conflict_upgrades(ReasoningEffort::Off).await;
}

async fn assert_reasoning_tool_conflict_upgrades(effort: ReasoningEffort) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let paths = Arc::new(tokio::sync::Mutex::new(Vec::<String>::new()));
    let paths_task = paths.clone();
    let task = tokio::spawn(async move {
        let conflict = reasoning_tool_conflict();
        let ok_sse = openai_sse(concat!(
            "event: response.output_text.delta\n",
            "data: {\"type\":\"response.output_text.delta\",\"delta\":\"upgraded\"}\n\n",
            "event: response.completed\n",
            "data: {\"type\":\"response.completed\",\"response\":{\"status\":\"completed\",\"output\":[{\"type\":\"message\",\"role\":\"assistant\",\"status\":\"completed\",\"content\":[{\"type\":\"output_text\",\"text\":\"upgraded\"}]}],\"usage\":{\"input_tokens\":10,\"output_tokens\":2}}}\n\n",
        ));
        for reply in [conflict, ok_sse.clone(), ok_sse] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut buffer = [0; 4096];
            loop {
                let n = socket.read(&mut buffer).await.unwrap();
                assert_ne!(n, 0);
                request.extend_from_slice(&buffer[..n]);
                if let Some(index) = request.windows(4).position(|b| b == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&request[..index]);
                    let first = headers.lines().next().unwrap_or("");
                    let body_len = headers
                        .lines()
                        .filter_map(|line| line.split_once(':'))
                        .find(|(name, _)| name.eq_ignore_ascii_case("content-length"))
                        .map(|(_, value)| value.trim().parse::<usize>().unwrap())
                        .unwrap_or(0);
                    if request.len() >= index + 4 + body_len {
                        let path = first.split_whitespace().nth(1).unwrap_or("").to_string();
                        if path == "/chat/completions" {
                            let body: Value = serde_json::from_slice(
                                &request[index + 4..index + 4 + body_len],
                            ).unwrap();
                            assert_eq!(
                                body.get("reasoning_effort").is_some(),
                                effort != ReasoningEffort::Off
                            );
                            assert!(body["tools"].is_array());
                        }
                        paths_task.lock().await.push(path);
                        break;
                    }
                }
            }
            socket.write_all(reply.as_bytes()).await.unwrap();
            socket.shutdown().await.unwrap();
        }
    });

    let mut provider = OpenAiCompatProvider::new(base, "offline-placeholder", "gpt-6.3-astra");
    provider.client = no_proxy_client();
    let ctx = lizi_context::ContextCompiler::new("upgrade test", 8_000).compile(&[]);
    let tools = [lizi_protocol::ToolSpec {
        name: "noop".into(),
        description: "noop".into(),
        input_schema: json!({"type": "object"}),
    }];
    let opts = CompletionOptions {
        reasoning_effort: effort,
    };
    assert_eq!(provider.negotiated_api(), ModelApi::ChatCompletions);

    let mut out1 = String::new();
    let res1 = provider
        .complete(&ctx, &tools, &opts, &mut |t| out1.push_str(t), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(out1, "upgraded");
    assert_eq!(res1.usage.output_tokens, 2);
    assert!(res1.usage.estimated);
    assert_eq!(provider.negotiated_api(), ModelApi::Responses);

    let mut out2 = String::new();
    provider
        .complete(&ctx, &tools, &opts, &mut |t| out2.push_str(t), &mut |_| {})
        .await
        .unwrap();
    assert_eq!(out2, "upgraded");

    task.await.unwrap();
    assert_eq!(
        *paths.lock().await,
        vec!["/chat/completions", "/responses", "/responses"]
    );
}

#[test]
fn fallback_requires_the_correct_http_status_and_protocol_signal() {
    let structured = json!({"error": {
        "type": "invalid_request_error",
        "param": "reasoning_effort",
        "message": "Use /v1/responses with function calls."
    }});
    let conflict = anyhow!("LLM HTTP 400 Bad Request: {structured}");
    assert!(should_upgrade_to_responses(&conflict, true, false));
    assert!(!should_upgrade_to_responses(&conflict, false, false));
    assert!(!should_upgrade_to_responses(&conflict, false, true));

    for status in [
        "401 Unauthorized",
        "403 Forbidden",
        "429 Too Many Requests",
        "500 Internal Server Error",
    ] {
        let error = anyhow!("LLM HTTP {status}: {structured}");
        assert!(!should_upgrade_to_responses(&error, true, false));
        assert!(!should_upgrade_to_responses(&error, true, true));
    }
    let event_error = anyhow!("LLM provider error (invalid_request_error): 400 {structured}");
    assert!(!should_upgrade_to_responses(&event_error, true, false));
    assert!(!should_upgrade_to_responses(&event_error, true, true));

    for (field, replacement) in [
        ("type", "authentication_error"),
        ("param", "temperature"),
        ("message", "Choose a valid reasoning_effort value."),
        ("message", "Reasoning effort conflicts with tools."),
    ] {
        let mut invalid = structured.clone();
        invalid["error"][field] = json!(replacement);
        let error = anyhow!("LLM HTTP 400 Bad Request: {invalid}");
        assert!(!should_upgrade_to_responses(&error, true, false));
    }
    // Preserve the legacy explicit-parameter rejection shape.
    let legacy = anyhow!("LLM HTTP 400 Bad Request: reasoning_effort conflicts with function tools");
    assert!(should_upgrade_to_responses(&legacy, true, true));
    assert!(!should_upgrade_to_responses(&legacy, true, false));
}

#[tokio::test]
async fn a_failed_responses_fallback_is_not_negotiated() {
    let (base, count, server) = serve(vec![
        reasoning_tool_conflict(),
        response("403 Forbidden", "text/plain", "", "denied"),
        openai_json(),
    ])
    .await;
    let mut provider = OpenAiCompatProvider::new(base, "offline-placeholder", "gpt-6.3-astra");
    provider.client = no_proxy_client();
    let ctx = lizi_context::ContextCompiler::new("offline LLM adapter test", 8_000).compile(&[]);
    let tools = [ToolSpec {
        name: "noop".into(),
        description: "noop".into(),
        input_schema: json!({"type":"object"}),
    }];
    let mut output = String::new();
    let options = CompletionOptions::default();
    let error = tokio::time::timeout(
        Duration::from_secs(6),
        provider.complete(
            &ctx,
            &tools,
            &options,
            &mut |text| output.push_str(text),
            &mut |_| {},
        ),
    )
    .await
    .expect("loopback attempt timed out")
    .unwrap_err();
    let message = error.to_string();
    assert!(message.contains("400") && message.contains("403"));
    assert!(output.is_empty());
    assert_eq!(provider.negotiated_api(), ModelApi::ChatCompletions);
    assert_eq!(count.load(Ordering::SeqCst), 2);

    complete(&provider, &mut output).await.unwrap();
    assert_eq!(output, "recovered");
    assert_eq!(provider.negotiated_api(), ModelApi::ChatCompletions);
    assert_eq!(count.load(Ordering::SeqCst), 3);
    server.await.unwrap();
}

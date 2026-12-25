use crate::{Tool, ToolContext};
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use lizi_protocol::SandboxMode;
use lizi_protocol::ToolSpec;
use lizi_store::McpServerConfig;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::Mutex;

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(30);
const TOOL_CALL_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcRequest {
    pub jsonrpc: String,
    pub id: u64,
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcNotification {
    pub jsonrpc: String,
    pub method: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcError {
    pub code: i64,
    pub message: String,
    #[serde(default)]
    pub data: Option<Value>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JsonRpcResponse {
    pub jsonrpc: String,
    #[serde(default)]
    pub id: Option<Value>,
    #[serde(default)]
    pub result: Option<Value>,
    #[serde(default)]
    pub error: Option<JsonRpcError>,
}

#[derive(Debug, Clone)]
pub struct McpToolInfo {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

struct McpTransport {
    _child: lizi_sandbox::IsolatedStdio,
    stdin: Box<dyn AsyncWrite + Send + Unpin>,
    stdout: BufReader<Box<dyn AsyncRead + Send + Unpin>>,
    next_id: u64,
}

/// Stdio JSON-RPC 2.0 MCP client backed by a child process (`kill_on_drop(true)`).
pub struct McpClient {
    server_name: String,
    transport: Mutex<McpTransport>,
}

impl McpClient {
    /// Spawn the configured MCP server process and complete the MCP initialize handshake.
    pub async fn connect(config: &McpServerConfig) -> Result<Self> {
        Self::connect_in(config, &std::env::current_dir()?, SandboxMode::OsNative).await
    }

    pub async fn connect_in(
        config: &McpServerConfig,
        workspace: &std::path::Path,
        mode: SandboxMode,
    ) -> Result<Self> {
        let mut child =
            lizi_sandbox::launch_stdio(mode, workspace, &config.command, &config.args, &config.env)
                .await
                .with_context(|| format!("无法在当前项目的命令环境中启动扩展 {}", config.name))?;
        let stdin = child.stdin.take().context("扩展输入流不可用")?;
        let stdout = child.stdout.take().context("扩展输出流不可用")?;
        // Drain diagnostics without logging secrets or allowing the stderr pipe to stall RPC.
        if let Some(mut err) = child.stderr.take() {
            tokio::spawn(async move {
                let _ = tokio::io::copy(&mut err, &mut tokio::io::sink()).await;
            });
        }

        let client = Self {
            server_name: config.name.clone(),
            transport: Mutex::new(McpTransport {
                _child: child,
                stdin,
                stdout: BufReader::new(stdout),
                next_id: 1,
            }),
        };

        // 1. Send `initialize` request
        let _init_res = client
            .send_request(
                "initialize",
                Some(json!({
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": {},
                    "clientInfo": {
                        "name": "lizi-harness",
                        "version": env!("CARGO_PKG_VERSION"),
                    }
                })),
                DEFAULT_RPC_TIMEOUT,
            )
            .await
            .with_context(|| format!("MCP '{}' initialize handshake failed", config.name))?;

        // 2. Send `notifications/initialized` notification
        client
            .send_notification("notifications/initialized", None)
            .await
            .with_context(|| {
                format!(
                    "MCP '{}' failed to send notifications/initialized",
                    config.name
                )
            })?;

        Ok(client)
    }

    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    /// Discover all tools advertised by this MCP server via `tools/list`.
    pub async fn list_tools(&self) -> Result<Vec<McpToolInfo>> {
        let result = self
            .send_request("tools/list", Some(json!({})), DEFAULT_RPC_TIMEOUT)
            .await
            .with_context(|| format!("MCP '{}' tools/list failed", self.server_name))?;
        parse_tools_list(&result)
    }

    /// Invoke a remote MCP tool via `tools/call`.
    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<String> {
        let args = if arguments.is_null() {
            json!({})
        } else {
            arguments
        };
        let result = self
            .send_request(
                "tools/call",
                Some(json!({
                    "name": name,
                    "arguments": args,
                })),
                TOOL_CALL_TIMEOUT,
            )
            .await
            .with_context(|| format!("MCP '{}' tools/call '{}' failed", self.server_name, name))?;
        format_call_tool_result(name, &result)
    }

    async fn send_notification(&self, method: &str, params: Option<Value>) -> Result<()> {
        let notif = JsonRpcNotification {
            jsonrpc: "2.0".to_string(),
            method: method.to_string(),
            params,
        };
        let mut line = serde_json::to_string(&notif)?;
        line.push('\n');

        let mut guard = self.transport.lock().await;
        guard.stdin.write_all(line.as_bytes()).await?;
        guard.stdin.flush().await?;
        Ok(())
    }

    async fn send_request(
        &self,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value> {
        let mut guard = self.transport.lock().await;
        let req_id = guard.next_id;
        guard.next_id += 1;

        let req = JsonRpcRequest {
            jsonrpc: "2.0".to_string(),
            id: req_id,
            method: method.to_string(),
            params,
        };
        let mut line = serde_json::to_string(&req)?;
        line.push('\n');

        guard.stdin.write_all(line.as_bytes()).await?;
        guard.stdin.flush().await?;

        let read_fut = async {
            let mut buf = String::new();
            loop {
                buf.clear();
                let n = guard.stdout.read_line(&mut buf).await?;
                if n == 0 {
                    return Err(anyhow!(
                        "MCP server '{}' closed stdout before responding to '{}' (id={})",
                        self.server_name,
                        method,
                        req_id
                    ));
                }
                let trimmed = buf.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(resp) = parse_jsonrpc_response(trimmed) else {
                    // Skip non-JSON diagnostic lines emitted on stdout
                    continue;
                };
                if !response_matches_id(&resp, req_id) {
                    // Ignore server-initiated notifications or unrelated IDs
                    continue;
                }
                return extract_rpc_result(resp);
            }
        };

        tokio::time::timeout(timeout, read_fut).await.map_err(|_| {
            anyhow!(
                "MCP server '{}' timed out after {}s waiting for '{}'",
                self.server_name,
                timeout.as_secs(),
                method
            )
        })?
    }
}

/// Parse a single newline-delimited JSON-RPC 2.0 response line.
pub fn parse_jsonrpc_response(line: &str) -> Result<JsonRpcResponse> {
    let resp: JsonRpcResponse = serde_json::from_str(line)
        .with_context(|| format!("invalid JSON-RPC message: {}", line))?;
    if resp.jsonrpc != "2.0" {
        return Err(anyhow!(
            "unsupported jsonrpc version '{}', expected '2.0'",
            resp.jsonrpc
        ));
    }
    Ok(resp)
}

/// Check whether a parsed JSON-RPC response matches the expected numeric request ID.
pub fn response_matches_id(resp: &JsonRpcResponse, expected_id: u64) -> bool {
    match &resp.id {
        Some(Value::Number(n)) => n.as_u64() == Some(expected_id),
        Some(Value::String(s)) => s.parse::<u64>().ok() == Some(expected_id),
        _ => false,
    }
}

/// Extract the `result` payload from a JSON-RPC 2.0 response or surface its `error`.
pub fn extract_rpc_result(resp: JsonRpcResponse) -> Result<Value> {
    if let Some(err) = resp.error {
        return match err.data {
            Some(data) => Err(anyhow!(
                "JSON-RPC error {}: {} ({})",
                err.code,
                err.message,
                data
            )),
            None => Err(anyhow!("JSON-RPC error {}: {}", err.code, err.message)),
        };
    }
    Ok(resp.result.unwrap_or(Value::Null))
}

/// Parse the `result` object of an MCP `tools/list` response.
pub fn parse_tools_list(result: &Value) -> Result<Vec<McpToolInfo>> {
    let arr = result
        .get("tools")
        .and_then(|v| v.as_array())
        .ok_or_else(|| anyhow!("MCP tools/list result missing 'tools' array"))?;

    let mut tools = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(name) = item.get("name").and_then(|v| v.as_str()) else {
            continue;
        };
        let description = item
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let input_schema = item
            .get("inputSchema")
            .filter(|v| v.is_object())
            .cloned()
            .unwrap_or_else(|| {
                json!({
                    "type": "object",
                    "properties": {}
                })
            });
        tools.push(McpToolInfo {
            name: name.to_string(),
            description,
            input_schema,
        });
    }
    Ok(tools)
}

/// Format an MCP `tools/call` response into plain text for the ToolResult.
pub fn format_call_tool_result(tool_name: &str, result: &Value) -> Result<String> {
    let is_error = result
        .get("isError")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let text = if let Some(blocks) = result.get("content").and_then(|v| v.as_array()) {
        let mut parts = Vec::with_capacity(blocks.len());
        for block in blocks {
            match block.get("type").and_then(|v| v.as_str()) {
                Some("text") => {
                    if let Some(t) = block.get("text").and_then(|v| v.as_str()) {
                        parts.push(t.to_string());
                    }
                }
                Some("image") => {
                    let mime = block
                        .get("mimeType")
                        .and_then(|v| v.as_str())
                        .unwrap_or("application/octet-stream");
                    let len = block
                        .get("data")
                        .and_then(|v| v.as_str())
                        .map(|s| s.len())
                        .unwrap_or(0);
                    parts.push(format!("[image: {}, {} base64 chars]", mime, len));
                }
                Some("resource") => {
                    if let Some(t) = block
                        .get("resource")
                        .and_then(|r| r.get("text"))
                        .and_then(|v| v.as_str())
                    {
                        parts.push(t.to_string());
                    } else {
                        parts.push(block.to_string());
                    }
                }
                _ => parts.push(block.to_string()),
            }
        }
        parts.join("\n")
    } else {
        result.to_string()
    };

    if is_error {
        Err(anyhow!("MCP tool '{}' error: {}", tool_name, text))
    } else {
        Ok(text)
    }
}

/// Wraps a discovered remote MCP tool as a first-class Lizi `Tool`
/// with namespaced name `mcp__<server_name>__<tool_name>`.
pub struct McpRemoteTool {
    server_name: String,
    remote_tool_name: String,
    namespaced_name: String,
    description: String,
    input_schema: Value,
    client: Arc<McpClient>,
}

impl McpRemoteTool {
    pub fn new(server_name: String, client: Arc<McpClient>, info: McpToolInfo) -> Self {
        let namespaced_name = format!("mcp__{}__{}", server_name, info.name);
        let description = if info.description.trim().is_empty() {
            format!("[MCP:{}] {}", server_name, info.name)
        } else {
            format!("[MCP:{}] {}", server_name, info.description)
        };
        Self {
            server_name,
            remote_tool_name: info.name,
            namespaced_name,
            description,
            input_schema: info.input_schema,
            client,
        }
    }

    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    pub fn remote_tool_name(&self) -> &str {
        &self.remote_tool_name
    }
}

#[async_trait]
impl Tool for McpRemoteTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.namespaced_name.clone(),
            description: self.description.clone(),
            input_schema: self.input_schema.clone(),
        }
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<String> {
        self.client.call_tool(&self.remote_tool_name, args).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufRead, Write};

    const PROVIDER_KEYS: [&str; 6] = [
        "LIZI_API_KEY",
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "GEMINI_API_KEY",
        "DEEPSEEK_API_KEY",
        "OPENROUTER_API_KEY",
    ];
    const TEST_RUNNER: &str = "LIZI_MCP_TEST_RUNNER";
    const TEST_SERVER: &str = "LIZI_MCP_TEST_SERVER";
    const TEST_LITERAL: &str = "LIZI_MCP_TEST_LITERAL";

    #[test]
    fn mcp_strips_inherited_provider_keys_and_keeps_explicit_literals() {
        // Give the runner fake credentials without mutating the parallel test process.
        let mut runner = std::process::Command::new(std::env::current_exe().unwrap());
        lizi_sandbox::strip_sensitive_process_env(&mut runner);
        let output = runner
            .args(["--exact", "mcp::tests::isolated_mcp_client_fixture"])
            .env(TEST_RUNNER, "enabled")
            .envs(PROVIDER_KEYS.map(|name| (name, "synthetic-inherited")))
            .output()
            .unwrap();

        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stdout)
        );
        assert!(String::from_utf8_lossy(&output.stdout).contains("1 passed"));
    }

    #[tokio::test]
    async fn isolated_mcp_client_fixture() {
        if std::env::var(TEST_RUNNER).as_deref() != Ok("enabled") {
            return;
        }
        for name in PROVIDER_KEYS {
            assert!(std::env::var(name).is_ok_and(|value| value == "synthetic-inherited"));
        }

        let config = McpServerConfig {
            name: "offline-env".into(),
            command: std::env::current_exe()
                .unwrap()
                .to_str()
                .unwrap()
                .to_owned(),
            args: [
                "--exact",
                "mcp::tests::stdio_mcp_server_fixture",
                "--nocapture",
            ]
            .map(str::to_owned)
            .to_vec(),
            env: [
                (TEST_SERVER.into(), "enabled".into()),
                (TEST_LITERAL.into(), "${LIZI_API_KEY} %LIZI_API_KEY%".into()),
                ("OPENAI_API_KEY".into(), "synthetic-explicit".into()),
            ]
            .into(),
            enabled: true,
        };
        let root = std::env::temp_dir().join(lizi_protocol::new_id("lizi_mcp"));
        std::fs::create_dir(&root).unwrap();
        // The fixture executable under cargo's target directory isn't part of
        // the project. Only explicit compatibility mode may launch it directly.
        {
            let client = McpClient::connect_in(&config, &root, SandboxMode::TrustedLocal)
                .await
                .unwrap();
            let output = client.call_tool("check", json!({})).await.unwrap();
            assert_eq!(output, "filtered=true; explicit=true; literal=true");
        }
        #[cfg(windows)]
        {
            assert!(McpClient::connect_in(&config, &root, SandboxMode::OsNative)
                .await
                .is_err());
            let mut staged = config;
            std::fs::copy(&staged.command, root.join("local-probe.exe")).unwrap();
            staged.command = "local-probe.exe".to_string();
            let client = McpClient::connect_in(&staged, &root, SandboxMode::OsNative)
                .await
                .unwrap();
            let output = client.call_tool("check", json!({})).await.unwrap();
            assert_eq!(output, "filtered=true; explicit=true; literal=true");
        }
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn stdio_mcp_server_fixture() {
        if std::env::var(TEST_SERVER).as_deref() != Ok("enabled") {
            return;
        }
        let input = std::io::stdin().lock();
        let mut output = std::io::stdout().lock();
        // Terminate any test harness prefix before emitting JSON-RPC messages.
        writeln!(output).unwrap();
        for line in input.lines() {
            let request: Value = serde_json::from_str(&line.unwrap()).unwrap();
            let result = match request["method"].as_str().unwrap() {
                "initialize" => json!({}),
                "notifications/initialized" => continue,
                "tools/call" => {
                    let filtered = PROVIDER_KEYS
                        .iter()
                        .filter(|name| **name != "OPENAI_API_KEY")
                        .all(|name| std::env::var_os(name).is_none());
                    let explicit = std::env::var("OPENAI_API_KEY")
                        .is_ok_and(|value| value == "synthetic-explicit");
                    let literal = std::env::var(TEST_LITERAL)
                        .is_ok_and(|value| value == "${LIZI_API_KEY} %LIZI_API_KEY%");
                    json!({ "content": [{
                        "type": "text",
                        "text": format!("filtered={filtered}; explicit={explicit}; literal={literal}")
                    }] })
                }
                _ => panic!("unexpected fixture request"),
            };
            writeln!(
                output,
                "{}",
                json!({ "jsonrpc": "2.0", "id": request["id"], "result": result })
            )
            .unwrap();
            output.flush().unwrap();
            if request["method"] == "tools/call" {
                break;
            }
        }
    }

    #[test]
    fn parse_valid_jsonrpc_result_and_error() {
        let ok_line = r#"{"jsonrpc":"2.0","id":7,"result":{"tools":[{"name":"echo","description":"Echo text","inputSchema":{"type":"object","properties":{"msg":{"type":"string"}}}}]}}"#;
        let resp = parse_jsonrpc_response(ok_line).expect("should parse ok response");
        assert!(response_matches_id(&resp, 7));
        assert!(!response_matches_id(&resp, 8));

        let result = extract_rpc_result(resp).expect("should extract result");
        let tools = parse_tools_list(&result).expect("should parse tools list");
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].name, "echo");
        assert_eq!(tools[0].description, "Echo text");
        assert_eq!(tools[0].input_schema["type"], "object");

        let err_line =
            r#"{"jsonrpc":"2.0","id":9,"error":{"code":-32601,"message":"Method not found"}}"#;
        let err_resp = parse_jsonrpc_response(err_line).expect("should parse error response");
        assert!(response_matches_id(&err_resp, 9));
        let err = extract_rpc_result(err_resp).unwrap_err().to_string();
        assert!(err.contains("-32601"));
        assert!(err.contains("Method not found"));
    }

    #[test]
    fn parse_notification_does_not_match_request_id() {
        let notif_line = r#"{"jsonrpc":"2.0","method":"notifications/tools/list_changed"}"#;
        let resp = parse_jsonrpc_response(notif_line).expect("should parse notification");
        assert!(!response_matches_id(&resp, 1));
    }

    #[test]
    fn format_mcp_call_tool_results() {
        let ok_payload = json!({
            "content": [
                {"type": "text", "text": "line 1"},
                {"type": "text", "text": "line 2"}
            ],
            "isError": false
        });
        let text = format_call_tool_result("demo", &ok_payload).unwrap();
        assert_eq!(text, "line 1\nline 2");

        let err_payload = json!({
            "content": [{"type": "text", "text": "permission denied"}],
            "isError": true
        });
        let err = format_call_tool_result("demo", &err_payload).unwrap_err();
        assert!(err.to_string().contains("permission denied"));
    }
}

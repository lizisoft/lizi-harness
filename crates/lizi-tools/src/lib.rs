pub mod browser;
mod command_changes;
pub mod engineering;
pub mod extensions;
pub mod library;
pub mod office;
pub use command_changes::command_preview;
mod edit;
mod git;
pub mod mcp;

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use lizi_protocol::{ExecutionMode, ToolCall, ToolResult, ToolSpec};
#[cfg(test)]
use lizi_sandbox::SandboxPolicy;
use lizi_sandbox::{CheckpointManager, ProcessManager, SandboxBackend};
use lizi_store::{EventStore, McpServerConfig};
use regex::Regex;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

pub use edit::{prepare_patch_preview, FileVersionTracker};
use edit::{ApplyPatchTool, ReadFileTool};
pub use git::{git_private_pathspecs, project_git_review};
pub use mcp::{McpClient, McpRemoteTool, McpToolInfo};

pub struct ToolContext {
    pub session_id: String,
    pub execution_mode: ExecutionMode,
    pub approved_calls: HashSet<String>,
    pub store: EventStore,
    pub sandbox: Arc<dyn SandboxBackend>,
    pub checkpoints: CheckpointManager,
    pub versions: FileVersionTracker,
    pub max_inline_bytes: usize,
    pub on_checkpoint: Option<Arc<dyn Fn(String, String, String) + Send + Sync>>,
    pub exec_review: Option<lizi_sandbox::ExecReview>,
}

/// Deterministic Hook interception point around every tool call (Claude Code / Codex inspired).
#[async_trait]
pub trait ToolHook: Send + Sync {
    async fn before_tool(&self, _call: &ToolCall) -> Result<()> {
        Ok(())
    }

    async fn before_tool_with_context(&self, call: &ToolCall, _ctx: &ToolContext) -> Result<()> {
        self.before_tool(call).await
    }

    async fn after_tool(&self, _call: &ToolCall, _result: &ToolResult) -> Result<()> {
        Ok(())
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<String>;
}

fn is_general_tool(name: &str) -> bool {
    matches!(
        name,
        "read_file" | "read_artifact" | "web_fetch" | "web_search"
    )
}

pub fn is_read_only_tool(name: &str) -> bool {
    is_general_tool(name)
        || matches!(
            name,
            "search_files"
                | "bg_logs"
                | "git_status_diff"
                | "project_index"
                | "symbol_search"
                | "symbol_definition"
                | "symbol_references"
                | "symbol_calls"
                | "symbol_impact"
                | "search_knowledge"
                | "extension_catalog"
                | "extension_use"
                | "office_read"
                | "office_search"
        )
}

pub fn requires_approval(name: &str) -> bool {
    !is_read_only_tool(name)
}

struct ToolPolicy {
    general_chat: bool,
}

#[async_trait]
impl ToolHook for ToolPolicy {
    async fn before_tool_with_context(&self, call: &ToolCall, ctx: &ToolContext) -> Result<()> {
        let name = call.name.as_str();
        if self.general_chat && !is_general_tool(name) {
            return Err(anyhow!("General Chat does not allow tool '{}'.", name));
        }
        if ctx.execution_mode == ExecutionMode::Plan && !is_read_only_tool(name) {
            return Err(anyhow!(
                "Plan mode (read-only) blocked mutating tool '{}'.",
                name
            ));
        }
        if (ctx.execution_mode == ExecutionMode::Ask
            || matches!(name, "office_create" | "office_edit" | "office_compose"))
            && requires_approval(name)
            && !ctx.approved_calls.contains(&call.id)
        {
            return Err(anyhow!("Tool '{}' requires approval for this call.", name));
        }
        if matches!(name, "read_file" | "apply_patch") {
            let path = call.arguments["path"].as_str().context("missing 'path'")?;
            if name == "read_file" {
                ctx.sandbox.policy().resolve_workspace_read_path(path)?;
            } else {
                ctx.sandbox.policy().resolve_workspace_path(path)?;
            }
        }
        if matches!(name, "exec_cmd" | "bg_exec") {
            let command = call.arguments["command"]
                .as_str()
                .map(str::trim)
                .filter(|command| !command.is_empty())
                .ok_or_else(|| anyhow!("missing 'command'"))?;
            ctx.sandbox.policy().validate_command(command)?;
        }
        if matches!(name, "bg_exec" | "bg_input") && !ctx.sandbox.supports_host_processes() {
            return Err(anyhow!(
                "The selected sandbox does not support host background processes. Use exec_cmd instead."
            ));
        }
        if name == "bg_input" {
            let text = call.arguments["text"]
                .as_str()
                .ok_or_else(|| anyhow!("missing 'text'"))?;
            ctx.sandbox.policy().validate_command(text)?;
        }
        Ok(())
    }
}

pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
    general_chat: bool,
    processes: Option<Arc<ProcessManager>>,
    hooks: Vec<Arc<dyn ToolHook>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::with_policy(false)
    }

    fn with_policy(general_chat: bool) -> Self {
        Self {
            tools: BTreeMap::new(),
            general_chat,
            processes: None,
            hooks: vec![Arc::new(ToolPolicy { general_chat })],
        }
    }

    pub fn with_core_tools() -> Self {
        Self::with_core_tools_and_processes(Arc::new(ProcessManager::new()))
    }

    /// Tools available in General Chat when no local project workspace is attached
    /// (web search/fetch, artifact inspection, and reading uploaded attachments in scratch dir).
    pub fn with_general_tools() -> Self {
        let mut reg = Self::with_policy(true);
        reg.register_builtin(Arc::new(WebSearchTool));
        reg.register_builtin(Arc::new(WebFetchTool));
        reg.register_builtin(Arc::new(ReadArtifactTool));
        reg.register_builtin(Arc::new(ReadFileTool));
        reg
    }

    /// A remote job must not gain general chat network tools, MCP or agent privileges.
    pub fn with_remote_read_only_tools() -> Self {
        let mut registry = Self::new();
        registry.register_builtin(Arc::new(ReadFileTool));
        registry.register_builtin(Arc::new(SearchFilesTool));
        registry
    }

    pub fn with_core_tools_and_processes(processes: Arc<ProcessManager>) -> Self {
        let mut reg = Self::new();
        reg.processes = Some(Arc::clone(&processes));
        reg.register_builtin(Arc::new(ReadFileTool));
        reg.register_builtin(Arc::new(ApplyPatchTool));
        reg.register_builtin(Arc::new(SearchFilesTool));
        reg.register_builtin(Arc::new(ExecCmdTool));
        reg.register_builtin(Arc::new(ReadArtifactTool));
        reg.register_builtin(Arc::new(WebFetchTool));
        reg.register_builtin(Arc::new(BgExecTool {
            processes: Arc::clone(&processes),
        }));
        reg.register_builtin(Arc::new(BgInputTool {
            processes: Arc::clone(&processes),
        }));
        reg.register_builtin(Arc::new(BgLogsTool {
            processes: Arc::clone(&processes),
        }));
        reg.register_builtin(Arc::new(BgStopTool { processes }));
        reg.register_builtin(Arc::new(WebSearchTool));
        reg.register_builtin(Arc::new(GitStatusDiffTool));
        reg.register_builtin(Arc::new(browser::BrowserTool));
        engineering::register(&mut reg);
        extensions::register(&mut reg);
        library::register(&mut reg);
        office::register(&mut reg);
        reg
    }

    pub async fn has_running_processes(&self, cwd: &std::path::Path) -> bool {
        match &self.processes {
            Some(processes) => processes.running_in(cwd).await,
            None => false,
        }
    }

    fn register_builtin(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.spec().name, tool);
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.spec().name;
        // Only built-in implementations can claim names classified as read-only.
        if !self.general_chat && !is_read_only_tool(&name) && !self.tools.contains_key(&name) {
            self.tools.insert(name, tool);
        }
    }

    /// Connect to all enabled MCP servers, discover their tools, and register each as
    /// `mcp__<server_name>__<tool_name>`. Individual server failures are tolerated gracefully
    /// and returned as human-readable status/error notes.
    pub async fn register_mcp_servers(&mut self, configs: &[McpServerConfig]) -> Vec<String> {
        let Ok(cwd) = std::env::current_dir() else {
            return vec!["无法定位扩展工作目录".into()];
        };
        self.register_project_mcp(configs, &cwd, lizi_protocol::SandboxMode::OsNative)
            .await
    }

    pub fn is_project(&self) -> bool {
        !self.general_chat && self.tools.contains_key("apply_patch")
    }

    pub async fn register_project_mcp(
        &mut self,
        configs: &[McpServerConfig],
        workspace: &Path,
        mode: lizi_protocol::SandboxMode,
    ) -> Vec<String> {
        if self.general_chat {
            return Vec::new();
        }
        let mut notes = Vec::new();
        for cfg in configs {
            if !cfg.enabled {
                continue;
            }
            match McpClient::connect_in(cfg, workspace, mode).await {
                Ok(client) => {
                    let client = Arc::new(client);
                    match client.list_tools().await {
                        Ok(tools) => {
                            let count = tools.len();
                            for info in tools {
                                let remote =
                                    McpRemoteTool::new(cfg.name.clone(), Arc::clone(&client), info);
                                self.register(Arc::new(remote));
                            }
                            notes.push(format!(
                                "MCP '{}': connected ({} tools registered)",
                                cfg.name, count
                            ));
                        }
                        Err(e) => {
                            notes.push(format!(
                                "MCP '{}': connected but tools/list failed: {}",
                                cfg.name, e
                            ));
                        }
                    }
                }
                Err(e) => {
                    notes.push(format!("MCP '{}': failed to connect: {}", cfg.name, e));
                }
            }
        }
        notes
    }

    pub fn add_hook(&mut self, hook: Arc<dyn ToolHook>) {
        self.hooks.push(hook);
    }

    /// Deterministic sorted tool specs (crucial for Layer 0 KV Prompt Cache stability!).
    pub fn specs(&self) -> Vec<ToolSpec> {
        self.tools.values().map(|t| t.spec()).collect()
    }

    pub async fn dispatch(&self, call: &ToolCall, ctx: &ToolContext) -> ToolResult {
        let start = Instant::now();

        for hook in &self.hooks {
            if let Err(e) = hook.before_tool_with_context(call, ctx).await {
                return ToolResult {
                    call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    ok: false,
                    content: format!("Hook blocked tool call: {}", e),
                    truncated: false,
                    total_bytes: 0,
                    artifact_id: None,
                    duration_ms: start.elapsed().as_millis() as u64,
                };
            }
        }

        let Some(tool) = self.tools.get(&call.name) else {
            return ToolResult {
                call_id: call.id.clone(),
                tool_name: call.name.clone(),
                ok: false,
                content: format!("Unknown tool '{}'", call.name),
                truncated: false,
                total_bytes: 0,
                artifact_id: None,
                duration_ms: start.elapsed().as_millis() as u64,
            };
        };

        let (ok, raw_output) = match tool.execute(call.arguments.clone(), ctx).await {
            Ok(out) => (true, out),
            Err(e) => (false, format!("Tool error: {}", e)),
        };

        let result = aci_wrap_output(
            call,
            ok,
            raw_output,
            ctx,
            start.elapsed().as_millis() as u64,
        );

        for hook in &self.hooks {
            let _ = hook.after_tool(call, &result).await;
        }

        result
    }
}

impl Default for ToolRegistry {
    fn default() -> Self {
        Self::with_core_tools()
    }
}

/// ACI dual-track output handler:
/// If output exceeds `max_inline_bytes`, offload full text to ArtifactStore and keep concise head/tail preview.
fn aci_wrap_output(
    call: &ToolCall,
    ok: bool,
    raw: String,
    ctx: &ToolContext,
    duration_ms: u64,
) -> ToolResult {
    let total_bytes = raw.len();
    if total_bytes <= ctx.max_inline_bytes {
        return ToolResult {
            call_id: call.id.clone(),
            tool_name: call.name.clone(),
            ok,
            content: raw,
            truncated: false,
            total_bytes,
            artifact_id: None,
            duration_ms,
        };
    }

    let artifact_id = ctx.store.save_artifact(&ctx.session_id, &raw).ok();
    let half = ctx.max_inline_bytes / 2;
    let head: String = raw.chars().take(half).collect();
    let tail_chars: Vec<char> = raw.chars().rev().take(half / 2).collect();
    let tail: String = tail_chars.into_iter().rev().collect();

    let handle_note = match &artifact_id {
        Some(id) => format!(
            "\n\n... [ACI TRUNCATED: {} total bytes offloaded to artifact '{}'. Use read_artifact(artifact_id=\"{}\", start_line=..., end_line=...) to inspect full output.] ...\n\n",
            total_bytes, id, id
        ),
        None => format!("\n\n... [TRUNCATED: {} total bytes] ...\n\n", total_bytes),
    };

    ToolResult {
        call_id: call.id.clone(),
        tool_name: call.name.clone(),
        ok,
        content: format!("{}{}{}", head, handle_note, tail),
        truncated: true,
        total_bytes,
        artifact_id,
        duration_ms,
    }
}

// ==================== 3. search_files ====================
mod search;
use search::SearchFilesTool;

// ==================== 4. exec_cmd ====================
struct ExecCmdTool;

#[async_trait]
impl Tool for ExecCmdTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "exec_cmd".into(),
            description:
                "Execute a shell command inside the workspace sandbox with timeout protection."
                    .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Shell command to run" },
                    "timeout_secs": { "type": "integer", "description": "Timeout in seconds (default 30)" }
                },
                "required": ["command"]
            }),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<String> {
        let cmd = args["command"]
            .as_str()
            .ok_or_else(|| anyhow!("missing 'command'"))?;
        let timeout = args["timeout_secs"].as_u64();
        let out = match &ctx.exec_review {
            Some(review) => {
                ctx.sandbox
                    .exec_reviewed(cmd, timeout, review.clone())
                    .await?
            }
            None => ctx.sandbox.exec(cmd, timeout).await?,
        };
        let result = format!(
            "exit_code: {}\ntimed_out: {}\n--- stdout ---\n{}\n--- stderr ---\n{}",
            out.exit_code, out.timed_out, out.stdout, out.stderr
        );
        if out.timed_out || out.exit_code != 0 {
            return Err(anyhow!(result));
        }
        Ok(result)
    }
}

/// Access a named file of the current session without opening the rest of the control directory.
/// Reject redirections at every path component, including Windows junctions and hard links.
pub fn session_resource_path(
    store: &EventStore,
    session: &str,
    folder: &str,
    name: &str,
) -> Result<std::path::PathBuf> {
    let safe = |s: &str| {
        !s.is_empty()
            && !s.starts_with('.')
            && !s.contains("..")
            && !s.ends_with('.')
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    };
    if !safe(session) || !safe(name) || !matches!(folder, "artifacts" | "browser-evidence") {
        return Err(anyhow!("invalid session resource"));
    }
    let root = store.config_path().parent().unwrap().to_path_buf();
    let mut path = root.clone();
    for part in ["", "sessions", session, folder, name] {
        if !part.is_empty() {
            path.push(part);
        }
        let meta = path
            .symlink_metadata()
            .context("session resource unavailable")?;
        #[cfg(windows)]
        let redirected = {
            use std::os::windows::fs::MetadataExt;
            meta.file_attributes() & 0x400 != 0
        };
        #[cfg(not(windows))]
        let redirected = meta.file_type().is_symlink();
        if redirected || (part == name && !meta.is_file()) {
            return Err(anyhow!("workspace path is private"));
        }
    }
    if lizi_sandbox::has_multiple_links(&path)?
        || !path.canonicalize()?.starts_with(root.canonicalize()?)
    {
        return Err(anyhow!("workspace path is private"));
    }
    Ok(path)
}

pub fn session_artifact_path(
    store: &EventStore,
    session: &str,
    id: &str,
) -> Result<std::path::PathBuf> {
    session_resource_path(store, session, "artifacts", &format!("{id}.txt"))
}

// ==================== 5. read_artifact ====================
struct ReadArtifactTool;

#[async_trait]
impl Tool for ReadArtifactTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_artifact".into(),
            description: "Inspect a line range of an offloaded ACI tool output artifact.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "artifact_id": { "type": "string", "description": "Artifact ID returned by a truncated tool output" },
                    "start_line": { "type": "integer", "description": "1-based start line (default 1)" },
                    "end_line": { "type": "integer", "description": "1-based inclusive end line (default start_line + 120)" }
                },
                "required": ["artifact_id"]
            }),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<String> {
        let id = args["artifact_id"]
            .as_str()
            .ok_or_else(|| anyhow!("missing 'artifact_id'"))?;
        if id.contains(['/', '\\', ':']) || id.contains("..") {
            return Err(anyhow!("invalid artifact_id '{id}'"));
        }
        let path = session_artifact_path(&ctx.store, &ctx.session_id, id)?;
        let content =
            std::fs::read_to_string(path).with_context(|| format!("artifact '{id}' not found"))?;
        let lines: Vec<&str> = content.lines().collect();
        let total = lines.len();
        let start = args["start_line"].as_u64().unwrap_or(1).max(1) as usize;
        let end = args["end_line"]
            .as_u64()
            .map(|v| v as usize)
            .unwrap_or(start + 120)
            .min(total);
        let mut out = format!("Artifact {} (lines {}-{} of {})\n", id, start, end, total);
        for (i, line) in lines.iter().enumerate().take(end).skip(start - 1) {
            out.push_str(&format!("{:>5} | {}\n", i + 1, line));
        }
        Ok(out)
    }
}

/// Return true if an IP address belongs to loopback, private, link-local,
/// unspecified, broadcast, or metadata ranges that `web_fetch` must block (SSRF guard).
pub fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_ipv4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_forbidden_ipv4(mapped);
            }
            is_forbidden_ipv6(v6)
        }
    }
}

fn is_forbidden_ipv4(v4: Ipv4Addr) -> bool {
    let oct = v4.octets();
    v4.is_loopback()
        || v4.is_private()
        || v4.is_link_local()
        || v4.is_unspecified()
        || v4.is_broadcast()
        || v4.is_multicast()
        || (oct[0] == 100 && (64..=127).contains(&oct[1])) // CGNAT 100.64.0.0/10
        || (oct[0] == 192 && oct[1] == 0 && oct[2] == 0) // IETF protocol assignments
}

fn is_forbidden_ipv6(v6: Ipv6Addr) -> bool {
    let segs = v6.segments();
    v6.is_loopback()
        || v6.is_unspecified()
        || v6.is_multicast()
        || (segs[0] & 0xfe00) == 0xfc00 // Unique Local (fc00::/7)
        || (segs[0] & 0xffc0) == 0xfe80 // Link-Local (fe80::/10)
}

/// Extract `(host, port)` from an `http://` or `https://` URL and reject
/// local/private/metadata targets before any network request is made.
pub fn validate_public_http_url(raw_url: &str) -> Result<(String, u16)> {
    let trimmed = raw_url.trim();
    let (default_port, rest) = if let Some(r) = trimmed.strip_prefix("http://").or_else(|| {
        trimmed
            .get(..7)
            .filter(|s| s.eq_ignore_ascii_case("http://"))
            .map(|_| &trimmed[7..])
    }) {
        (80u16, r)
    } else if let Some(r) = trimmed.strip_prefix("https://").or_else(|| {
        trimmed
            .get(..8)
            .filter(|s| s.eq_ignore_ascii_case("https://"))
            .map(|_| &trimmed[8..])
    }) {
        (443u16, r)
    } else {
        return Err(anyhow!(
            "unsupported URL scheme for '{}': only http:// and https:// are allowed",
            raw_url
        ));
    };

    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    // Strip optional userinfo (`user:pass@host`)
    let host_port = authority.rsplit('@').next().unwrap_or("");
    if host_port.is_empty() {
        return Err(anyhow!("invalid URL '{}': missing host", raw_url));
    }

    let (host, port) = if host_port.starts_with('[') {
        let close = host_port
            .find(']')
            .ok_or_else(|| anyhow!("invalid IPv6 URL host '{}'", raw_url))?;
        let h = &host_port[1..close];
        let p = host_port[close + 1..]
            .strip_prefix(':')
            .and_then(|s| s.parse::<u16>().ok())
            .unwrap_or(default_port);
        (h.to_string(), p)
    } else if let Some((h, p_str)) = host_port.rsplit_once(':') {
        let p = p_str
            .parse::<u16>()
            .map_err(|_| anyhow!("invalid port in URL '{}'", raw_url))?;
        (h.to_string(), p)
    } else {
        (host_port.to_string(), default_port)
    };

    let host_lower = host.trim().trim_end_matches('.').to_ascii_lowercase();
    if host_lower.is_empty() {
        return Err(anyhow!("invalid URL '{}': empty host", raw_url));
    }

    if host_lower == "localhost"
        || host_lower.ends_with(".localhost")
        || host_lower.ends_with(".local")
        || host_lower.ends_with(".internal")
        || host_lower == "metadata.google.internal"
    {
        return Err(anyhow!(
            "SSRF guard blocked local/internal host '{}' in web_fetch",
            host
        ));
    }

    if let Ok(ip) = host_lower.parse::<IpAddr>() {
        if is_forbidden_ip(ip) {
            return Err(anyhow!(
                "SSRF guard blocked private/loopback IP '{}' in web_fetch",
                ip
            ));
        }
    }

    Ok((host, port))
}

fn web_fetch_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        let redirect_policy = reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.error("too many redirects");
            }
            let target = attempt.url().as_str();
            if let Err(e) = validate_public_http_url(target) {
                return attempt.error(e.to_string());
            }
            attempt.follow()
        });
        reqwest::Client::builder()
            .user_agent("Lizi-Harness/0.1")
            .redirect(redirect_policy)
            .build()
            .expect("failed to build shared web_fetch HTTP client")
    })
}

fn web_search_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .user_agent("Mozilla/5.0 (compatible; Lizi-Harness/0.1)")
            .build()
            .expect("failed to build shared web_search HTTP client")
    })
}

// ==================== 6. web_fetch ====================
struct WebFetchTool;

#[async_trait]
impl Tool for WebFetchTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "web_fetch".into(),
            description: "Fetch an HTTP or HTTPS URL and extract readable plain text (HTML scripts, styles, and tags are stripped automatically).".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "url": { "type": "string", "description": "HTTP or HTTPS URL to fetch" },
                    "timeout_secs": { "type": "integer", "description": "Request timeout in seconds (default 15)" }
                },
                "required": ["url"]
            }),
        }
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<String> {
        let url = args["url"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("missing 'url'"))?;

        let (host, port) = validate_public_http_url(url)?;
        if host.parse::<IpAddr>().is_err() {
            if let Ok(addrs) = tokio::net::lookup_host((host.as_str(), port)).await {
                for addr in addrs {
                    if is_forbidden_ip(addr.ip()) {
                        return Err(anyhow!(
                            "SSRF guard blocked host '{}' resolving to private/loopback IP {}",
                            host,
                            addr.ip()
                        ));
                    }
                }
            }
        }

        let timeout_secs = args["timeout_secs"].as_u64().unwrap_or(15).clamp(1, 120);
        let resp = web_fetch_client()
            .get(url)
            .timeout(Duration::from_secs(timeout_secs))
            .send()
            .await
            .with_context(|| format!("failed to fetch '{}'", url))?;

        let status = resp.status();
        let content_type = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();

        let body = resp
            .text()
            .await
            .with_context(|| format!("failed to read response body from '{}'", url))?;

        if !status.is_success() {
            let preview: String = body.chars().take(400).collect();
            return Err(anyhow!("HTTP {} fetching '{}': {}", status, url, preview));
        }

        let ct_lower = content_type.to_ascii_lowercase();
        let is_html = ct_lower.contains("html") || (ct_lower.is_empty() && looks_like_html(&body));

        let text = if is_html { html_to_text(&body) } else { body };

        Ok(format!("URL: {}\nStatus: {}\n\n{}", url, status, text))
    }
}

fn looks_like_html(body: &str) -> bool {
    let prefix: String = body
        .chars()
        .take(512)
        .collect::<String>()
        .to_ascii_lowercase();
    prefix.contains("<!doctype html")
        || prefix.contains("<html")
        || prefix.contains("<head")
        || prefix.contains("<body")
}

/// Cleanly strip `<script>`, `<style>`, comments, and HTML tags into readable plain text.
pub fn html_to_text(html: &str) -> String {
    static RE_SCRIPT: OnceLock<Regex> = OnceLock::new();
    static RE_STYLE: OnceLock<Regex> = OnceLock::new();
    static RE_NOSCRIPT: OnceLock<Regex> = OnceLock::new();
    static RE_COMMENT: OnceLock<Regex> = OnceLock::new();
    static RE_BLOCK: OnceLock<Regex> = OnceLock::new();
    static RE_CELL: OnceLock<Regex> = OnceLock::new();
    static RE_TAGS: OnceLock<Regex> = OnceLock::new();
    static RE_HWS: OnceLock<Regex> = OnceLock::new();

    let re_script =
        RE_SCRIPT.get_or_init(|| Regex::new(r"(?is)<script\b[^>]*>.*?</script>").unwrap());
    let re_style = RE_STYLE.get_or_init(|| Regex::new(r"(?is)<style\b[^>]*>.*?</style>").unwrap());
    let re_noscript =
        RE_NOSCRIPT.get_or_init(|| Regex::new(r"(?is)<noscript\b[^>]*>.*?</noscript>").unwrap());
    let re_comment = RE_COMMENT.get_or_init(|| Regex::new(r"(?is)<!--.*?-->").unwrap());
    let re_block = RE_BLOCK.get_or_init(|| {
        Regex::new(
            r"(?is)</?(?:p|div|section|article|header|footer|main|nav|aside|h[1-6]|ul|ol|li|tr|table|thead|tbody|blockquote|pre|hr|br)\b[^>]*/?>",
        )
        .unwrap()
    });
    let re_cell = RE_CELL.get_or_init(|| Regex::new(r"(?is)</t[dh]\b[^>]*>").unwrap());
    let re_tags = RE_TAGS.get_or_init(|| Regex::new(r"(?s)<[^>]+>").unwrap());
    let re_hws = RE_HWS.get_or_init(|| Regex::new(r"[ \t\r]+").unwrap());

    let s = re_script.replace_all(html, "");
    let s = re_style.replace_all(&s, "");
    let s = re_noscript.replace_all(&s, "");
    let s = re_comment.replace_all(&s, "");
    let s = re_cell.replace_all(&s, "\t");
    let s = re_block.replace_all(&s, "\n");
    let s = re_tags.replace_all(&s, "");
    let decoded = decode_html_entities(&s);

    let mut out_lines: Vec<String> = Vec::new();
    let mut prev_blank = false;
    for raw_line in decoded.lines() {
        let collapsed = re_hws.replace_all(raw_line, " ");
        let trimmed = collapsed.trim();
        if trimmed.is_empty() {
            if !prev_blank && !out_lines.is_empty() {
                out_lines.push(String::new());
                prev_blank = true;
            }
        } else {
            out_lines.push(trimmed.to_string());
            prev_blank = false;
        }
    }
    while out_lines.last().map(|l| l.is_empty()).unwrap_or(false) {
        out_lines.pop();
    }
    out_lines.join("\n")
}

fn decode_html_entities(input: &str) -> String {
    let basic = input
        .replace("&nbsp;", " ")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&mdash;", "—")
        .replace("&ndash;", "–");

    static RE_NUM: OnceLock<Regex> = OnceLock::new();
    let re_num = RE_NUM.get_or_init(|| Regex::new(r"&#(?:x([0-9a-fA-F]+)|([0-9]+));").unwrap());
    let with_num = re_num.replace_all(&basic, |caps: &regex::Captures| {
        let code = if let Some(hex) = caps.get(1) {
            u32::from_str_radix(hex.as_str(), 16).ok()
        } else if let Some(dec) = caps.get(2) {
            dec.as_str().parse::<u32>().ok()
        } else {
            None
        };
        code.and_then(char::from_u32)
            .map(|c| c.to_string())
            .unwrap_or_else(|| caps[0].to_string())
    });

    with_num.replace("&amp;", "&")
}

// ==================== 7. bg_exec ====================
struct BgExecTool {
    processes: Arc<ProcessManager>,
}

#[async_trait]
impl Tool for BgExecTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bg_exec".into(),
            description: "Start a persistent background shell process inside the workspace and return its proc_id. Set pty=true for terminal interaction with bg_input.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "command": { "type": "string", "description": "Shell command to run in the background" },
                    "pty": { "type": "boolean", "default": false, "description": "Use a real interactive terminal instead of the default piped background process" }
                },
                "required": ["command"]
            }),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<String> {
        let cmd = args["command"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("missing 'command'"))?;

        let pty = optional_bool_arg(&args, "pty")?;
        let cwd = &ctx.sandbox.policy().workspace_root;
        let info = if pty {
            self.processes
                .start_pty_with_mode(ctx.sandbox.mode(), cmd, cwd)
                .await?
        } else {
            self.processes
                .start_with_mode(ctx.sandbox.mode(), cmd, cwd)
                .await?
        };

        let terminal_info = if pty { "\npty: true" } else { "" };
        Ok(format!(
            "Started background process.\nproc_id: {}\ncommand: {}\nrunning: {}\nstarted_at: {}{}",
            info.id, info.command, info.running, info.started_at, terminal_info
        ))
    }
}

fn optional_bool_arg(args: &Value, name: &str) -> Result<bool> {
    args.get(name)
        .map(|value| {
            value
                .as_bool()
                .ok_or_else(|| anyhow!("'{name}' must be a boolean"))
        })
        .transpose()
        .map(|flag| flag.unwrap_or(false))
}

fn background_proc_id(args: &Value) -> Result<&str> {
    args["proc_id"]
        .as_str()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| anyhow!("missing 'proc_id'"))
}

struct BgInputTool {
    processes: Arc<ProcessManager>,
}

#[async_trait]
impl Tool for BgInputTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bg_input".into(),
            description: "Send explicit text to a running interactive terminal started with bg_exec and pty=true in this workspace. Never send passwords, tokens, or other secrets. Inputs may appear in tool traces or terminal logs.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "proc_id": { "type": "string", "description": "Process ID returned by bg_exec with pty=true" },
                    "text": { "type": "string", "description": "Exact text to send. Do not include passwords, tokens, or other secrets" },
                    "append_enter": { "type": "boolean", "default": false, "description": "Send one Enter keystroke after the text" }
                },
                "required": ["proc_id", "text"]
            }),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<String> {
        let proc_id = background_proc_id(&args)?;
        let text = args["text"]
            .as_str()
            .ok_or_else(|| anyhow!("missing 'text'"))?;
        let append_enter = optional_bool_arg(&args, "append_enter")?;
        if text.is_empty() && !append_enter {
            return Err(anyhow!("Provide text or set append_enter to true."));
        }
        let mut input = text.to_owned();
        if append_enter {
            input.push('\r');
        }
        self.processes
            .write_input(proc_id, &input, &ctx.sandbox.policy().workspace_root)
            .await?;
        Ok(format!("Input sent to interactive process '{}'.", proc_id))
    }
}

// ==================== 8. bg_logs ====================
struct BgLogsTool {
    processes: Arc<ProcessManager>,
}

#[async_trait]
impl Tool for BgLogsTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bg_logs".into(),
            description: "Inspect recent stdout/stderr log lines and status of a background process started with bg_exec.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "proc_id": { "type": "string", "description": "Process ID returned by bg_exec" },
                    "tail_lines": { "type": "integer", "description": "Number of recent log lines to return (default 100, max 500)" }
                },
                "required": ["proc_id"]
            }),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<String> {
        let proc_id = background_proc_id(&args)?;
        let tail_lines = args["tail_lines"].as_u64().unwrap_or(100).clamp(1, 500) as usize;

        let snap = self
            .processes
            .logs_in_workspace(proc_id, tail_lines, &ctx.sandbox.policy().workspace_root)
            .await?;
        let status_line = match snap.exit_code {
            Some(code) => format!("running: {} (exit_code: {})", snap.running, code),
            None => format!("running: {}", snap.running),
        };
        let body = if snap.lines.is_empty() {
            "(no output yet)".to_string()
        } else {
            snap.lines.join("\n")
        };

        Ok(format!(
            "proc_id: {}\ncommand: {}\n{}\n--- logs (last {} lines) ---\n{}",
            snap.id,
            snap.command,
            status_line,
            snap.lines.len(),
            body
        ))
    }
}

// ==================== 9. bg_stop ====================
struct BgStopTool {
    processes: Arc<ProcessManager>,
}

#[async_trait]
impl Tool for BgStopTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "bg_stop".into(),
            description: "Terminate a running background process started with bg_exec.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "proc_id": { "type": "string", "description": "Process ID returned by bg_exec" }
                },
                "required": ["proc_id"]
            }),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<String> {
        let proc_id = background_proc_id(&args)?;

        let stopped = self
            .processes
            .stop_in_workspace(proc_id, &ctx.sandbox.policy().workspace_root)
            .await?;
        if stopped {
            Ok(format!("Stopped background process '{}'.", proc_id))
        } else {
            Ok(format!(
                "Background process '{}' was already stopped.",
                proc_id
            ))
        }
    }
}

// ==================== 10. web_search ====================
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchResult {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

struct WebSearchTool;

#[async_trait]
impl Tool for WebSearchTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "web_search".into(),
            description: "Search the web via DuckDuckGo Lite and return top titles, URLs, and snippets in clean Markdown.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "query": { "type": "string", "description": "Search query string" },
                    "max_results": { "type": "integer", "description": "Maximum results to return (default 5, max 20)" }
                },
                "required": ["query"]
            }),
        }
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<String> {
        let query = args["query"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("missing 'query'"))?;
        let max_results = args["max_results"].as_u64().unwrap_or(5).clamp(1, 20) as usize;

        let url = format!(
            "https://lite.duckduckgo.com/lite/?q={}",
            url_encode_query(query)
        );
        let resp = web_search_client()
            .get(&url)
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .with_context(|| format!("failed to query DuckDuckGo Lite for '{}'", query))?;

        let status = resp.status();
        let html = resp
            .text()
            .await
            .context("failed to read DuckDuckGo Lite response body")?;

        if !status.is_success() {
            return Err(anyhow!(
                "DuckDuckGo Lite returned HTTP {} for query '{}'",
                status,
                query
            ));
        }

        let results = parse_ddg_lite_results(&html, max_results);
        if results.is_empty() {
            return Ok(format!("No search results found for '{}'.", query));
        }

        let mut out = format!("Search results for \"{}\":\n", query);
        for (idx, item) in results.iter().enumerate() {
            out.push_str(&format!(
                "\n{}. **[{}]({})**",
                idx + 1,
                item.title,
                item.url
            ));
            if !item.snippet.is_empty() {
                out.push_str(&format!("\n   {}", item.snippet));
            }
        }
        Ok(out)
    }
}

/// Parse DuckDuckGo Lite HTML into clean `(title, url, snippet)` search results.
pub fn parse_ddg_lite_results(html: &str, max: usize) -> Vec<SearchResult> {
    if max == 0 {
        return Vec::new();
    }

    static RE_LINK: OnceLock<Regex> = OnceLock::new();
    static RE_HREF: OnceLock<Regex> = OnceLock::new();
    static RE_SNIPPET: OnceLock<Regex> = OnceLock::new();
    static RE_TAGS: OnceLock<Regex> = OnceLock::new();
    static RE_WS: OnceLock<Regex> = OnceLock::new();

    let re_link = RE_LINK.get_or_init(|| {
        Regex::new(
            r#"(?is)<a\b([^>]*\bclass\s*=\s*["'][^"']*result-link[^"']*["'][^>]*)>(.*?)</a>"#,
        )
        .unwrap()
    });
    let re_href =
        RE_HREF.get_or_init(|| Regex::new(r#"(?is)\bhref\s*=\s*["']([^"']+)["']"#).unwrap());
    let re_snippet = RE_SNIPPET.get_or_init(|| {
        Regex::new(
            r#"(?is)<td\b[^>]*\bclass\s*=\s*["'][^"']*result-snippet[^"']*["'][^>]*>(.*?)</td>"#,
        )
        .unwrap()
    });
    let re_tags = RE_TAGS.get_or_init(|| Regex::new(r"(?s)<[^>]+>").unwrap());
    let re_ws = RE_WS.get_or_init(|| Regex::new(r"\s+").unwrap());

    let clean_fragment = |raw: &str| -> String {
        let no_tags = re_tags.replace_all(raw, "");
        let decoded = decode_html_entities(&no_tags);
        re_ws.replace_all(&decoded, " ").trim().to_string()
    };

    let matches: Vec<_> = re_link.captures_iter(html).collect();
    let mut results = Vec::new();

    for (idx, cap) in matches.iter().enumerate() {
        if results.len() >= max {
            break;
        }
        let whole = cap.get(0).unwrap();
        let attrs = cap.get(1).map(|m| m.as_str()).unwrap_or("");
        let title_raw = cap.get(2).map(|m| m.as_str()).unwrap_or("");

        let Some(href_cap) = re_href.captures(attrs) else {
            continue;
        };
        let raw_href = decode_html_entities(href_cap.get(1).unwrap().as_str());
        if raw_href.contains("duckduckgo.com/y.js") || raw_href.contains("ad_provider=") {
            continue;
        }

        let url = unwrap_ddg_url(&raw_href);
        let title = clean_fragment(title_raw);
        if url.is_empty() || title.is_empty() {
            continue;
        }

        let next_start = matches
            .get(idx + 1)
            .and_then(|next_cap| next_cap.get(0))
            .map(|m| m.start())
            .unwrap_or(html.len());
        let slice = &html[whole.end()..next_start];
        let snippet = re_snippet
            .captures(slice)
            .and_then(|c| c.get(1))
            .map(|m| clean_fragment(m.as_str()))
            .unwrap_or_default();

        results.push(SearchResult {
            title,
            url,
            snippet,
        });
    }

    results
}

fn unwrap_ddg_url(href: &str) -> String {
    let trimmed = href.trim();
    if let Some(pos) = trimmed.find("uddg=") {
        let rest = &trimmed[pos + 5..];
        let encoded = rest.split('&').next().unwrap_or(rest);
        let decoded = url_decode(encoded);
        if !decoded.is_empty() {
            return decoded;
        }
    }
    if trimmed.starts_with("//") {
        format!("https:{}", trimmed)
    } else {
        trimmed.to_string()
    }
}

fn url_encode_query(input: &str) -> String {
    let mut out = String::with_capacity(input.len() * 2);
    for byte in input.as_bytes() {
        match *byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(*byte as char);
            }
            b' ' => out.push('+'),
            b => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn url_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).to_string()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

// ==================== 11. git_status_diff ====================
struct GitStatusDiffTool;

#[async_trait]
impl Tool for GitStatusDiffTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git_status_diff".into(),
            description: "Inspect working tree status (`git status --short`) and unified diff (`git diff`, or `git diff --cached` when staged=true) inside the workspace.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "staged": { "type": "boolean", "description": "If true, inspect staged changes (`git diff --cached`) instead of unstaged changes (default false)" }
                }
            }),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<String> {
        let staged = args["staged"].as_bool().unwrap_or(false);
        let policy = ctx.sandbox.policy();
        policy.validate_command("git status")?;
        let (status, diff) = project_git_review(policy, staged).await?;
        let status_text = if status.trim().is_empty() {
            "(working tree clean)"
        } else {
            status.trim_end()
        };
        let diff_text = if diff.trim().is_empty() {
            "(no diff)"
        } else {
            diff.trim_end()
        };
        let diff_cmd = if staged {
            "git diff --cached"
        } else {
            "git diff"
        };

        Ok(format!(
            "=== git status --short ===\n{}\n\n=== {} ===\n{}",
            status_text, diff_cmd, diff_text
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use lizi_sandbox::ExecOutput;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct TestSandbox {
        policy: SandboxPolicy,
        exit_code: i32,
        timed_out: bool,
        executions: AtomicUsize,
    }

    #[async_trait]
    impl SandboxBackend for TestSandbox {
        fn policy(&self) -> &SandboxPolicy {
            &self.policy
        }

        async fn exec(&self, _command: &str, _timeout_secs: Option<u64>) -> Result<ExecOutput> {
            self.executions.fetch_add(1, Ordering::Relaxed);
            Ok(ExecOutput {
                exit_code: self.exit_code,
                timed_out: self.timed_out,
                stdout: "captured stdout".into(),
                stderr: "captured stderr".into(),
            })
        }
    }

    struct DispatchFixture {
        root: PathBuf,
        sandbox: Arc<TestSandbox>,
        ctx: ToolContext,
    }

    impl DispatchFixture {
        fn new(mode: ExecutionMode, exit_code: i32, timed_out: bool) -> Self {
            let root = std::env::temp_dir().join(lizi_protocol::new_id("lizi_tools_test"));
            let store = EventStore::new(root.join("store")).unwrap();
            let mut policy = SandboxPolicy::default_for_workspace(&root).unwrap();
            policy.denied_patterns.push("blocked-marker".into());
            let sandbox = Arc::new(TestSandbox {
                policy,
                exit_code,
                timed_out,
                executions: AtomicUsize::new(0),
            });
            let ctx = ToolContext {
                session_id: "session".into(),
                execution_mode: mode,
                approved_calls: HashSet::new(),
                store,
                sandbox: sandbox.clone(),
                checkpoints: CheckpointManager::new(root.join("checkpoints")),
                versions: FileVersionTracker::default(),
                max_inline_bytes: 4096,
                on_checkpoint: None,
                exec_review: None,
            };
            fs::write(root.join("attachment.txt"), "sample attachment").unwrap();
            Self { root, sandbox, ctx }
        }
    }

    impl Drop for DispatchFixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    struct TestTool(&'static str);

    #[async_trait]
    impl Tool for TestTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.0.into(),
                description: String::new(),
                input_schema: json!({}),
            }
        }

        async fn execute(&self, _args: Value, _ctx: &ToolContext) -> Result<String> {
            Ok("extension executed".into())
        }
    }

    fn tool_call(name: &str, arguments: Value) -> ToolCall {
        ToolCall {
            id: "test_call".into(),
            name: name.into(),
            arguments,
        }
    }

    #[tokio::test]
    async fn dispatch_protects_private_config_from_reads_writes_and_search() {
        let fixture = DispatchFixture::new(ExecutionMode::Auto, 0, false);
        let registry = ToolRegistry::with_core_tools();
        let private_dir = fixture.root.join(".lizi");
        fs::create_dir(&private_dir).unwrap();
        let config = private_dir.join("config.json");
        let original = "{\"api_key\":\"synthetic-private-marker\"}\n";
        fs::write(&config, original).unwrap();
        fs::write(private_dir.join("other.txt"), "synthetic-private-marker").unwrap();
        fs::hard_link(&config, fixture.root.join("linked.json")).unwrap();
        let nested_control = fixture.root.join("nested/.LIZI");
        fs::create_dir_all(&nested_control).unwrap();
        let nested_config = nested_control.join("CONFIG.JSON");
        fs::write(&nested_config, original).unwrap();
        fs::hard_link(&nested_config, fixture.root.join("nested-link.json")).unwrap();
        let absolute_config = config.canonicalize().unwrap();

        for path in [
            ".lizi/config.json",
            ".LIZI/CONFIG.JSON",
            "./.lizi./config.json ",
            ".lizi/config.json:private",
            "tmp/../.lizi/config.json",
            "linked.json",
            "nested/.LIZI/CONFIG.JSON",
            "nested-link.json",
            absolute_config.to_str().unwrap(),
        ] {
            let read = tool_call("read_file", json!({ "path": path }));
            let result = registry.dispatch(&read, &fixture.ctx).await;
            assert!(!result.ok, "read unexpectedly succeeded for {path}");
            assert!(
                result.content.contains("workspace path is private"),
                "{path}: {}",
                result.content
            );
            assert!(!result.content.contains("synthetic-private-marker"));

            let edit = tool_call(
                "apply_patch",
                json!({ "path": path, "full_content": "overwrite" }),
            );
            let result = registry.dispatch(&edit, &fixture.ctx).await;
            assert!(!result.ok, "edit unexpectedly succeeded for {path}");
            assert!(
                result.content.contains("workspace path is private"),
                "{path}: {}",
                result.content
            );
        }

        let search = tool_call(
            "search_files",
            json!({ "query": "synthetic-(?:private|public)-marker" }),
        );
        fs::write(fixture.root.join("public.txt"), "synthetic-public-marker").unwrap();
        let result = registry.dispatch(&search, &fixture.ctx).await;
        assert!(result.ok, "{}", result.content);
        assert_eq!(result.content, "public.txt:1: synthetic-public-marker");
        assert_eq!(fs::read_to_string(config).unwrap(), original);
        assert_eq!(fs::read_to_string(nested_config).unwrap(), original);
    }

    #[tokio::test]
    async fn general_chat_reads_session_artifacts_without_exposing_config_aliases() {
        let mut fixture = DispatchFixture::new(ExecutionMode::Auto, 0, false);
        fixture.ctx.store = EventStore::default_in_workspace(&fixture.root).unwrap();
        let scratch = fixture.root.join(".lizi/scratch");
        fs::create_dir(&scratch).unwrap();
        fixture.ctx.sandbox = Arc::new(lizi_sandbox::LocalGuardedSandbox::new(
            SandboxPolicy::default_for_workspace(&scratch).unwrap(),
        ));
        let registry = ToolRegistry::with_general_tools();
        let id = fixture
            .ctx
            .store
            .save_artifact(&fixture.ctx.session_id, "visible artifact")
            .unwrap();
        let call = tool_call("read_artifact", json!({ "artifact_id": id }));
        let response = registry.dispatch(&call, &fixture.ctx).await;
        assert!(response.ok, "{}", response.content);
        assert!(response.content.contains("visible artifact"));

        let private = fixture.root.join(".lizi/config.json");
        fs::write(&private, "synthetic-private-marker").unwrap();
        let alias = fixture
            .ctx
            .store
            .artifacts_dir(&fixture.ctx.session_id)
            .join("alias.txt");
        fs::hard_link(private, alias).unwrap();
        let call = tool_call("read_artifact", json!({ "artifact_id": "alias" }));
        let response = registry.dispatch(&call, &fixture.ctx).await;
        assert!(!response.ok, "{}", response.content);
        assert!(response.content.contains("workspace path is private"));
        assert!(!response.content.contains("synthetic-private-marker"));
    }

    #[tokio::test]
    async fn git_tool_hides_private_paths_and_hard_links_from_status_and_diff() {
        let mut probe = std::process::Command::new("git");
        lizi_sandbox::strip_sensitive_process_env(&mut probe);
        if probe
            .arg("--version")
            .output()
            .is_err_and(|error| error.kind() == std::io::ErrorKind::NotFound)
        {
            return;
        }

        let mut fixture = DispatchFixture::new(ExecutionMode::Auto, 0, false);
        let workspace = fixture.root.join("subfolder");
        let private = workspace.join("nested/.LIZI/CONFIG.JSON");
        let public = workspace.join("example.txt");
        let alias = workspace.join("alias's copy.json");
        fs::create_dir_all(private.parent().unwrap()).unwrap();
        fs::write(&private, "synthetic-private-marker\n").unwrap();
        fs::hard_link(&private, &alias).unwrap();
        fs::write(&public, "visible-staged\n").unwrap();
        let run_git = |args: &[&str]| {
            let mut git = std::process::Command::new("git");
            lizi_sandbox::strip_sensitive_process_env(&mut git);
            let output = git
                .current_dir(&fixture.root)
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env(
                    "GIT_CONFIG_GLOBAL",
                    if cfg!(windows) { "NUL" } else { "/dev/null" },
                )
                .args(["-c", "core.fsmonitor=false", "-c", "core.autocrlf=false"])
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        run_git(&["init", "-q"]);
        run_git(&["add", "--force", "--", "subfolder"]);
        fixture.ctx.sandbox = Arc::new(lizi_sandbox::LocalGuardedSandbox::new(
            SandboxPolicy::default_for_workspace(&workspace).unwrap(),
        ));
        let registry = ToolRegistry::with_core_tools();

        for (staged, visible) in [(true, "visible-staged"), (false, "visible-working")] {
            if !staged {
                fs::write(&private, "synthetic-private-marker-working\n").unwrap();
                fs::write(&public, "visible-working\n").unwrap();
            }
            let diff = tool_call("git_status_diff", json!({ "staged": staged }));
            let result = registry.dispatch(&diff, &fixture.ctx).await;
            assert!(result.ok, "{}", result.content);
            assert!(result.content.contains(visible), "{}", result.content);
            assert!(!result.content.contains("synthetic-private-marker"));
            assert!(!result.content.contains("alias's copy.json"));
            assert!(!result.content.contains(".LIZI"));
        }
    }

    #[tokio::test]
    async fn dispatch_plan_blocks_shell_even_with_approval_and_preserves_reading() {
        let mut fixture = DispatchFixture::new(ExecutionMode::Plan, 0, false);
        let registry = ToolRegistry::with_core_tools();
        let command = tool_call("exec_cmd", json!({"command": "example"}));
        fixture.ctx.approved_calls.insert(command.id.clone());
        let blocked = registry.dispatch(&command, &fixture.ctx).await;
        assert!(!blocked.ok);
        assert!(blocked.content.contains("Plan mode"), "{}", blocked.content);
        assert_eq!(fixture.sandbox.executions.load(Ordering::Relaxed), 0);

        let read = tool_call("read_file", json!({"path": "attachment.txt"}));
        let result = registry.dispatch(&read, &fixture.ctx).await;
        assert!(result.ok, "{}", result.content);
        assert!(result.content.contains("sample attachment"));
    }

    #[tokio::test]
    async fn dispatch_ask_requires_approval_for_each_shell_and_mcp_call() {
        let mut fixture = DispatchFixture::new(ExecutionMode::Ask, 0, false);
        let mut registry = ToolRegistry::with_core_tools();
        registry.register(Arc::new(TestTool("mcp__test__tool")));
        let command = tool_call("exec_cmd", json!({"command": "example"}));
        let mut mcp = tool_call("mcp__test__tool", json!({}));
        mcp.id = "mcp_call".into();

        let blocked = registry.dispatch(&command, &fixture.ctx).await;
        assert!(!blocked.ok);
        assert!(blocked.content.contains("requires approval"));
        assert_eq!(fixture.sandbox.executions.load(Ordering::Relaxed), 0);

        fixture.ctx.approved_calls.insert(command.id.clone());
        assert!(registry.dispatch(&command, &fixture.ctx).await.ok);
        assert_eq!(fixture.sandbox.executions.load(Ordering::Relaxed), 1);
        assert!(!registry.dispatch(&mcp, &fixture.ctx).await.ok);

        fixture.ctx.approved_calls.insert(mcp.id.clone());
        let result = registry.dispatch(&mcp, &fixture.ctx).await;
        assert!(result.ok, "{}", result.content);
        assert_eq!(result.content, "extension executed");
    }

    #[tokio::test]
    async fn dispatch_general_chat_rejects_extensions_and_reserves_builtin_names() {
        let fixture = DispatchFixture::new(ExecutionMode::Auto, 0, false);
        let mut registry = ToolRegistry::with_general_tools();
        registry.register(Arc::new(TestTool("mcp__test__tool")));
        registry.register(Arc::new(TestTool("read_file")));
        assert!(!registry
            .specs()
            .iter()
            .any(|spec| spec.name.starts_with("mcp__")));

        for name in ["mcp__test__tool", "apply_patch"] {
            let blocked = registry
                .dispatch(&tool_call(name, json!({})), &fixture.ctx)
                .await;
            assert!(!blocked.ok);
            assert!(
                blocked.content.contains("General Chat"),
                "{}",
                blocked.content
            );
        }
        let read = tool_call("read_file", json!({"path": "attachment.txt"}));
        let result = registry.dispatch(&read, &fixture.ctx).await;
        assert!(result.ok, "{}", result.content);
        assert!(result.content.contains("sample attachment"));
    }

    #[tokio::test]
    async fn dispatch_blocks_denied_commands_in_auto_for_front_and_background_tools() {
        let fixture = DispatchFixture::new(ExecutionMode::Auto, 0, false);
        let registry = ToolRegistry::with_core_tools();
        for name in ["exec_cmd", "bg_exec"] {
            let call = tool_call(name, json!({"command": "blocked-marker"}));
            let blocked = registry.dispatch(&call, &fixture.ctx).await;
            assert!(!blocked.ok);
            assert!(blocked.content.contains("Hook blocked"));
            assert!(blocked
                .content
                .contains("sandbox policy blocked dangerous command"));
        }
        assert_eq!(fixture.sandbox.executions.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn terminal_input_requires_ask_approval_and_is_unavailable_in_plan_or_general_chat() {
        let mut fixture = DispatchFixture::new(ExecutionMode::Ask, 0, false);
        let core = ToolRegistry::with_core_tools();
        let general = ToolRegistry::with_general_tools();
        let input = "synthetic input that should not appear in tools results";
        let call = tool_call("bg_input", json!({"proc_id": "not-running", "text": input}));

        assert!(requires_approval("bg_input"));
        assert!(!is_read_only_tool("bg_input"));
        assert!(!general.specs().iter().any(|spec| spec.name == "bg_input"));

        let denied = core.dispatch(&call, &fixture.ctx).await;
        assert!(!denied.ok);
        assert!(
            denied.content.contains("requires approval"),
            "{}",
            denied.content
        );
        assert!(!denied.content.contains(input));

        fixture.ctx.execution_mode = ExecutionMode::Plan;
        fixture.ctx.approved_calls.insert(call.id.clone());
        let denied = core.dispatch(&call, &fixture.ctx).await;
        assert!(!denied.ok);
        assert!(denied.content.contains("Plan mode"), "{}", denied.content);
        assert!(!denied.content.contains(input));

        fixture.ctx.execution_mode = ExecutionMode::Auto;
        let denied = general.dispatch(&call, &fixture.ctx).await;
        assert!(!denied.ok);
        assert!(
            denied.content.contains("General Chat"),
            "{}",
            denied.content
        );
        assert!(!denied.content.contains(input));
    }

    #[tokio::test]
    async fn terminal_tools_require_backend_support_for_host_processes() {
        let fixture = DispatchFixture::new(ExecutionMode::Auto, 0, false);
        let registry = ToolRegistry::with_core_tools();
        let calls = [
            tool_call("bg_exec", json!({"command": "echo fixture"})),
            tool_call("bg_exec", json!({"command": "echo fixture", "pty": true})),
            tool_call(
                "bg_input",
                json!({"proc_id": "not-running", "text": "fixture"}),
            ),
        ];
        for call in calls {
            let result = registry.dispatch(&call, &fixture.ctx).await;
            assert!(!result.ok);
            assert!(
                result.content.contains("Use exec_cmd instead"),
                "{}",
                result.content
            );
        }
        assert!(!registry.has_running_processes(&fixture.root).await);
    }

    #[tokio::test]
    async fn terminal_flags_require_booleans_and_input_requires_text_or_enter() {
        let mut fixture = DispatchFixture::new(ExecutionMode::Auto, 0, false);
        fixture.ctx.sandbox = Arc::new(lizi_sandbox::LocalGuardedSandbox::new(
            fixture.sandbox.policy.clone(),
        ));
        let registry = ToolRegistry::with_core_tools();
        for (name, arguments, expected_error) in [
            (
                "bg_exec",
                json!({"command": "echo fixture", "pty": "true"}),
                "'pty' must be a boolean",
            ),
            (
                "bg_input",
                json!({"proc_id": "not-running", "text": "fixture", "append_enter": 1}),
                "'append_enter' must be a boolean",
            ),
            (
                "bg_input",
                json!({"proc_id": "not-running", "text": ""}),
                "Provide text or set append_enter",
            ),
        ] {
            let result = registry
                .dispatch(&tool_call(name, arguments), &fixture.ctx)
                .await;
            assert!(!result.ok);
            assert!(
                result.content.contains(expected_error),
                "{}",
                result.content
            );
        }
        assert!(!registry.has_running_processes(&fixture.root).await);
    }

    #[tokio::test]
    async fn exec_cmd_reports_exit_failure_and_timeout_with_captured_output() {
        let registry = ToolRegistry::with_core_tools();
        let call = tool_call("exec_cmd", json!({"command": "example"}));
        for (exit_code, timed_out, ok) in [(0, false, true), (7, false, false), (0, true, false)] {
            let fixture = DispatchFixture::new(ExecutionMode::Auto, exit_code, timed_out);
            let result = registry.dispatch(&call, &fixture.ctx).await;
            assert_eq!(result.ok, ok, "{}", result.content);
            assert!(result.content.contains(&format!("exit_code: {exit_code}")));
            assert!(result.content.contains(&format!("timed_out: {timed_out}")));
            assert!(result.content.contains("captured stdout"));
            assert!(result.content.contains("captured stderr"));
        }
    }

    #[tokio::test]
    async fn apply_patch_rejects_ambiguous_legacy_target_and_accepts_unique_context() {
        let fixture = DispatchFixture::new(ExecutionMode::Auto, 0, false);
        let registry = ToolRegistry::with_core_tools();
        let path = fixture.root.join("settings.txt");
        let original = "[A]\nflag=0\n[B]\nflag=0\n";
        fs::write(&path, original).unwrap();

        let ambiguous = tool_call(
            "apply_patch",
            json!({
                "path": "settings.txt", "target": "flag=0", "replacement": "flag=1"
            }),
        );
        let result = registry.dispatch(&ambiguous, &fixture.ctx).await;
        assert!(!result.ok);
        assert!(result.content.contains("2 matches"), "{}", result.content);
        assert!(result.content.contains("lines 2-2"), "{}", result.content);
        assert!(result.content.contains("lines 4-4"), "{}", result.content);
        assert_eq!(fs::read_to_string(&path).unwrap(), original);

        let unique = tool_call(
            "apply_patch",
            json!({
                "path": "settings.txt", "target": "[B]\nflag=0", "replacement": "[B]\nflag=1"
            }),
        );
        let result = registry.dispatch(&unique, &fixture.ctx).await;
        assert!(result.ok, "{}", result.content);
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            "[A]\nflag=0\n[B]\nflag=1\n"
        );
    }

    #[tokio::test]
    async fn apply_patch_validates_every_edit_against_original_before_writing() {
        let fixture = DispatchFixture::new(ExecutionMode::Auto, 0, false);
        let registry = ToolRegistry::with_core_tools();
        let path = fixture.root.join("settings.txt");
        let original = "first=1\nmiddle=2\nlast=3\n";
        fs::write(&path, original).unwrap();

        let missing = tool_call(
            "apply_patch",
            json!({
                "path": "settings.txt",
                "edits": [
                    {"target": "first=1", "replacement": "first=9"},
                    {"target": "first=9", "replacement": "first=10"}
                ]
            }),
        );
        let result = registry.dispatch(&missing, &fixture.ctx).await;
        assert!(!result.ok);
        assert!(result.content.contains("not found"), "{}", result.content);
        assert_eq!(fs::read_to_string(&path).unwrap(), original);

        let overlap = tool_call(
            "apply_patch",
            json!({
                "path": "settings.txt",
                "edits": [
                    {"target": "first=1\nmiddle=2", "replacement": "first=9\nmiddle=2"},
                    {"target": "middle=2", "replacement": "middle=8"}
                ]
            }),
        );
        let result = registry.dispatch(&overlap, &fixture.ctx).await;
        assert!(!result.ok);
        assert!(result.content.contains("overlap"), "{}", result.content);
        assert_eq!(fs::read_to_string(&path).unwrap(), original);

        let valid = tool_call(
            "apply_patch",
            json!({
                "path": "settings.txt",
                "edits": [
                    {"target": "last=3", "replacement": "last=8"},
                    {"target": "first=1", "replacement": "first=9"}
                ]
            }),
        );
        let result = registry.dispatch(&valid, &fixture.ctx).await;
        assert!(result.ok, "{}", result.content);
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            "first=9\nmiddle=2\nlast=8\n"
        );
    }

    #[tokio::test]
    async fn apply_patch_preserves_bom_crlf_and_untouched_mixed_line_endings() {
        let fixture = DispatchFixture::new(ExecutionMode::Auto, 0, false);
        let registry = ToolRegistry::with_core_tools();
        let path = fixture.root.join("settings.txt");
        fs::write(
            &path,
            "\u{feff}# 中文说明\r\nset=old\r\n# 保留 LF\nlast=1\r\n",
        )
        .unwrap();

        let read = tool_call("read_file", json!({"path": "settings.txt"}));
        let result = registry.dispatch(&read, &fixture.ctx).await;
        assert!(result.ok, "{}", result.content);
        assert!(result.content.contains("    1 | # 中文说明\n"));

        let edit = tool_call(
            "apply_patch",
            json!({
                "path": "settings.txt",
                "target": "# 中文说明\nset=old",
                "replacement": "# 中文说明\nset=new\nmore=2"
            }),
        );
        let result = registry.dispatch(&edit, &fixture.ctx).await;
        assert!(result.ok, "{}", result.content);
        assert_eq!(
            fs::read(path).unwrap(),
            "\u{feff}# 中文说明\r\nset=new\r\nmore=2\r\n# 保留 LF\nlast=1\r\n".as_bytes()
        );
    }

    #[tokio::test]
    async fn apply_patch_rejects_manual_changes_after_session_reload_until_reread() {
        let mut fixture = DispatchFixture::new(ExecutionMode::Auto, 0, false);
        let session = &fixture.ctx.session_id;
        let store = &fixture.ctx.store;
        fs::create_dir_all(store.session_dir(session)).unwrap();
        fixture.ctx.versions = FileVersionTracker::for_session(store, session).unwrap();
        let registry = ToolRegistry::with_core_tools();
        let path = fixture.root.join("settings.txt");
        fs::write(&path, "# old comment\nsetting=value\n").unwrap();

        let read = tool_call("read_file", json!({"path": "settings.txt"}));
        let result = registry.dispatch(&read, &fixture.ctx).await;
        assert!(result.ok, "{}", result.content);
        assert!(!result.content.contains("Warning"), "{}", result.content);

        fixture.ctx.versions = FileVersionTracker::default();
        fixture.ctx.versions = FileVersionTracker::for_session(store, session).unwrap();
        let manual = "# manual comment\nsetting=value\n";
        fs::write(&path, manual).unwrap();
        let edit = tool_call(
            "apply_patch",
            json!({
                "path": "settings.txt", "target": "setting=value", "replacement": "setting=next"
            }),
        );
        let result = registry.dispatch(&edit, &fixture.ctx).await;
        assert!(!result.ok);
        assert!(
            result.content.contains("file version conflict"),
            "{}",
            result.content
        );
        assert!(
            result.content.contains("# manual comment"),
            "{}",
            result.content
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), manual);

        let result = registry.dispatch(&read, &fixture.ctx).await;
        assert!(result.ok, "{}", result.content);
        assert!(!result.content.contains("Warning"), "{}", result.content);
        let result = registry.dispatch(&edit, &fixture.ctx).await;
        assert!(result.ok, "{}", result.content);
        assert_eq!(
            fs::read_to_string(path).unwrap(),
            "# manual comment\nsetting=next\n"
        );
    }

    #[tokio::test]
    async fn apply_patch_reports_overlapping_occurrences_inside_the_same_line() {
        let fixture = DispatchFixture::new(ExecutionMode::Auto, 0, false);
        let registry = ToolRegistry::with_core_tools();
        let path = fixture.root.join("settings.txt");
        fs::write(&path, "aaaa\n").unwrap();
        let call = tool_call(
            "apply_patch",
            json!({
                "path": "settings.txt", "target": "aaa", "replacement": "x"
            }),
        );
        let result = registry.dispatch(&call, &fixture.ctx).await;
        assert!(!result.ok);
        assert!(result.content.contains("2 matches"), "{}", result.content);
        assert_eq!(fs::read_to_string(path).unwrap(), "aaaa\n");
    }

    #[tokio::test]
    async fn apply_patch_full_content_can_create_nested_file_and_record_post_write_version() {
        let fixture = DispatchFixture::new(ExecutionMode::Auto, 0, false);
        let registry = ToolRegistry::with_core_tools();
        let create = tool_call(
            "apply_patch",
            json!({
                "path": "nested/folder/settings.txt", "full_content": "value=1\n"
            }),
        );
        let result = registry.dispatch(&create, &fixture.ctx).await;
        assert!(result.ok, "{}", result.content);
        let path = fixture.root.join("nested/folder/settings.txt");
        assert_eq!(fs::read_to_string(&path).unwrap(), "value=1\n");
        fs::write(&path, "value=2\n").unwrap();

        let repeat = registry.dispatch(&create, &fixture.ctx).await;
        assert!(!repeat.ok);
        assert!(
            repeat.content.contains("file version conflict"),
            "{}",
            repeat.content
        );
        assert_eq!(fs::read_to_string(path).unwrap(), "value=2\n");
    }

    #[test]
    fn html_to_text_strips_scripts_styles_and_tags_cleanly() {
        let html = r#"
            <!DOCTYPE html>
            <html>
            <head>
                <title>Test Page</title>
                <style>body { color: red; } .hidden { display: none; }</style>
                <script type="text/javascript">
                    console.log("should not appear");
                    var x = 1 < 2;
                </script>
            </head>
            <body>
                <!-- secret comment -->
                <h1>Welcome to Lizi</h1>
                <p>Hello <b>world</b> &amp; friends! Price: &lt;$10&gt; &quot;quoted&quot;&#39;s</p>
                <div>Line   with    extra   spaces<br/>Second line</div>
            </body>
            </html>
        "#;

        let text = html_to_text(html);
        assert!(text.contains("Test Page"));
        assert!(text.contains("Welcome to Lizi"));
        assert!(text.contains("Hello world & friends! Price: <$10> \"quoted\"'s"));
        assert!(text.contains("Line with extra spaces"));
        assert!(text.contains("Second line"));
        assert!(!text.contains("color: red"));
        assert!(!text.contains("should not appear"));
        assert!(!text.contains("secret comment"));
        assert!(!text.contains("<h1>"));
        assert!(!text.contains("<b>"));
    }

    #[test]
    fn core_registry_includes_all_core_and_new_tools() {
        let reg = ToolRegistry::with_core_tools();
        let names: Vec<String> = reg.specs().into_iter().map(|s| s.name).collect();
        for expected in [
            "read_file",
            "apply_patch",
            "search_files",
            "exec_cmd",
            "read_artifact",
            "web_fetch",
            "bg_exec",
            "bg_input",
            "bg_logs",
            "bg_stop",
            "web_search",
            "git_status_diff",
            "browser_run",
        ] {
            assert!(
                names.contains(&expected.to_string()),
                "missing expected tool '{}' in {:?}",
                expected,
                names
            );
        }
    }

    #[test]
    fn parse_ddg_lite_results_extracts_clean_entries() {
        let sample_html = r#"
        <table>
          <tr>
            <td valign="top">1.&nbsp;</td>
            <td>
              <a rel="nofollow" href="//duckduckgo.com/l/?uddg=https%3A%2F%2Fdoc.rust-lang.org%2Fbook%2F&amp;rut=123" class='result-link'>The Rust &amp; Cargo <b>Book</b></a>
            </td>
          </tr>
          <tr>
            <td>&nbsp;</td>
            <td class='result-snippet'>Learn <b>Rust</b> systems programming &amp; memory safety.</td>
          </tr>
          <tr>
            <td valign="top">2.&nbsp;</td>
            <td>
              <a rel="nofollow" href="https://duckduckgo.com/y.js?ad_provider=bing" class="result-link">Sponsored Ad</a>
            </td>
          </tr>
          <tr>
            <td valign="top">3.&nbsp;</td>
            <td>
              <a class="result-link" rel="nofollow" href="https://tokio.rs/tokio/tutorial">Tokio Tutorial</a>
            </td>
          </tr>
          <tr>
            <td>&nbsp;</td>
            <td class="result-snippet">Async runtime for reliable network applications.</td>
          </tr>
          <tr>
            <td valign="top">4.&nbsp;</td>
            <td>
              <a class="result-link" href="https://example.com/third">Third Result</a>
            </td>
          </tr>
        </table>
        "#;

        let results = parse_ddg_lite_results(sample_html, 2);
        assert_eq!(results.len(), 2);

        assert_eq!(results[0].title, "The Rust & Cargo Book");
        assert_eq!(results[0].url, "https://doc.rust-lang.org/book/");
        assert_eq!(
            results[0].snippet,
            "Learn Rust systems programming & memory safety."
        );

        assert_eq!(results[1].title, "Tokio Tutorial");
        assert_eq!(results[1].url, "https://tokio.rs/tokio/tutorial");
        assert_eq!(
            results[1].snippet,
            "Async runtime for reliable network applications."
        );
    }

    #[test]
    fn validate_public_http_url_blocks_ssrf_targets_and_allows_public_urls() {
        assert!(validate_public_http_url("https://example.com/docs").is_ok());
        assert!(validate_public_http_url("http://93.184.216.34:8080/test").is_ok());

        for blocked in [
            "http://127.0.0.1:7860/api/config",
            "http://localhost:7860/",
            "http://foo.localhost/secret",
            "http://[::1]:7860/api/config",
            "http://169.254.169.254/latest/meta-data/",
            "http://10.0.0.1/internal",
            "http://192.168.1.1/admin",
            "http://172.16.0.5/api",
            "http://metadata.google.internal/computeMetadata/v1/",
            "file:///etc/passwd",
        ] {
            assert!(
                validate_public_http_url(blocked).is_err(),
                "expected '{}' to be blocked by SSRF guard",
                blocked
            );
        }
    }
}

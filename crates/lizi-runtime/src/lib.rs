use anyhow::Result;
use chrono::Utc;
use futures_util::future::join_all;
use lizi_context::{ContextCompiler, RepoMap};
use lizi_llm::{CompletionOptions, LlmProvider};
use lizi_protocol::{
    new_id, ApprovalDecision, EventId, EventKind, ExecutionMode, ImageAttachment, Message, ReasoningEffort,
    Role, SessionId, SessionKind, SessionMeta, ToolCall, ToolResult, ToolSpec, TraceEvent, TurnStatus, Usage,
};
use lizi_sandbox::{CheckpointManager, SandboxBackend};
use lizi_store::EventStore;
use lizi_tools::{is_read_only_tool, requires_approval, ToolContext, ToolRegistry};

mod budget;
mod compaction;
mod loop_exec;
mod memory;
mod permissions;
mod progress;
mod subagent;
mod verifier;
use serde_json::json;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;
use tokio::sync::{broadcast, oneshot, Notify};
use verifier::Verification;

pub const DEFAULT_SYSTEM_PROMPT: &str = "\
You are Lizi, a disciplined engineering agent running inside Lizi Harness.
Principles:
1. Inspect files before editing; never guess file contents.
2. Make minimal, surgical edits with `apply_patch` and verify changes with `exec_cmd` when appropriate.
3. Keep tool outputs concise; if an output is offloaded to an artifact, use `read_artifact` on demand.
4. Provide a clear, structured Markdown summary of what you verified once done.";

const MAX_SUBAGENT_DEPTH: usize = 1;

pub fn spawn_subagent_spec() -> ToolSpec {
    ToolSpec {
        name: "spawn_subagent".into(),
        description: "Spawn an isolated child subagent with a fresh context window to investigate or perform a focused subtask, returning only a concise summary to the parent. Parallel batches are read-only. Submit a writable child separately and wait for completion.".into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "task": {
                    "type": "string",
                    "description": "Self-contained task instruction for the child subagent"
                },
                "read_only": {
                    "type": "boolean",
                    "description": "Whether the subagent runs in read-only Plan mode (default true). Set false only when file edits or shell commands are needed."
                }
            },
            "required": ["task"]
        }),
    }
}

pub fn save_memory_spec() -> ToolSpec {
    ToolSpec {
        name: "save_memory".into(),
        description: "Persist a durable cross-session memory (preference, architecture rule, pitfall, or fact) to the EventStore and pin it in the current working set.".into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "scope": {
                    "type": "string",
                    "enum": ["project", "global"],
                    "description": "Memory scope: 'project' (default) or 'global'"
                },
                "category": {
                    "type": "string",
                    "description": "Category such as 'preference', 'architecture', 'pitfall', or 'fact' (default 'fact')"
                },
                "content": {
                    "type": "string",
                    "description": "Concise, self-contained knowledge to remember across sessions"
                },
                "tags": {
                    "type": "array",
                    "items": { "type": "string" },
                    "description": "Optional search tags"
                }
            },
            "required": ["content"]
        }),
    }
}

pub fn recall_memory_spec() -> ToolSpec {
    ToolSpec {
        name: "recall_memory".into(),
        description: "Search persisted cross-session memories by keyword, category, or tag.".into(),
        input_schema: json!({
            "type": "object",
            "properties": {
                "query": {
                    "type": "string",
                    "description": "Search query string (empty returns all saved memories)"
                }
            },
            "required": ["query"]
        }),
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    const SUFFIX: &str = "\n... [truncated]";
    let keep = max_chars.saturating_sub(SUFFIX.chars().count());
    let prefix: String = text.chars().take(keep).collect();
    format!("{}{}", prefix, SUFFIX)
}

fn format_verifier_output(output: &lizi_sandbox::ExecOutput) -> String {
    let mut parts = Vec::new();
    if output.timed_out {
        parts.push("Command timed out after 60s.".to_string());
    } else if output.exit_code != 0 {
        parts.push(format!("exit_code={}", output.exit_code));
    }
    if !output.stdout.trim().is_empty() {
        parts.push(format!("STDOUT:\n{}", output.stdout.trim()));
    }
    if !output.stderr.trim().is_empty() {
        parts.push(format!("STDERR:\n{}", output.stderr.trim()));
    }
    if parts.is_empty() {
        parts.push(format!("exit_code={}", output.exit_code));
    }
    truncate_chars(&parts.join("\n"), 3000)
}

#[derive(Debug, Clone)]
pub struct BudgetConfig {
    pub max_steps: usize,
    pub max_cost_usd: f64,
    pub max_context_tokens: usize,
    pub max_inline_tool_bytes: usize,
}

impl Default for BudgetConfig {
    fn default() -> Self {
        Self {
            max_steps: 20,
            max_cost_usd: 2.0,
            max_context_tokens: 64_000,
            max_inline_tool_bytes: 4096,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct TurnOptions {
    pub reasoning_effort: ReasoningEffort,
    pub execution_mode: ExecutionMode,
    pub images: Vec<ImageAttachment>,
    pub verify_command: Option<String>,
}

/// Live runtime control handle supporting instant Abort, Mid-Turn Steering (插话纠偏),
/// and interactive Human-in-the-Loop Tool Approvals.
#[derive(Clone, Default)]
pub struct RunControl {
    shared_budget: budget::SharedBudget,
    cancelled: Arc<AtomicBool>,
    cancel_notify: Arc<Notify>,
    steer_queue: Arc<Mutex<VecDeque<String>>>,
    pending_approvals: Arc<Mutex<HashMap<String, oneshot::Sender<ApprovalDecision>>>>,
    session_allowed_tools: Arc<Mutex<HashSet<String>>>,
}

impl RunControl {
    pub fn new() -> Self {
        Self::default()
    }

    fn for_child(&self, unassigned: usize) -> Self {
        Self {
            shared_budget: self.shared_budget.reserve(unassigned),
            steer_queue: Arc::default(),
            ..self.clone()
        }
    }

    pub fn abort(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.cancel_notify.notify_waiters();
    }

    pub fn is_aborted(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub fn steer(&self, message: impl Into<String>) {
        if let Ok(mut q) = self.steer_queue.lock() {
            q.push_back(message.into());
        }
    }

    pub fn drain_steers(&self) -> Vec<String> {
        if let Ok(mut q) = self.steer_queue.lock() {
            q.drain(..).collect()
        } else {
            Vec::new()
        }
    }

    pub async fn wait_abort(&self) {
        let notified = self.cancel_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if !self.is_aborted() {
            notified.await;
        }
    }

    pub fn register_approval(&self, request_id: impl Into<String>) -> oneshot::Receiver<ApprovalDecision> {
        let (tx, rx) = oneshot::channel();
        if let Ok(mut map) = self.pending_approvals.lock() {
            map.insert(request_id.into(), tx);
        }
        rx
    }

    /// Closed approval receivers map to Deny. A disconnected UI must not leave
    /// this turn (or any of its children) waiting for a decision forever.
    pub fn deny_pending_approvals(&self) {
        if let Ok(mut pending) = self.pending_approvals.lock() {
            pending.clear();
        }
    }

    pub fn cancel_approval(&self, request_id: &str) {
        if let Ok(mut map) = self.pending_approvals.lock() {
            map.remove(request_id);
        }
    }

    pub fn resolve_approval(&self, request_id: &str, decision: ApprovalDecision) -> bool {
        let sender = self
            .pending_approvals
            .lock()
            .ok()
            .and_then(|mut map| map.remove(request_id));
        match sender {
            Some(tx) => tx.send(decision).is_ok(),
            None => false,
        }
    }

    pub fn is_tool_session_allowed(&self, tool_name: &str) -> bool {
        self.session_allowed_tools
            .lock()
            .map(|set| set.contains(tool_name))
            .unwrap_or(false)
    }

    pub fn allow_tool_for_session(&self, tool_name: &str) {
        if let Ok(mut set) = self.session_allowed_tools.lock() {
            set.insert(tool_name.to_string());
        }
    }
}

#[derive(Debug, Clone)]
pub struct TurnOutcome {
    pub status: TurnStatus,
    pub verification_failure: Option<String>,
    pub session_id: SessionId,
    pub final_answer: String,
    pub steps: usize,
    pub total_usage: Usage,
    pub budget_stopped: bool,
    pub aborted: bool,
}

/// Used by both frontends: a successful restore is always followed by a trace event.
pub fn rewind_session(store: &EventStore, session_id: &str, checkpoint_id: &str) -> Result<usize> {
    let _writer = store.try_writer()?;
    let events = store.load_events(session_id)?;
    let parent = events.last().map(|e| e.event_id.clone());
    let restored = CheckpointManager::new(store.checkpoints_dir(session_id)).rewind(checkpoint_id)?;
    store
        .append(&TraceEvent::new(
            session_id,
            parent,
            EventKind::CheckpointRewound {
                checkpoint_id: checkpoint_id.to_string(),
                restored_files: restored,
            },
        ))
        .map_err(|e| {
            anyhow::anyhow!(
                "已恢复 {} 个文件，但未能写入回退记录，勿重复回退：{}",
                restored,
                e
            )
        })?;
    Ok(restored)
}

/// Headless Agent Execution Kernel:
/// - Writes every transition as an immutable TraceEvent to EventStore
/// - Broadcasts live events (incl. text + reasoning deltas) on a decoupled channel
/// - Enforces Cache-First Context Compilation, Semantic Auto-Compaction, Interactive Tool Approvals,
///   Parallel Read-Only Tool Execution, Isolated Subagents, Checkpoints, Abort & Mid-Turn Steer
pub struct LiziRuntime {
    pub session_id: SessionId,
    last_event_id: Option<EventId>,
    store: EventStore,
    context: ContextCompiler,
    provider: Arc<dyn LlmProvider>,
    tools: Arc<ToolRegistry>,
    sandbox: Arc<dyn SandboxBackend>,
    versions: lizi_tools::FileVersionTracker,
    checkpoints: CheckpointManager,
    budget: BudgetConfig,
    events_tx: broadcast::Sender<TraceEvent>,
    approval_forward: Option<broadcast::Sender<TraceEvent>>,
    total_usage: Usage,
    depth: usize,
    repo_map_enabled: bool,
    repo_map_scanned: bool,
}

impl LiziRuntime {
    pub fn start_new(
        workspace: PathBuf,
        store: EventStore,
        provider: Arc<dyn LlmProvider>,
        tools: Arc<ToolRegistry>,
        sandbox: Arc<dyn SandboxBackend>,
        budget: BudgetConfig,
        system_prompt: Option<String>,
    ) -> Result<Self> {
        Self::start_new_with_kind(
            workspace,
            store,
            provider,
            tools,
            sandbox,
            budget,
            system_prompt,
            SessionKind::Chat,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn start_new_with_kind(
        workspace: PathBuf,
        store: EventStore,
        provider: Arc<dyn LlmProvider>,
        tools: Arc<ToolRegistry>,
        sandbox: Arc<dyn SandboxBackend>,
        budget: BudgetConfig,
        system_prompt: Option<String>,
        kind: SessionKind,
    ) -> Result<Self> {
        let session_id = new_id("ses");
        let (events_tx, _) = broadcast::channel(1024);
        let checkpoints = CheckpointManager::new(store.checkpoints_dir(&session_id));
        let versions = lizi_tools::FileVersionTracker::for_session(&store, &session_id)?;

        store.save_meta(
            &session_id,
            &SessionMeta {
                title: "新会话".into(),
                kind,
                archived: false,
                pinned: false,
                updated_at: Utc::now(),
            },
        )?;

        let mut context = ContextCompiler::new(
            system_prompt.unwrap_or_else(|| DEFAULT_SYSTEM_PROMPT.to_string()),
            budget.max_context_tokens,
        );
        context.load_project_memory(&workspace);
        context.load_workspace_skills(&workspace);
        context.load_long_term_memories(&store.load_memories());

        let mut rt = Self {
            session_id: session_id.clone(),
            last_event_id: None,
            store,
            context,
            provider,
            tools,
            sandbox,
            versions,
            checkpoints,
            budget,
            events_tx,
            approval_forward: None,
            total_usage: Usage::default(),
            depth: 0,
            repo_map_enabled: false,
            repo_map_scanned: false,
        };

        rt.emit(EventKind::SessionStarted {
            provider: rt.provider.provider_name().to_string(),
            model: rt.provider.model_name().to_string(),
            workspace: workspace.to_string_lossy().to_string(),
            forked_from: None,
        })?;

        Ok(rt)
    }

    /// Resume an existing or forked session cleanly by replaying its immutable EventStore trace.
    pub fn resume(
        session_id: SessionId,
        store: EventStore,
        provider: Arc<dyn LlmProvider>,
        tools: Arc<ToolRegistry>,
        sandbox: Arc<dyn SandboxBackend>,
        budget: BudgetConfig,
        system_prompt: Option<String>,
    ) -> Result<Self> {
        let history = store.load_events(&session_id)?;
        let (events_tx, _) = broadcast::channel(1024);
        let checkpoints = CheckpointManager::new(store.checkpoints_dir(&session_id));
        let versions = lizi_tools::FileVersionTracker::for_session(&store, &session_id)?;
        let workspace_from_trace = history.iter().find_map(|ev| match &ev.kind {
            EventKind::SessionStarted { workspace, .. } if !workspace.trim().is_empty() => {
                Some(PathBuf::from(workspace))
            }
            _ => None,
        });
        let workspace = workspace_from_trace
            .filter(|p| p.exists())
            .unwrap_or_else(|| sandbox.policy().workspace_root.clone());

        let mut context = ContextCompiler::new(
            system_prompt.unwrap_or_else(|| DEFAULT_SYSTEM_PROMPT.to_string()),
            budget.max_context_tokens,
        );
        context.load_project_memory(&workspace);
        context.load_workspace_skills(&workspace);
        let memories = store.load_memories();
        let saved_here: HashSet<&str> = history
            .iter()
            .filter_map(|ev| match &ev.kind {
                EventKind::MemorySaved { entry_id, .. } => Some(entry_id.as_str()),
                _ => None,
            })
            .collect();
        let at_start = memories
            .iter()
            .filter(|m| !saved_here.contains(m.id.as_str()))
            .cloned()
            .collect::<Vec<_>>();
        context.load_long_term_memories(&at_start);
        let mut total_usage = Usage::default();
        let mut last_event_id = None;

        for ev in &history {
            last_event_id = Some(ev.event_id.clone());
            match &ev.kind {
                EventKind::ConstraintPinned { constraint } => context.pin_constraint(constraint),
                EventKind::UserMessage { content, attachments } => {
                    let (images, missing) = store.load_attachments(&session_id, attachments);
                    let mut text = content.clone();
                    for _ in 0..missing {
                        text.push_str("\n[历史图片附件已不可用]");
                    }
                    context.push_message(Message::user_with_images(text, images));
                }
                EventKind::UserSteered { content } => context.push_message(Message::user(content)),
                EventKind::MemorySaved { entry_id, .. } => {
                    if let Some(entry) = memories.iter().find(|entry| &entry.id == entry_id) {
                        context.append_dynamic_memory(&format!(
                            "[{}/{}] {}",
                            entry.scope, entry.category, entry.content
                        ));
                    }
                }
                EventKind::AuxiliaryUsageRecorded { usage, .. } => total_usage.add(usage),
                EventKind::LlmResponse {
                    content,
                    tool_calls,
                    usage,
                    ..
                } => {
                    total_usage.add(usage);
                    context.push_message(Message::assistant(content, tool_calls.clone()));
                }
                EventKind::ToolCallCompleted { result } => {
                    context.push_tool_result(result);
                }
                EventKind::CompactionPerformed {
                    dropped_messages,
                    summary,
                } => {
                    context.replay_compaction(*dropped_messages, summary.clone());
                }
                _ => {}
            }
        }

        Ok(Self {
            session_id,
            last_event_id,
            store,
            context,
            provider,
            tools,
            sandbox,
            versions,
            checkpoints,
            budget,
            events_tx,
            approval_forward: None,
            total_usage,
            depth: 0,
            repo_map_enabled: false,
            repo_map_scanned: false,
        })
    }

    /// Request a repository map for a top-level turn. The scan is deferred until the turn starts.
    pub fn with_repo_map(mut self, enabled: bool) -> Self {
        self.repo_map_enabled = enabled;
        self
    }

    async fn prepare_repo_map(&mut self) {
        if !self.repo_map_enabled || self.depth > 0 {
            if self.repo_map_scanned {
                self.context.set_repo_map(None);
                self.repo_map_scanned = false;
            }
            return;
        }
        if self.repo_map_scanned {
            return;
        }
        let workspace = self.sandbox.policy().workspace_root.clone();
        let budget = self.context.repo_map_budget();
        let map = tokio::task::spawn_blocking(move || RepoMap::build(&workspace, budget))
            .await
            .ok()
            .flatten();
        self.context.set_repo_map(map);
        self.repo_map_scanned = true;
    }
    pub fn depth(&self) -> usize {
        self.depth
    }

    pub fn with_depth(mut self, depth: usize) -> Self {
        self.depth = depth;
        self
    }

    pub fn subscribe(&self) -> broadcast::Receiver<TraceEvent> {
        self.events_tx.subscribe()
    }

    pub fn pin_constraint(&mut self, constraint: impl Into<String>) -> Result<()> {
        let c = constraint.into();
        self.context.pin_constraint(c.clone());
        self.emit(EventKind::ConstraintPinned { constraint: c })?;
        Ok(())
    }

    pub fn rewind(&mut self, checkpoint_id: &str) -> Result<usize> {
        let _writer = self.store.try_writer()?;
        let restored = self.checkpoints.rewind(checkpoint_id)?;
        self.emit(EventKind::CheckpointRewound {
            checkpoint_id: checkpoint_id.to_string(),
            restored_files: restored,
        })?;
        Ok(restored)
    }

    fn emit(&mut self, kind: EventKind) -> Result<EventId> {
        let ev = TraceEvent::new(&self.session_id, self.last_event_id.clone(), kind);
        self.store.append(&ev)?;
        self.last_event_id = Some(ev.event_id.clone());
        if matches!(
            ev.kind,
            EventKind::ToolApprovalRequested { .. } | EventKind::ToolApprovalResolved { .. }
        ) {
            if let Some(parent) = &self.approval_forward {
                let _ = parent.send(ev.clone());
            }
        }
        let _ = self.events_tx.send(ev.clone());
        Ok(ev.event_id)
    }

    fn record_auxiliary_usage(&mut self, source: String, usage: Usage) -> Result<()> {
        self.total_usage.add(&usage);
        self.emit(EventKind::AuxiliaryUsageRecorded { source, usage })?;
        Ok(())
    }

    fn record_tool_result(&mut self, mut result: ToolResult) -> Result<()> {
        // Native tools normally offload in ToolRegistry. Virtual tools and children
        // return to the same code path so their long output stays addressable too.
        if result.artifact_id.is_none() && result.content.len() > self.budget.max_inline_tool_bytes {
            let id = self.store.save_artifact(&self.session_id, &result.content)?;
            result.content = format!(
                "{}\n[Full output: artifact_id={id}]",
                truncate_chars(&result.content, self.budget.max_inline_tool_bytes / 2)
            );
            result.truncated = true;
            result.artifact_id = Some(id);
        }
        self.context.push_tool_result(&result);
        self.emit(EventKind::ToolCallCompleted { result })?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;

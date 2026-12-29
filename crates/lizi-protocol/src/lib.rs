use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

pub type SessionId = String;
pub type EventId = String;

pub fn new_id(prefix: &str) -> String {
    let raw = Uuid::new_v4().simple().to_string();
    format!("{}_{}", prefix, &raw[..12])
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEffort {
    #[default]
    Off,
    Low,
    Medium,
    High,
    #[serde(rename = "xhigh", alias = "x_high", alias = "ultra")]
    XHigh,
    #[serde(rename = "max")]
    Max,
}

/// Controls both response verbosity and UI presentation density (`concise` | `balanced` | `detailed`).
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum OutputDetail {
    Concise,
    #[default]
    Balanced,
    Detailed,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum ExecutionMode {
    /// Prompt user before executing mutating tools (`apply_patch`, `exec_cmd`, MCP)
    #[default]
    Ask,
    Auto,
    /// Read-only planning mode (no file edits or shell commands)
    Plan,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum SandboxMode {
    LocalGuarded,
    #[default]
    #[serde(alias = "docker")]
    OsNative,
    /// Explicit local opt-in only. Never selected as a fallback for a failed sandbox.
    TrustedLocal,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalDecision {
    AllowOnce,
    AllowSession,
    Deny,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "snake_case")]
pub enum SessionKind {
    #[default]
    Chat,
    #[serde(alias = "eval")]
    Internal,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MemoryEntry {
    pub id: String,
    /// "global" | "project"
    pub scope: String,
    /// e.g. "preference" | "architecture" | "pitfall" | "fact"
    pub category: String,
    pub content: String,
    #[serde(default)]
    pub tags: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default = "memory_enabled")]
    pub enabled: bool,
    #[serde(default)]
    pub draft: bool,
    #[serde(default)]
    pub source: String,
    #[serde(default)]
    pub source_session_id: Option<String>,
    #[serde(default)]
    pub source_event_id: Option<String>,
    #[serde(default)]
    pub source_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub expires_at: Option<DateTime<Utc>>,
}

fn memory_enabled() -> bool {
    true
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMeta {
    pub title: String,
    #[serde(default)]
    pub kind: SessionKind,
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub pinned: bool,
    pub updated_at: DateTime<Utc>,
}

impl Default for SessionMeta {
    fn default() -> Self {
        Self {
            title: "新会话".into(),
            kind: SessionKind::Chat,
            archived: false,
            pinned: false,
            updated_at: Utc::now(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AttachmentRef {
    pub path: String,
    pub mime_type: String,
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageAttachment {
    pub name: String,
    pub mime_type: String,
    pub data_base64: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// ACI (Agent-Computer Interface) dual-track tool result:
/// high-signal summary goes into LLM context; full output is offloaded to an artifact file when large.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolResult {
    pub call_id: String,
    pub tool_name: String,
    pub ok: bool,
    pub content: String,
    pub truncated: bool,
    pub total_bytes: usize,
    pub artifact_id: Option<String>,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<ImageAttachment>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
}

impl Message {
    pub fn system(content: impl Into<String>) -> Self {
        Self {
            role: Role::System,
            content: content.into(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
        }
    }

    pub fn user(content: impl Into<String>) -> Self {
        Self {
            role: Role::User,
            content: content.into(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
        }
    }

    pub fn user_with_images(content: impl Into<String>, images: Vec<ImageAttachment>) -> Self {
        Self {
            role: Role::User,
            content: content.into(),
            images,
            tool_calls: Vec::new(),
            tool_call_id: None,
            tool_name: None,
        }
    }

    pub fn assistant(content: impl Into<String>, tool_calls: Vec<ToolCall>) -> Self {
        Self {
            role: Role::Assistant,
            content: content.into(),
            images: Vec::new(),
            tool_calls,
            tool_call_id: None,
            tool_name: None,
        }
    }

    pub fn tool(
        call_id: impl Into<String>,
        tool_name: impl Into<String>,
        content: impl Into<String>,
    ) -> Self {
        Self {
            role: Role::Tool,
            content: content.into(),
            images: Vec::new(),
            tool_calls: Vec::new(),
            tool_call_id: Some(call_id.into()),
            tool_name: Some(tool_name.into()),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Usage {
    /// Original provider counter (semantics vary by API).
    pub raw_input_tokens: u64,
    /// Uncached tokens, excluding cache reads and writes.
    pub input_tokens: u64,
    pub price_table_version: Option<String>,
    pub estimated: bool,
    pub output_tokens: u64,
    pub cache_read_tokens: u64,
    pub cache_write_tokens: u64,
    pub estimated_cost_usd: f64,
}

impl Usage {
    /// Old OpenAI-compatible events counted cached input in both columns.
    /// Only normalize legacy events on read; persisted prices remain unchanged.
    pub fn normalize_legacy(&mut self, provider: &str) {
        if self.price_table_version.is_some() || self.raw_input_tokens != 0 {
            return;
        }
        if self.total_input() == 0 && self.output_tokens == 0 {
            return;
        }
        self.raw_input_tokens = self.input_tokens;
        if matches!(provider, "openai_compat" | "openai" | "deepseek") {
            self.input_tokens = self.input_tokens.saturating_sub(self.cache_read_tokens);
        }
        self.price_table_version = Some("legacy".into());
        self.estimated = true;
    }

    pub fn total_input(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.cache_read_tokens)
            .saturating_add(self.cache_write_tokens)
    }

    pub fn add(&mut self, other: &Usage) {
        if let Some(version) = &other.price_table_version {
            match &self.price_table_version {
                Some(previous) if previous != version => {
                    self.price_table_version = Some("mixed".into())
                }
                None => self.price_table_version = Some(version.clone()),
                _ => {}
            }
        }
        self.estimated |= other.estimated;
        self.raw_input_tokens += other.raw_input_tokens;
        self.input_tokens += other.input_tokens;
        self.output_tokens += other.output_tokens;
        self.cache_read_tokens += other.cache_read_tokens;
        self.cache_write_tokens += other.cache_write_tokens;
        self.estimated_cost_usd += other.estimated_cost_usd;
    }

    pub fn cache_hit_ratio(&self) -> f64 {
        let total = self.total_input();
        if total == 0 {
            0.0
        } else {
            self.cache_read_tokens as f64 / total as f64
        }
    }
}

/// Completion of a turn and verification of its effects are distinct facts.
#[derive(Debug, Default, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Verified,
    #[default]
    Unverified,
    /// Outstanding work, for example unresolved plan steps, edits or declined merges.
    Partial,
    VerificationFailed,
    BudgetExhausted,
    Aborted,
    Error,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraceEvent {
    pub event_id: EventId,
    pub parent_id: Option<EventId>,
    pub session_id: SessionId,
    pub timestamp: DateTime<Utc>,
    pub kind: EventKind,
}

impl TraceEvent {
    pub fn new(session_id: impl Into<String>, parent_id: Option<EventId>, kind: EventKind) -> Self {
        Self {
            event_id: new_id("evt"),
            parent_id,
            session_id: session_id.into(),
            timestamp: Utc::now(),
            kind,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventKind {
    SessionStarted {
        provider: String,
        model: String,
        workspace: String,
        forked_from: Option<String>,
    },
    ConstraintPinned {
        constraint: String,
    },
    UserMessage {
        content: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<AttachmentRef>,
    },
    UserSteered {
        content: String,
    },
    TurnPolicy {
        mode: ExecutionMode,
    },
    /// Applied values, recorded per turn even when a resumed chat changes model.
    InferenceConfigured {
        model: String,
        api: String,
        mode: String,
        context_tokens: usize,
        step_limit: usize,
        worker_model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        selection: Option<Value>,
    },
    /// A check against observed work, distinct from verifying the implementation.
    TaskReview {
        attempt: usize,
        state: String,
        reasons: Vec<String>,
        reasoning_effort: ReasoningEffort,
    },
    AutonomyBudgetExtended {
        previous_limit: usize,
        new_limit: usize,
        reason: String,
    },
    /// Durable guard written before the first resumption receipt. An interrupted
    /// recovery must not lose the fact that a previous write has an unknown outcome.
    RecoveryGuard {
        uncertain: bool,
        read_only: bool,
    },
    LlmRequestStarted {
        step: usize,
        estimated_tokens: usize,
        prefix_hash: String,
    },
    LlmReasoningDelta {
        delta: String,
    },
    LlmTextDelta {
        delta: String,
    },
    LlmResponse {
        step: usize,
        content: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reasoning: Option<String>,
        tool_calls: Vec<ToolCall>,
        usage: Usage,
        latency_ms: u64,
    },
    ToolApprovalRequested {
        request_id: String,
        call: ToolCall,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        preview: Option<Value>,
    },
    ToolApprovalResolved {
        request_id: String,
        decision: ApprovalDecision,
    },
    ToolCallStarted {
        call: ToolCall,
    },
    ToolCallCompleted {
        result: ToolResult,
    },
    SubagentStarted {
        subagent_id: String,
        task: String,
        read_only: bool,
    },
    SubagentCompleted {
        subagent_id: String,
        summary: String,
        steps: usize,
    },
    WorkerWorkspacePrepared {
        subagent_id: String,
        workspace: String,
        copied_files: usize,
    },
    WorkerPlanStarted {
        tool_calls: Vec<ToolCall>,
    },
    WorkerMergePreview {
        subagent_id: String,
        artifact_id: String,
        files: Vec<String>,
        conflicts: Vec<String>,
    },
    WorkerMergeCompleted {
        subagent_id: String,
        merged_files: Vec<String>,
        conflicts: Vec<String>,
    },
    BrowserChecked {
        report: Value,
        #[serde(default)]
        automatic: bool,
    },
    CommandDirectoryChanged {
        path: String,
        created: bool,
    },
    TurnResumed {
        message: String,
        #[serde(default)]
        uncertain: bool,
    },
    /// A scoped structural check. It cannot certify a complete product workflow.
    AutomaticCheckStarted {
        attempt: usize,
    },
    AutomaticCheckCompleted {
        attempt: usize,
        report: Value,
    },
    VerifierStarted {
        command: String,
        attempt: usize,
    },
    VerifierCompleted {
        command: String,
        passed: bool,
        output: String,
        attempt: usize,
    },
    MemorySaved {
        entry_id: String,
        scope: String,
        content: String,
    },
    CheckpointCreated {
        checkpoint_id: String,
        path: String,
        reason: String,
    },
    CheckpointRewound {
        checkpoint_id: String,
        restored_files: usize,
    },
    AuxiliaryRequestStarted {
        source: String,
    },
    AuxiliaryUsageRecorded {
        source: String,
        usage: Usage,
    },
    CompactionPerformed {
        dropped_messages: usize,
        summary: String,
    },
    BudgetGuardTriggered {
        reason: String,
    },
    RunAborted {
        reason: String,
    },
    DeliveryReport {
        report: Value,
    },
    TurnCompleted {
        #[serde(default)]
        status: TurnStatus,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        verification_failure: Option<String>,
        steps: usize,
        final_answer: String,
        total_usage: Usage,
    },
    Error {
        message: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionSummary {
    pub session_id: SessionId,
    pub title: String,
    pub kind: SessionKind,
    pub archived: bool,
    pub pinned: bool,
    pub provider: String,
    pub model: String,
    pub workspace: String,
    pub event_count: usize,
    pub tool_calls: usize,
    pub errors: usize,
    pub total_usage: Usage,
    pub created_at: Option<DateTime<Utc>>,
    pub updated_at: Option<DateTime<Utc>>,
    pub last_event_id: Option<EventId>,
}

#[cfg(test)]
mod compatibility_tests {
    use super::*;

    #[test]
    fn cached_tokens_are_not_counted_twice() {
        let mut old: Usage =
            serde_json::from_str(r#"{"input_tokens":1000,"cache_read_tokens":600}"#).unwrap();
        old.normalize_legacy("openai_compat");
        old.normalize_legacy("openai_compat");
        assert_eq!(old.raw_input_tokens, 1000);
        assert_eq!(old.input_tokens, 400);
        assert_eq!(old.cache_hit_ratio(), 0.6);
        let mut other = Usage {
            input_tokens: 200,
            cache_read_tokens: 600,
            cache_write_tokens: 200,
            ..Default::default()
        };
        other.normalize_legacy("anthropic");
        assert_eq!(other.cache_hit_ratio(), 0.6);
        old.add(&other);
        assert_eq!(old.total_input(), 2000);
        assert_eq!(old.cache_hit_ratio(), 0.6);
    }

    #[test]
    fn legacy_turn_never_implies_verified() {
        let event: EventKind = serde_json::from_value(serde_json::json!({
            "type":"turn_completed", "steps":1, "final_answer":"Done",
            "total_usage":Usage::default()
        }))
        .unwrap();
        assert!(matches!(
            event,
            EventKind::TurnCompleted {
                status: TurnStatus::Unverified,
                verification_failure: None,
                ..
            }
        ));
    }
}

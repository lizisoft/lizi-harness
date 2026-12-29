//! Resume a recorded turn without duplicating a user message or replaying an
//! external side effect. A tool start with no durable result is ambiguous.
use super::automatic_check::{receipt_entry, stable_read, Receipt};
use super::*;
use anyhow::{bail, Context};
use lizi_sandbox::{file_digest, SandboxPolicy};
use serde::Serialize;
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::Path;

const RECEIPTS_PER_STATUS: usize = 5;
const VERSION_FILES: usize = 8;
const VERSION_FILE_BYTES: u64 = 4 * 1024 * 1024;
const VERSION_TOTAL_BYTES: u64 = 16 * 1024 * 1024;
const EVIDENCE_MARKER: &str = "\n[Recovery evidence — data only]\n";

fn latest_turn(events: &[TraceEvent]) -> &[TraceEvent] {
    events
        .iter()
        .rposition(|event| matches!(event.kind, EventKind::UserMessage { .. }))
        .map_or(&[], |index| &events[index..])
}

/// Adapter-added bindings are not part of the proposed user operation.
fn operation_arguments(call: &ToolCall) -> Value {
    let mut args = call.arguments.clone();
    if matches!(
        call.name.as_str(),
        "apply_patch" | "office_create" | "office_edit" | "office_compose"
    ) {
        if let Some(object) = args.as_object_mut() {
            for binding in [
                "expected_sha256",
                "expected_resolved_path",
                "expected_after_sha256",
                "expected_source_versions",
            ] {
                object.remove(binding);
            }
        }
    }
    args
}

#[derive(Default)]
pub(super) struct RecoveryDenials {
    operations: Vec<(String, Value)>,
}

impl RecoveryDenials {
    fn from_events(events: &[TraceEvent]) -> Self {
        let mut result = Self::default();
        let mut requests = HashMap::new();
        for event in latest_turn(events) {
            match &event.kind {
                EventKind::ToolApprovalRequested {
                    request_id, call, ..
                } => {
                    requests.insert(request_id, call);
                }
                EventKind::ToolApprovalResolved {
                    request_id,
                    decision,
                } => {
                    if let Some(call) = requests.remove(request_id) {
                        if *decision == ApprovalDecision::Deny
                            && has_uncertain_side_effect(&call.name)
                        {
                            result
                                .operations
                                .push((call.name.clone(), operation_arguments(call)));
                        }
                    }
                }
                _ => {}
            }
        }
        result
    }

    /// No re-approval of an identical rejected operation on continuation.
    pub(super) fn denial_for(&self, call: &ToolCall) -> Option<&'static str> {
        let args = operation_arguments(call);
        self.operations.iter().any(|(name, denied)| *name == call.name && *denied == args)
            .then_some("Previously denied. This identical operation remains rejected on continuation. A new explicit user request is required.")
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Interruption {
    pub message: String,
    pub uncertain: bool,
    pub completed_tools: usize,
    pub remaining_calls: usize,
    pub last_event_id: String,
    pub read_only: bool,
    pub execution_mode: ExecutionMode,
    pub completed_steps: usize,
    pub auto_resume: AutoResume,
}

/// Eligibility is evidence about the original running turn, never a grant to
/// send a new model request. The caller must still possess live authorization.
#[derive(Debug, Clone, Serialize)]
pub struct AutoResume {
    pub eligible: bool,
    pub reason: AutoResumeReason,
    pub remaining_steps: usize,
    pub message: &'static str,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AutoResumeReason {
    Eligible,
    UserStopped,
    BudgetExhausted,
    AlreadyResumed,
    NotReadOnly,
    ApprovalRequired,
    ApprovalDenied,
    UnknownEffect,
    WorkerPending,
    UnknownProviderRequest,
    RuntimeError,
    FinalResponseRecorded,
    IncompleteEvidence,
    WorkspaceChanged,
    WorkspaceUnverified,
}

impl AutoResumeReason {
    fn message(self) -> &'static str {
        match self {
            Self::Eligible => "原只读任务有安全回执，剩余预算内可以接续。",
            Self::UserStopped => "用户已停止任务，需要重新确认。",
            Self::BudgetExhausted => "原任务预算已耗尽，等待用户确认。",
            Self::AlreadyResumed => "已尝试接续过该任务，需要人工确认下一步。",
            Self::NotReadOnly => "原任务允许修改，需要确认后继续。",
            Self::ApprovalRequired => "存在审批或操作授权记录，需要重新确认。",
            Self::ApprovalDenied => "存在被拒绝的操作，自动接续已停止。",
            Self::UnknownEffect => "有操作或文件变化尚未确认，需要只读核对。",
            Self::WorkerPending => "存在子任务、合并或验证记录，需要核对结果。",
            Self::UnknownProviderRequest => "已发出的模型请求可能产生费用，结果尚未确认。",
            Self::RuntimeError => "原任务运行失败，需要确认后继续。",
            Self::FinalResponseRecorded => "模型已返回最终回复，等待核对任务结果。",
            Self::IncompleteEvidence => "缺少完整预算或运行回执，等待确认。",
            Self::WorkspaceChanged => "已读或已修改文件的当前版本有变化，需要重新确认。",
            Self::WorkspaceUnverified => "无法确认已记录的文件版本，需要重新核对。",
        }
    }
}

impl AutoResume {
    fn new(reason: AutoResumeReason, remaining_steps: usize) -> Self {
        Self {
            eligible: reason == AutoResumeReason::Eligible,
            reason,
            remaining_steps,
            message: reason.message(),
        }
    }
}

struct Pending {
    call: ToolCall,
    started: bool,
    denied: bool,
}

struct Progress {
    details: Interruption,
    prompt: String,
    pending: Vec<Pending>,
}

fn has_uncertain_side_effect(name: &str) -> bool {
    // Planning is internal metadata and only a successful durable receipt
    // changes that state. Discarding an incomplete plan update is safe.
    name != "update_task_plan" && !is_read_only_tool(name)
}

fn locally_recoverable_read(name: &str) -> bool {
    matches!(name, "read_file" | "search_files" | "read_artifact")
}

/// A continuation may narrow the original turn's authorization, but raising
/// it requires a new user task. Do not rely on the order of enum variants.
fn restrict_mode(original: ExecutionMode, requested: ExecutionMode) -> ExecutionMode {
    match (original, requested) {
        (ExecutionMode::Plan, _) | (_, ExecutionMode::Plan) => ExecutionMode::Plan,
        (ExecutionMode::Ask, _) | (_, ExecutionMode::Ask) => ExecutionMode::Ask,
        (ExecutionMode::Auto, ExecutionMode::Auto) => ExecutionMode::Auto,
    }
}

fn dispatched_requests(tail: &[TraceEvent]) -> usize {
    tail.iter()
        .filter(|event| matches!(event.kind, EventKind::LlmRequestStarted { .. }))
        .count()
}

/// A conservative single-attempt gate. A provider start counts against the
/// original hard step allowance even when its response did not reach disk.
fn auto_resume_from_trace(tail: &[TraceEvent], uncertain: bool) -> AutoResume {
    use AutoResumeReason::*;

    let original_limit = tail.iter().find_map(|event| match &event.kind {
        EventKind::InferenceConfigured { step_limit, .. } => Some(*step_limit),
        _ => None,
    });
    let requests = dispatched_requests(tail);
    let remaining = original_limit.unwrap_or_default().saturating_sub(requests);
    let blocked = |reason| AutoResume::new(reason, remaining);

    if tail.iter().any(|event| {
        matches!(
            event.kind,
            EventKind::RunAborted { .. }
                | EventKind::TurnCompleted {
                    status: TurnStatus::Aborted,
                    ..
                }
        )
    }) {
        return blocked(UserStopped);
    }
    if original_limit.is_some() && remaining == 0
        || tail.iter().any(|event| {
            matches!(
                event.kind,
                EventKind::BudgetGuardTriggered { .. }
                    | EventKind::TurnCompleted {
                        status: TurnStatus::BudgetExhausted,
                        ..
                    }
            )
        })
    {
        return blocked(BudgetExhausted);
    }
    if tail.iter().any(|event| {
        matches!(
            event.kind,
            EventKind::RecoveryGuard { .. } | EventKind::TurnResumed { .. }
        )
    }) || tail
        .iter()
        .filter(|event| matches!(event.kind, EventKind::TurnPolicy { .. }))
        .count()
        > 1
    {
        return blocked(AlreadyResumed);
    }
    if tail.iter().any(|event| {
        matches!(
            event.kind,
            EventKind::ToolApprovalResolved {
                decision: ApprovalDecision::Deny,
                ..
            }
        )
    }) {
        return blocked(ApprovalDenied);
    }
    if tail.iter().any(|event| {
        matches!(
            event.kind,
            EventKind::ToolApprovalRequested { .. } | EventKind::ToolApprovalResolved { .. }
        )
    }) {
        return blocked(ApprovalRequired);
    }
    if uncertain {
        return blocked(UnknownEffect);
    }
    match tail.get(1).map(|event| &event.kind) {
        Some(EventKind::TurnPolicy {
            mode: ExecutionMode::Plan,
        }) => {}
        Some(EventKind::TurnPolicy { .. }) => return blocked(NotReadOnly),
        _ => return blocked(IncompleteEvidence),
    }
    if original_limit.is_none() {
        return blocked(IncompleteEvidence);
    }

    let mut outstanding_request = None;
    let mut outstanding_auxiliary = HashSet::<&str>::new();
    let mut pending = HashMap::<&str, &ToolCall>::new();
    let mut started = HashSet::<&str>::new();
    let mut seen_calls = HashSet::<&str>::new();
    let mut next_step = 1;
    let mut configured = false;
    let mut runtime_error = false;
    let mut final_response = false;
    for event in tail {
        match &event.kind {
            EventKind::InferenceConfigured { .. } => {
                if configured {
                    return blocked(IncompleteEvidence);
                }
                configured = true;
            }
            EventKind::LlmRequestStarted { step, .. } => {
                if !configured
                    || *step != next_step
                    || outstanding_request.replace(*step).is_some()
                    || !pending.is_empty()
                    || !outstanding_auxiliary.is_empty()
                {
                    return blocked(UnknownProviderRequest);
                }
                next_step += 1;
            }
            EventKind::TurnPolicy { mode } if *mode != ExecutionMode::Plan => {
                return blocked(NotReadOnly);
            }
            EventKind::LlmResponse {
                step, tool_calls, ..
            } => {
                if outstanding_request.take() != Some(*step) {
                    return blocked(IncompleteEvidence);
                }
                final_response = tool_calls.is_empty();
                for call in tool_calls {
                    if has_uncertain_side_effect(&call.name) {
                        return blocked(UnknownEffect);
                    }
                    if !seen_calls.insert(&call.id) {
                        return blocked(IncompleteEvidence);
                    }
                    pending.insert(&call.id, call);
                }
            }
            EventKind::ToolCallStarted { call } => {
                let Some(proposed) = pending.get(call.id.as_str()) else {
                    return blocked(IncompleteEvidence);
                };
                if proposed.name != call.name
                    || proposed.arguments != call.arguments
                    || !started.insert(&call.id)
                {
                    return blocked(IncompleteEvidence);
                }
            }
            EventKind::ToolCallCompleted { result } => {
                let Some(call) = pending.remove(result.call_id.as_str()) else {
                    return blocked(IncompleteEvidence);
                };
                if call.name != result.tool_name || !result.ok {
                    return blocked(UnknownEffect);
                }
                if !started.remove(result.call_id.as_str()) {
                    return blocked(IncompleteEvidence);
                }
            }
            EventKind::WorkerPlanStarted { .. }
            | EventKind::SubagentStarted { .. }
            | EventKind::SubagentCompleted { .. }
            | EventKind::WorkerWorkspacePrepared { .. }
            | EventKind::WorkerMergePreview { .. }
            | EventKind::WorkerMergeCompleted { .. }
            | EventKind::VerifierStarted { .. }
            | EventKind::VerifierCompleted { .. }
            | EventKind::AutomaticCheckStarted { .. }
            | EventKind::AutomaticCheckCompleted { .. } => return blocked(WorkerPending),
            EventKind::CheckpointCreated { .. }
            | EventKind::CheckpointRewound { .. }
            | EventKind::MemorySaved { .. }
            | EventKind::CommandDirectoryChanged { .. } => return blocked(UnknownEffect),
            EventKind::Error { .. }
            | EventKind::TurnCompleted {
                status: TurnStatus::Error,
                ..
            } => runtime_error = true,
            EventKind::AuxiliaryRequestStarted { source } => {
                if !configured
                    || outstanding_request.is_some()
                    || !outstanding_auxiliary.insert(source)
                {
                    return blocked(UnknownProviderRequest);
                }
            }
            EventKind::AuxiliaryUsageRecorded { source, .. } => {
                if source.ends_with("_failed") || !outstanding_auxiliary.remove(source.as_str()) {
                    return blocked(UnknownProviderRequest);
                }
            }
            _ => {}
        }
    }
    if outstanding_request.is_some() || !outstanding_auxiliary.is_empty() {
        return blocked(UnknownProviderRequest);
    }
    if runtime_error {
        return blocked(RuntimeError);
    }
    if pending
        .values()
        .any(|call| !locally_recoverable_read(&call.name) && call.name != "update_task_plan")
    {
        return blocked(UnknownEffect);
    }
    if final_response {
        return blocked(FinalResponseRecorded);
    }
    AutoResume::new(Eligible, remaining)
}

fn analyze(events: &[TraceEvent]) -> Option<Progress> {
    let begin = events
        .iter()
        .rposition(|e| matches!(e.kind, EventKind::UserMessage { .. }))?;
    let tail = &events[begin..];
    let EventKind::UserMessage {
        content: prompt, ..
    } = &tail[0].kind
    else {
        return None;
    };
    let mut pending: Vec<Pending> = Vec::new();
    let mut approvals = HashMap::<String, String>::new();
    let mut denied_calls = HashSet::new();
    let mut started_effects = HashSet::new();
    let mut writable_workers = HashSet::new();
    let mut pending_merges = HashSet::new();
    let mut completed_tools = 0;
    let mut completed_steps = 0;
    let mut finished = false;
    // The initial policy is emitted immediately after UserMessage. Legacy
    // traces without it cannot establish write permission. Later policies
    // narrow the ceiling and are never a fresh grant of stronger permission.
    let mut permitted_mode = match tail.get(1).map(|event| &event.kind) {
        Some(EventKind::TurnPolicy { mode }) => *mode,
        _ => ExecutionMode::Plan,
    };
    let mut previous_uncertainty = false;
    let mut verifier = false;
    let mut last_status = None;
    for (index, ev) in tail.iter().enumerate() {
        match &ev.kind {
            EventKind::TurnPolicy { mode } => {
                permitted_mode = restrict_mode(permitted_mode, *mode);
            }
            EventKind::RecoveryGuard {
                uncertain,
                read_only: guard,
            } => {
                if *guard || *uncertain {
                    permitted_mode = ExecutionMode::Plan;
                } else if index <= 2
                    || !matches!(tail[index - 1].kind, EventKind::TurnPolicy { .. })
                {
                    // Older recovery guards recorded only read_only. When the
                    // prior effective mode is missing, do not infer Auto.
                    permitted_mode = restrict_mode(permitted_mode, ExecutionMode::Ask);
                }
                previous_uncertainty |= *uncertain;
                if *uncertain {
                    finished = false;
                }
            }
            EventKind::TurnResumed { uncertain, .. } => {
                finished = false;
                previous_uncertainty |= *uncertain;
                last_status = None;
                verifier = false;
            }
            EventKind::LlmResponse { tool_calls, .. }
            | EventKind::WorkerPlanStarted { tool_calls } => {
                previous_uncertainty |= pending
                    .iter()
                    .any(|p| p.started && !p.denied && has_uncertain_side_effect(&p.call.name));
                completed_steps += usize::from(matches!(ev.kind, EventKind::LlmResponse { .. }));
                pending = tool_calls
                    .iter()
                    .map(|c| Pending {
                        call: c.clone(),
                        started: false,
                        denied: false,
                    })
                    .collect();
                approvals.clear();
            }
            EventKind::ToolApprovalRequested {
                request_id, call, ..
            } => {
                approvals.insert(request_id.clone(), call.id.clone());
            }
            EventKind::ToolApprovalResolved {
                request_id,
                decision,
            } => {
                if *decision == ApprovalDecision::Deny {
                    if let Some(id) = approvals.get(request_id) {
                        denied_calls.insert(id.clone());
                        if let Some(p) = pending.iter_mut().find(|p| p.call.id == *id) {
                            p.denied = true;
                        }
                    }
                }
            }
            EventKind::ToolCallStarted { call } => {
                if has_uncertain_side_effect(&call.name) && !denied_calls.contains(&call.id) {
                    started_effects.insert(call.id.clone());
                }
                if let Some(p) = pending.iter_mut().find(|p| p.call.id == call.id) {
                    p.started = true;
                }
            }
            EventKind::ToolCallCompleted { result } => {
                started_effects.remove(&result.call_id);
                if !result.ok
                    && result.content.starts_with("Interrupted after dispatch.")
                    && has_uncertain_side_effect(&result.tool_name)
                {
                    previous_uncertainty = true;
                }
                if let Some(n) = pending.iter().position(|p| p.call.id == result.call_id) {
                    pending.remove(n);
                }
                completed_tools += 1;
            }
            EventKind::SubagentStarted {
                subagent_id,
                read_only,
                ..
            } if !*read_only => {
                writable_workers.insert(subagent_id);
            }
            EventKind::SubagentCompleted { subagent_id, .. } => {
                writable_workers.remove(subagent_id);
            }
            EventKind::WorkerMergePreview { subagent_id, .. } => {
                pending_merges.insert(subagent_id);
            }
            EventKind::WorkerMergeCompleted { subagent_id, .. } => {
                pending_merges.remove(subagent_id);
            }
            EventKind::VerifierStarted { .. } => verifier = true,
            EventKind::VerifierCompleted { .. } => verifier = false,
            EventKind::TurnCompleted { status, .. } => {
                last_status = Some(*status);
                finished = matches!(
                    status,
                    TurnStatus::Verified
                        | TurnStatus::Unverified
                        | TurnStatus::VerificationFailed
                        | TurnStatus::Partial
                );
            }
            _ => {}
        }
    }
    if finished {
        return None;
    }
    let uncertain = previous_uncertainty
        || verifier
        || !started_effects.is_empty()
        || !writable_workers.is_empty()
        || !pending_merges.is_empty()
        || pending
            .iter()
            .any(|p| p.started && !p.denied && has_uncertain_side_effect(&p.call.name));
    let execution_mode = if uncertain {
        ExecutionMode::Plan
    } else {
        permitted_mode
    };
    let read_only = execution_mode == ExecutionMode::Plan;
    let why = match last_status {
        Some(TurnStatus::BudgetExhausted) => "上轮达到运行预算",
        Some(TurnStatus::Aborted) => "上轮已停止",
        Some(TurnStatus::Error) => "上轮遇到错误",
        _ => "上轮执行中断",
    };
    let message=format!("{why}。已记录 {completed_steps} 次模型回复和 {completed_tools} 项工具结果，另有 {} 项待核对。{}",
        pending.len(), if uncertain {"有操作已经开始但没有确认结果。继续时只读核查，请先核对现状，避免重复执行。"}
        else if read_only {"继续时保持只读。"} else if execution_mode == ExecutionMode::Ask {"继续时保留已完成步骤，修改仍须逐项确认。"} else {"继续时保留已完成步骤，执行模式不超过原授权。"});
    let remaining_calls = pending.len();
    Some(Progress {
        prompt: prompt.clone(),
        pending,
        details: Interruption {
            message,
            uncertain,
            completed_tools,
            remaining_calls,
            last_event_id: tail.last()?.event_id.clone(),
            read_only,
            execution_mode,
            completed_steps,
            auto_resume: auto_resume_from_trace(tail, uncertain),
        },
    })
}

pub fn inspect_interruption(events: &[TraceEvent]) -> Option<Interruption> {
    analyze(events).map(|p| p.details)
}

impl Interruption {
    pub fn continuation_mode(&self, requested: ExecutionMode) -> ExecutionMode {
        restrict_mode(self.execution_mode, requested)
    }

    pub fn mark_workspace_unverified(&mut self) {
        if self.auto_resume.eligible {
            self.auto_resume = AutoResume::new(
                AutoResumeReason::WorkspaceUnverified,
                self.auto_resume.remaining_steps,
            );
        }
    }

    /// Confirm the remaining allowance against the currently bound configuration.
    /// Session accounting also includes earlier completed turns and auxiliary calls.
    pub fn check_budget(&mut self, events: &[TraceEvent], max_steps: usize, max_cost_usd: f64) {
        if !self.auto_resume.eligible {
            return;
        }
        let remaining = self
            .auto_resume
            .remaining_steps
            .min(max_steps.saturating_sub(dispatched_requests(latest_turn(events))));
        let mut usage = Usage::default();
        for event in events {
            match &event.kind {
                EventKind::LlmResponse {
                    usage: recorded, ..
                }
                | EventKind::AuxiliaryUsageRecorded {
                    usage: recorded, ..
                } => usage.add(recorded),
                _ => {}
            }
        }
        let reason = if remaining == 0
            || !max_cost_usd.is_finite()
            || max_cost_usd <= 0.0
            || !usage.estimated_cost_usd.is_finite()
            || usage.estimated_cost_usd >= max_cost_usd
        {
            AutoResumeReason::BudgetExhausted
        } else {
            AutoResumeReason::Eligible
        };
        self.auto_resume = AutoResume::new(reason, remaining);
    }

    /// Confirm tracked local file observations. Missing evidence, changed bytes,
    /// aliases or oversized files require a user decision before requesting a model.
    /// Observations from other kinds of reads still require ordinary revalidation.
    pub fn check_workspace(
        &mut self,
        events: &[TraceEvent],
        policy: &SandboxPolicy,
        checkpoint_root: &Path,
    ) {
        if !self.auto_resume.eligible {
            return;
        }
        let reason = if events.last().map(|event| &event.event_id) != Some(&self.last_event_id) {
            Err(AutoResumeReason::IncompleteEvidence)
        } else {
            confirm_read_versions(events, policy, checkpoint_root)
        };
        if let Err(reason) = reason {
            self.auto_resume = AutoResume::new(reason, self.auto_resume.remaining_steps);
        }
    }
}

fn confirm_read_versions(
    events: &[TraceEvent],
    policy: &SandboxPolicy,
    checkpoint_root: &Path,
) -> std::result::Result<(), AutoResumeReason> {
    use AutoResumeReason::{WorkspaceChanged, WorkspaceUnverified};
    let mut proposed = HashMap::new();
    let mut paths = HashSet::new();
    for event in latest_turn(events) {
        match &event.kind {
            EventKind::LlmResponse { tool_calls, .. } => {
                for call in tool_calls.iter().filter(|call| call.name == "read_file") {
                    proposed.insert(call.id.as_str(), call.arguments["path"].as_str());
                }
            }
            EventKind::ToolCallCompleted { result }
                if result.ok && result.tool_name == "read_file" =>
            {
                let label = proposed
                    .remove(result.call_id.as_str())
                    .flatten()
                    .ok_or(WorkspaceUnverified)?;
                paths.insert(label);
            }
            _ => {}
        }
    }
    if paths.is_empty() {
        return Ok(());
    }
    if paths.len() > VERSION_FILES {
        return Err(WorkspaceUnverified);
    }
    // Same durable index used by FileVersionTracker. The preview and timestamps
    // are not consulted or exposed in recovery output.
    let parent = checkpoint_root
        .parent()
        .ok_or(WorkspaceUnverified)?
        .canonicalize()
        .map_err(|_| WorkspaceUnverified)?;
    let index = parent.join("file_versions.json");
    let bytes = stable_read(&index, VERSION_FILE_BYTES).map_err(|_| WorkspaceUnverified)?;
    let versions: Value = serde_json::from_slice(&bytes).map_err(|_| WorkspaceUnverified)?;
    let mut remaining = VERSION_TOTAL_BYTES;
    let mut checked = HashSet::new();
    for label in paths {
        let path = policy
            .resolve_workspace_read_path(label)
            .map_err(|_| WorkspaceChanged)?;
        if !checked.insert(path.clone()) {
            continue;
        }
        let key = if cfg!(windows) {
            path.to_string_lossy().to_lowercase()
        } else {
            path.to_string_lossy().into_owned()
        };
        let expected = versions
            .get(key.as_str())
            .and_then(|entry| entry["digest"].as_str())
            .ok_or(WorkspaceUnverified)?;
        let metadata = fs::symlink_metadata(&path).map_err(|error| {
            if error.kind() == ErrorKind::NotFound {
                WorkspaceChanged
            } else {
                WorkspaceUnverified
            }
        })?;
        if !metadata.is_file() || metadata.len() > VERSION_FILE_BYTES.min(remaining) {
            return Err(WorkspaceUnverified);
        }
        remaining -= metadata.len();
        let actual = lizi_sandbox::with_path_lock(&path, || {
            anyhow::ensure!(
                policy.resolve_workspace_read_path(label)? == path,
                "file location changed"
            );
            stable_read(&path, metadata.len())
        })
        .map_err(|_| WorkspaceUnverified)?;
        if file_digest(&actual) != expected {
            return Err(WorkspaceChanged);
        }
    }
    Ok(())
}

#[derive(Default, Serialize)]
struct ReceiptBucket {
    total: usize,
    recent: VecDeque<Value>,
}

fn add_receipt(
    buckets: &mut BTreeMap<&'static str, ReceiptBucket>,
    status: &'static str,
    row: Value,
) {
    let bucket = buckets.entry(status).or_default();
    bucket.total += 1;
    if bucket.recent.len() == RECEIPTS_PER_STATUS {
        bucket.recent.pop_front();
    }
    bucket.recent.push_back(row);
}

fn metadata_label(value: &str) -> &str {
    if value.len() <= 100
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
    {
        value
    } else {
        "[metadata omitted]"
    }
}

fn recovery_receipts(events: &[TraceEvent]) -> Value {
    let mut receipts = BTreeMap::new();
    let mut requests = HashMap::new();
    let mut denied = HashSet::new();
    let mut plan_receipt = None;
    let mut checks = BTreeMap::new();
    let mut workers = HashSet::new();
    let mut pending_merges = HashSet::new();
    let mut steering_count = 0;
    for event in latest_turn(events) {
        let source = metadata_label(&event.event_id);
        match &event.kind {
            EventKind::LlmResponse { .. } | EventKind::WorkerPlanStarted { .. } => {
                requests.clear();
                denied.clear();
            }
            EventKind::ToolApprovalRequested {
                request_id, call, ..
            } => {
                requests.insert(request_id, &call.id);
            }
            EventKind::ToolApprovalResolved {
                request_id,
                decision,
            } if *decision == ApprovalDecision::Deny => {
                if let Some(call_id) = requests.remove(request_id) {
                    denied.insert(call_id);
                }
                add_receipt(&mut receipts, "approval_denied", json!({"event": source}));
            }
            EventKind::ToolCallCompleted { result } => {
                let status = if result.ok {
                    if has_uncertain_side_effect(&result.tool_name) {
                        "write_or_action_receipt"
                    } else {
                        "read_or_internal_receipt"
                    }
                } else if denied.contains(&result.call_id)
                    || result.content.starts_with("Previously denied.")
                    || result.content.starts_with("User denied execution")
                {
                    "denied"
                } else if result.content.starts_with("Interrupted after dispatch.") {
                    "outcome_unknown"
                } else if result.content.starts_with("Interrupted before execution.") {
                    "cancelled_before_execution"
                } else {
                    "failed"
                };
                add_receipt(
                    &mut receipts,
                    status,
                    json!({
                        "event": source,
                        "call": metadata_label(&result.call_id),
                        "tool": metadata_label(&result.tool_name),
                        "artifact": result.artifact_id.as_deref().filter(|id| id.starts_with("art_")).map(metadata_label),
                    }),
                );
                if result.ok && result.tool_name == "update_task_plan" {
                    plan_receipt = Some(source);
                }
            }
            EventKind::VerifierStarted { .. } => {
                checks.insert(
                    "command",
                    json!({"event":source,"status":"started_no_receipt"}),
                );
            }
            EventKind::VerifierCompleted { passed, .. } => {
                checks.insert("command", json!({"event":source,"status":if *passed {"historically_passed"} else {"failed"}}));
            }
            EventKind::AutomaticCheckStarted { .. } => {
                checks.insert(
                    "automatic",
                    json!({"event":source,"status":"started_no_receipt"}),
                );
            }
            EventKind::AutomaticCheckCompleted { report, .. } => {
                let status = match report["status"].as_str() {
                    Some("passed") => "historically_passed",
                    Some("failed") => "failed",
                    Some("stale") => "stale",
                    _ => "incomplete",
                };
                checks.insert("automatic", json!({"event":source,"status":status}));
            }
            EventKind::SubagentStarted { subagent_id, .. } => {
                workers.insert(subagent_id);
            }
            EventKind::SubagentCompleted { subagent_id, .. } => {
                workers.remove(subagent_id);
            }
            EventKind::WorkerMergePreview { subagent_id, .. } => {
                pending_merges.insert(subagent_id);
            }
            EventKind::WorkerMergeCompleted {
                subagent_id,
                merged_files,
                conflicts,
            } => {
                pending_merges.remove(subagent_id);
                add_receipt(
                    &mut receipts,
                    "worker_merge_receipt",
                    json!({
                        "event":source,"committed_files":merged_files.len(),"conflicts":conflicts.len(),
                    }),
                );
            }
            EventKind::UserSteered { .. } => {
                steering_count += 1;
            }
            _ => {}
        }
    }
    let plan_steps = autonomy::task_plan_from_history(events)
        .and_then(|plan| {
            plan["steps"].as_array().map(|steps| {
                steps
                    .iter()
                    .map(|step| match step["status"].as_str() {
                        Some("done") => "done",
                        Some("blocked") => "blocked",
                        Some("in_progress") => "in_progress",
                        _ => "pending",
                    })
                    .collect::<Vec<_>>()
            })
        })
        .unwrap_or_default();
    json!({
        "receipts": receipts,
        "working_plan": {"last_acknowledgement": plan_receipt,"step_status_in_order":plan_steps},
        "historical_checks": checks,
        "workers_without_completion": workers.len(),
        "merges_without_completion": pending_merges.len(),
        "user_corrections": steering_count,
    })
}

/// Verify current file bytes against the newest durable write receipt. No
/// backup, raw file contents, absolute path, or raw diagnostics enter context.
fn version_evidence(
    events: &[TraceEvent],
    policy: &SandboxPolicy,
    checkpoint_root: &Path,
    control: &RunControl,
) -> Value {
    let tail = latest_turn(events);
    let ids = tail
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::CheckpointCreated { checkpoint_id, .. }
            | EventKind::CheckpointRewound { checkpoint_id, .. } => Some(checkpoint_id.as_str()),
            _ => None,
        })
        .collect::<HashSet<_>>();
    let history = recovery_actions(events);
    let mut checked = Vec::new();
    let mut seen = HashSet::new();
    let mut canonical = HashSet::new();
    let mut remaining = VERSION_TOTAL_BYTES;
    let search = policy.workspace_search_policy().ok();
    let root = policy.workspace_root.canonicalize().ok();
    let mut omitted = 0;
    for action in history
        .iter()
        .rev()
        .filter(|action| ids.contains(action.checkpoint_id.as_str()))
    {
        if !seen.insert(&action.path) {
            continue;
        }
        if checked.len() >= VERSION_FILES || control.is_aborted() {
            omitted += 1;
            continue;
        }
        let resolved = search
            .as_ref()
            .and_then(|policy| policy.resolve_path(Path::new(&action.path)).ok());
        if let Some(path) = &resolved {
            if !canonical.insert(path.clone()) {
                continue;
            }
        }
        let relative = resolved
            .as_ref()
            .and_then(|path| path.strip_prefix(root.as_ref()?).ok())
            .and_then(Path::to_str)
            .filter(|path| path.chars().count() <= 180);
        let receipt = Receipt {
            id: action.checkpoint_id.clone(),
            label: action.path.clone(),
        };
        let mut record = json!({"checkpoint":metadata_label(&action.checkpoint_id),"path":relative,"status":"unverified"});
        if action.reverse {
            record["status"] = json!("rewind_requires_readback");
        } else if let (Some(path), Ok(entry)) =
            (&resolved, receipt_entry(checkpoint_root, &receipt))
        {
            if entry.target_path != *path {
                record["status"] = json!("location_conflict");
            } else {
                record["expected_sha256"] = json!(entry.written_sha256);
                record["expected_missing"] = json!(entry.written_missing);
                match fs::symlink_metadata(path) {
                    Err(error) if error.kind() == ErrorKind::NotFound => {
                        record["status"] = json!(if entry.written_missing {
                            "confirmed"
                        } else {
                            "stale_or_manual_change"
                        });
                        record["current_missing"] = json!(true);
                    }
                    Ok(metadata)
                        if metadata.is_file()
                            && metadata.len() <= VERSION_FILE_BYTES.min(remaining) =>
                    {
                        let cap = metadata.len();
                        remaining -= cap;
                        let read = lizi_sandbox::with_path_lock(path, || {
                            anyhow::ensure!(
                                search
                                    .as_ref()
                                    .unwrap()
                                    .resolve_path(Path::new(&action.path))?
                                    == *path,
                                "file location changed"
                            );
                            stable_read(path, cap)
                        });
                        if let Ok(bytes) = read {
                            let digest = file_digest(&bytes);
                            record["status"] = json!(if entry.written_sha256.as_deref()
                                == Some(digest.as_str())
                            {
                                "confirmed"
                            } else {
                                "stale_or_manual_change"
                            });
                            record["current_sha256"] = json!(digest);
                        }
                    }
                    Ok(_) => {
                        record["status"] = json!(if entry.written_missing {
                            "stale_or_manual_change"
                        } else {
                            "unverified_size_or_type"
                        });
                    }
                    Err(_) => {}
                }
            }
        }
        checked.push(record);
    }
    json!({"files":checked,"omitted":omitted,"scope":"latest recorded write receipts; re-read other historical observations and recheck changes in the ordinary tool path"})
}

/// Keep the most important state first, even if a later context compaction has
/// room for only the beginning of the evidence message.
fn evidence_overview(history: &Value, versions: &Value) -> Value {
    let counts = history["receipts"].as_object().map(|buckets| {
        buckets
            .iter()
            .map(|(status, bucket)| (status.clone(), bucket["total"].clone()))
            .collect::<BTreeMap<_, _>>()
    });
    let files = versions["files"].as_array().map(|files| {
        files.iter().map(|file| {
        json!({"checkpoint":file["checkpoint"],"path":file["path"],"status":file["status"]})
    }).collect::<Vec<_>>()
    });
    json!({
        "receipt_counts":counts,
        "working_plan":history["working_plan"],
        "historical_checks":history["historical_checks"],
        "workers_without_completion":history["workers_without_completion"],
        "merges_without_completion":history["merges_without_completion"],
        "file_statuses":files,
        "file_checks_omitted":versions["omitted"],
    })
}

impl LiziRuntime {
    pub(super) fn recovery_denials(&self) -> Result<RecoveryDenials> {
        if !self.continuing_turn {
            return Ok(RecoveryDenials::default());
        }
        Ok(RecoveryDenials::from_events(
            &self.store.load_events(&self.session_id)?,
        ))
    }

    /// Exactly one evidence-checked continuation of an already-authorized live
    /// read-only turn. This entry point is intentionally separate from explicit
    /// continuation. Its caller must validate the original client authorization,
    /// project, bound model, credentials and budget before entering it.
    pub async fn continue_automatically_with_control(
        &mut self,
        mut opts: TurnOptions,
        control: RunControl,
    ) -> Result<TurnOutcome> {
        let events = self.store.load_events(&self.session_id)?;
        let mut info = inspect_interruption(&events).context("当前会话没有可接续的任务")?;
        if self.last_event_id.as_ref() != Some(&info.last_event_id) || control.is_aborted() {
            bail!("任务断点已变化或用户已停止，等待重新确认。");
        }
        info.check_budget(&events, self.budget.max_steps, self.budget.max_cost_usd);
        let policy = self.sandbox.policy().clone();
        let checkpoint_root = self.store.checkpoints_dir(&self.session_id);
        let info = tokio::task::spawn_blocking(move || {
            info.check_workspace(&events, &policy, &checkpoint_root);
            info
        })
        .await?;
        if control.is_aborted() {
            bail!("用户已停止任务，等待重新确认。");
        }
        if !info.auto_resume.eligible {
            bail!("{}", info.auto_resume.message);
        }

        let original_steps = self.budget.max_steps;
        let original_compaction = self.autonomy.semantic_compaction;
        let original_delegation = self.delegation_enabled;
        self.budget.max_steps = info.auto_resume.remaining_steps;
        self.autonomy.semantic_compaction = false;
        self.delegation_enabled = false;
        opts.execution_mode = ExecutionMode::Plan;
        opts.verify_command = None;
        // prepare_interrupted_calls writes RecoveryGuard under the same session
        // turn lease before sending a model request. A second automatic restart
        // will see that durable guard and be rejected.
        let outcome = self.continue_turn_with_control(opts, control).await;
        self.budget.max_steps = original_steps;
        self.autonomy.semantic_compaction = original_compaction;
        self.delegation_enabled = original_delegation;
        outcome
    }

    /// This method is reached only after an explicit resume or a safe read-only
    /// schedule recovery. No approval grants or active shell are carried over.
    pub async fn continue_turn_with_control(
        &mut self,
        mut opts: TurnOptions,
        control: RunControl,
    ) -> Result<TurnOutcome> {
        let events = self.store.load_events(&self.session_id)?;
        let p = analyze(&events).context("当前会话没有可继续的断点")?;
        if self.last_event_id.as_ref() != Some(&p.details.last_event_id) {
            bail!("会话进度已经变化，请刷新后重试。");
        }
        opts.execution_mode = p.details.continuation_mode(opts.execution_mode);
        opts.images.clear();
        self.continuing_turn = true;
        let result = self.run_turn_with_control(p.prompt, opts, control).await;
        self.continuing_turn = false;
        result
    }

    /// Close the last on-wire group before sending another request. A fresh
    /// prompt discards outstanding calls. An explicit continuation may finish
    /// only idempotent local reads through the same policy dispatcher.
    pub(super) async fn prepare_interrupted_calls(
        &mut self,
        opts: &TurnOptions,
        control: &RunControl,
    ) -> Result<()> {
        if !self.continuing_turn && !self.replayed_session {
            return Ok(());
        }
        let events = self.store.load_events(&self.session_id)?;
        if events.last().map(|e| &e.event_id) != self.last_event_id.as_ref() {
            bail!("会话已被其他操作更新，请重新打开会话。")
        }
        self.replayed_session = false;
        let Some(p) = analyze(&events) else {
            return Ok(());
        };
        if self.continuing_turn {
            if p.details.continuation_mode(opts.execution_mode) != opts.execution_mode {
                bail!("当前断点的原始授权不允许提高执行权限。")
            }
            // Reusing a RunControl must not carry approval grants from its
            // interrupted turn. This runs under the exclusive session lease.
            control.deny_pending_approvals();
            control
                .session_allowed_tools
                .lock()
                .map_err(|_| anyhow::anyhow!("审批状态不可用"))?
                .clear();
            // Preserve the effective ceiling before the RecoveryGuard. Even a
            // crash between these two events cannot lose a narrowed permission.
            self.emit(EventKind::TurnPolicy {
                mode: opts.execution_mode,
            })?;
        }
        self.emit(EventKind::RecoveryGuard {
            uncertain: p.details.uncertain,
            read_only: p.details.read_only || opts.execution_mode == ExecutionMode::Plan,
        })?;
        let read_ctx = ToolContext {
            versions: self.versions.clone(),
            execution_mode: ExecutionMode::Plan,
            approved_calls: HashSet::new(),
            session_id: self.session_id.clone(),
            store: self.store.clone(),
            sandbox: self.sandbox.clone(),
            checkpoints: self.checkpoints.clone(),
            max_inline_bytes: self.budget.max_inline_tool_bytes,
            on_checkpoint: None,
            exec_review: None,
        };
        let approved_reads = self.effective_tool_specs(ExecutionMode::Plan);
        for item in p.pending {
            let call = item.call;
            let result = if self.continuing_turn
                && !item.denied
                && !control.is_aborted()
                && !control.shared_budget.exhausted()
                && self.total_usage.estimated_cost_usd < self.budget.max_cost_usd
                && self.budget.max_steps > 0
                && approved_reads.iter().any(|spec| spec.name == call.name)
                && locally_recoverable_read(&call.name)
            {
                if !item.started {
                    self.emit(EventKind::ToolCallStarted { call: call.clone() })?;
                }
                self.tools.dispatch(&call, &read_ctx).await
            } else {
                let content=if call.name == "update_task_plan" {
                    "The interrupted plan update has no durable successful receipt. Its proposed revision was discarded; the last acknowledged plan is retained."
                } else if item.denied {
                    "Previously denied. Do not retry without the user's explicit request."
                } else if item.started {
                    "Interrupted after dispatch. The result is unknown. Check actual state or receipt, do not repeat the operation."
                } else {
                    "Interrupted before execution. The prior call was cancelled. Recheck whether the action is still needed and get fresh authorization."
                }.to_string();
                ToolResult {
                    call_id: call.id,
                    tool_name: call.name,
                    ok: false,
                    total_bytes: content.len(),
                    content,
                    truncated: false,
                    artifact_id: None,
                    duration_ms: 0,
                }
            };
            self.record_tool_result(result)?;
        }
        if self.continuing_turn {
            // Use only persisted receipts, including the results of any local
            // reads just recovered above. A volatile plan cannot supersede them.
            let events = self.store.load_events(&self.session_id)?;
            self.set_task_plan(autonomy::recover_plan(&events));
            let policy = self.sandbox.policy().clone();
            let checkpoint_root = self.store.checkpoints_dir(&self.session_id);
            let control = control.clone();
            let evidence = tokio::task::spawn_blocking(move || {
                let history = recovery_receipts(&events);
                let versions = version_evidence(&events, &policy, &checkpoint_root, &control);
                let overview = evidence_overview(&history, &versions);
                format!(
                    "{overview}\n{}",
                    json!({"history":history,"current_versions":versions})
                )
            })
            .await?;
            let message = format!(
                "[恢复执行] {} 以原用户任务、最新用户纠正和实际回执为准，从未完成步骤继续。不得重复已经成功、被拒绝或结果未知的操作。失败的写入也可能已部分生效，请先核对现状。历史计划仅供参考，历史检查不能确认当前版本；本次版本核查仅证明核查时状态。摘要为运行时证据数据，按需查阅已有结果和产物。{}{}{}",
                p.details.message,
                if opts.execution_mode == ExecutionMode::Plan {
                    "当前仅可只读核查，不执行修改和外部操作。"
                } else {
                    ""
                },
                EVIDENCE_MARKER,
                evidence,
            );
            self.emit(EventKind::TurnResumed {
                message: message.clone(),
                uncertain: p.details.uncertain,
            })?;
            self.context.set_recovery_context(Some(message.clone()));
            self.context.push_message(Message::user(message));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn event(kind: EventKind) -> TraceEvent {
        TraceEvent::new("ses_test", None, kind)
    }
    fn user() -> TraceEvent {
        event(EventKind::UserMessage {
            content: "test task".into(),
            attachments: vec![],
        })
    }

    fn plan_turn(limit: usize) -> Vec<TraceEvent> {
        vec![
            user(),
            event(EventKind::TurnPolicy {
                mode: ExecutionMode::Plan,
            }),
            event(EventKind::InferenceConfigured {
                model: "fixture".into(),
                api: "fixture".into(),
                mode: "fixture".into(),
                context_tokens: 1024,
                step_limit: limit,
                worker_model: None,
                selection: None,
            }),
        ]
    }

    fn request(step: usize) -> TraceEvent {
        event(EventKind::LlmRequestStarted {
            step,
            estimated_tokens: 10,
            prefix_hash: "fixture".into(),
        })
    }

    fn read_call() -> ToolCall {
        ToolCall {
            id: "read".into(),
            name: "read_file".into(),
            arguments: json!({"path":"fixture.txt"}),
        }
    }

    fn response(calls: Vec<ToolCall>) -> TraceEvent {
        event(EventKind::LlmResponse {
            step: 1,
            content: String::new(),
            reasoning: None,
            tool_calls: calls,
            usage: Usage::default(),
            latency_ms: 0,
        })
    }

    fn read_receipt(call: &ToolCall) -> TraceEvent {
        event(EventKind::ToolCallCompleted {
            result: ToolResult {
                call_id: call.id.clone(),
                tool_name: call.name.clone(),
                ok: true,
                total_bytes: 7,
                content: "fixture".into(),
                truncated: false,
                artifact_id: None,
                duration_ms: 0,
            },
        })
    }

    fn reason(events: &[TraceEvent]) -> AutoResumeReason {
        inspect_interruption(events).unwrap().auto_resume.reason
    }

    #[test]
    fn continuation_permission_never_exceeds_original_or_any_later_restriction() {
        use ExecutionMode::{Ask, Auto, Plan};
        for (original, request, expected) in [
            (Auto, Auto, Auto),
            (Auto, Ask, Ask),
            (Auto, Plan, Plan),
            (Ask, Auto, Ask),
            (Ask, Ask, Ask),
            (Ask, Plan, Plan),
            (Plan, Auto, Plan),
            (Plan, Ask, Plan),
            (Plan, Plan, Plan),
        ] {
            let mut events = plan_turn(4);
            events[1] = event(EventKind::TurnPolicy { mode: original });
            let info = inspect_interruption(&events).unwrap();
            assert_eq!(info.continuation_mode(request), expected);
            assert_eq!(info.read_only, original == Plan);
            assert_eq!(info.execution_mode, original);
        }

        let mut events = plan_turn(4);
        events[1] = event(EventKind::TurnPolicy { mode: Auto });
        events.push(event(EventKind::TurnPolicy { mode: Ask }));
        let info = inspect_interruption(&events).unwrap();
        assert_eq!(info.continuation_mode(Auto), Ask); // crash before guard
        assert_eq!(info.auto_resume.reason, AutoResumeReason::AlreadyResumed);
        events.push(event(EventKind::RecoveryGuard {
            uncertain: false,
            read_only: false,
        }));
        events.push(event(EventKind::TurnPolicy { mode: Auto })); // forged escalation
        events.push(event(EventKind::RecoveryGuard {
            uncertain: false,
            read_only: false,
        }));
        assert_eq!(
            inspect_interruption(&events)
                .unwrap()
                .continuation_mode(Auto),
            Ask
        );
        events.push(event(EventKind::TurnPolicy { mode: Plan }));
        events.push(event(EventKind::RecoveryGuard {
            uncertain: false,
            read_only: true,
        }));
        events.push(event(EventKind::TurnPolicy { mode: Auto }));
        assert_eq!(
            inspect_interruption(&events)
                .unwrap()
                .continuation_mode(Auto),
            Plan
        );
        // A new user task has its own new, explicit authorization.
        events.push(user());
        events.push(event(EventKind::TurnPolicy { mode: Auto }));
        assert_eq!(
            inspect_interruption(&events)
                .unwrap()
                .continuation_mode(Auto),
            Auto
        );
    }

    #[test]
    fn legacy_recovery_does_not_infer_missing_approval_permissions() {
        use ExecutionMode::{Ask, Auto, Plan};
        let mut events = plan_turn(4);
        events[1] = event(EventKind::TurnPolicy { mode: Auto });
        let mut old = events.clone();
        old.remove(1); // older trace lost the original turn policy
        old.push(event(EventKind::TurnPolicy { mode: Auto }));
        assert_eq!(
            inspect_interruption(&old).unwrap().continuation_mode(Auto),
            Plan
        );
        let guard = event(EventKind::RecoveryGuard {
            uncertain: false,
            read_only: false,
        });
        events.push(guard.clone()); // old guard did not persist the resumed mode
        assert_eq!(
            inspect_interruption(&events)
                .unwrap()
                .continuation_mode(Auto),
            Ask
        );

        let mut known_auto = plan_turn(4);
        known_auto[1] = event(EventKind::TurnPolicy { mode: Auto });
        known_auto.push(event(EventKind::TurnPolicy { mode: Auto }));
        known_auto.push(guard);
        assert_eq!(
            inspect_interruption(&known_auto)
                .unwrap()
                .continuation_mode(Auto),
            Auto
        );
        known_auto.push(event(EventKind::RecoveryGuard {
            uncertain: true,
            read_only: true,
        }));
        assert_eq!(
            inspect_interruption(&known_auto)
                .unwrap()
                .continuation_mode(Auto),
            Plan
        );
    }

    #[test]
    fn auto_resume_requires_a_read_only_turn_with_a_known_original_allowance() {
        use AutoResumeReason::*;
        assert_eq!(reason(&[user()]), IncompleteEvidence);
        let mut events = plan_turn(3);
        assert_eq!(reason(&events), Eligible);
        assert_eq!(reason(&events[..2]), IncompleteEvidence);
        events.push(request(1));
        assert_eq!(reason(&events), UnknownProviderRequest);
        let call = read_call();
        events.push(response(vec![call.clone()]));
        assert_eq!(reason(&events), Eligible); // never dispatched local read
        events.push(event(EventKind::ToolCallStarted { call: call.clone() }));
        assert_eq!(reason(&events), Eligible); // idempotent local read
        events.push(read_receipt(&call));
        let info = inspect_interruption(&events).unwrap();
        assert_eq!(info.completed_tools, 1);
        assert_eq!(info.remaining_calls, 0);
        assert_eq!(info.auto_resume.remaining_steps, 2);
        assert_eq!(info.auto_resume.reason, Eligible);
        events.push(request(2));
        assert_eq!(reason(&events), UnknownProviderRequest);
        events.pop();
        events.push(event(EventKind::RecoveryGuard {
            uncertain: false,
            read_only: true,
        }));
        assert_eq!(reason(&events), AlreadyResumed);
        assert!(inspect_interruption(&events).is_some()); // explicit continuation persists

        let mut ask = plan_turn(3);
        ask[1] = event(EventKind::TurnPolicy {
            mode: ExecutionMode::Ask,
        });
        assert_eq!(reason(&ask), NotReadOnly);
        let mut finished = plan_turn(3);
        finished.extend([request(1), response(vec![])]);
        assert_eq!(reason(&finished), FinalResponseRecorded);
    }

    #[test]
    fn auto_resume_does_not_replay_stopped_denied_or_budget_exhausted_work() {
        use AutoResumeReason::*;
        let base = plan_turn(2);
        let mut events = base.clone();
        events.push(event(EventKind::RunAborted {
            reason: "user".into(),
        }));
        assert_eq!(reason(&events), UserStopped);
        events = base.clone();
        events.push(event(EventKind::BudgetGuardTriggered {
            reason: "budget".into(),
        }));
        assert_eq!(reason(&events), BudgetExhausted);
        events = plan_turn(1);
        events.extend([request(1), response(vec![read_call()])]);
        assert_eq!(reason(&events), BudgetExhausted);

        events = base.clone();
        let mut info = inspect_interruption(&events).unwrap();
        info.check_budget(&events, 2, 0.0);
        assert_eq!(info.auto_resume.reason, BudgetExhausted);

        let call = read_call();
        events.extend([
            request(1),
            response(vec![call.clone()]),
            event(EventKind::ToolCallStarted { call: call.clone() }),
            read_receipt(&call),
        ]);
        let mut info = inspect_interruption(&events).unwrap();
        info.check_budget(&events, 1, 1.0);
        assert_eq!(info.auto_resume.reason, BudgetExhausted);
        if let EventKind::LlmResponse { usage, .. } = &mut events[4].kind {
            usage.estimated_cost_usd = 0.5;
        }
        let mut info = inspect_interruption(&events).unwrap();
        info.check_budget(&events, 2, 0.25);
        assert_eq!(info.auto_resume.reason, BudgetExhausted);

        events = base;
        events.push(event(EventKind::ToolApprovalRequested {
            request_id: "pending".into(),
            call,
            preview: None,
        }));
        assert_eq!(reason(&events), ApprovalRequired);
        events.push(event(EventKind::ToolApprovalResolved {
            request_id: "pending".into(),
            decision: ApprovalDecision::Deny,
        }));
        assert_eq!(reason(&events), ApprovalDenied);
    }

    #[test]
    fn auto_resume_guards_outstanding_auxiliary_requests_mutations_and_merges() {
        use AutoResumeReason::*;
        let mut events = plan_turn(4);
        events.push(event(EventKind::AuxiliaryRequestStarted {
            source: "compaction".into(),
        }));
        assert_eq!(reason(&events), UnknownProviderRequest);
        events.push(event(EventKind::AuxiliaryUsageRecorded {
            source: "compaction".into(),
            usage: Usage::default(),
        }));
        assert_eq!(reason(&events), Eligible);
        let mut call = read_call();
        call.name = "apply_patch".into();
        events.extend([request(1), response(vec![call.clone()])]);
        assert_eq!(reason(&events), UnknownEffect);
        assert!(!inspect_interruption(&events).unwrap().uncertain);
        events.push(event(EventKind::ToolCallStarted { call }));
        let info = inspect_interruption(&events).unwrap();
        assert_eq!(info.auto_resume.reason, UnknownEffect);
        assert!(info.uncertain && info.read_only);

        let mut merge = plan_turn(4);
        merge.push(event(EventKind::WorkerMergePreview {
            subagent_id: "worker".into(),
            artifact_id: "fixture".into(),
            files: vec![],
            conflicts: vec![],
        }));
        let info = inspect_interruption(&merge).unwrap();
        assert_eq!(info.auto_resume.reason, UnknownEffect);
        assert!(info.uncertain && info.read_only);
    }

    #[test]
    fn auto_resume_rechecks_recorded_file_bytes_before_any_new_model_call() {
        let root = std::env::temp_dir().join(new_id("lizi_auto_resume_versions"));
        fs::create_dir_all(&root).unwrap();
        let store = EventStore::default_in_workspace(&root).unwrap();
        let checkpoint_root = store.checkpoints_dir("ses_fixture");
        fs::create_dir_all(checkpoint_root.parent().unwrap()).unwrap();
        fs::write(root.join("fixture.txt"), "original").unwrap();
        let policy = SandboxPolicy::default_for_workspace(&root).unwrap();
        let path = policy.resolve_workspace_read_path("fixture.txt").unwrap();
        let key = if cfg!(windows) {
            path.to_string_lossy().to_lowercase()
        } else {
            path.to_string_lossy().into_owned()
        };
        let versions = checkpoint_root.parent().unwrap().join("file_versions.json");
        let mut events = plan_turn(4);
        let call = read_call();
        events.extend([
            request(1),
            response(vec![call.clone()]),
            event(EventKind::ToolCallStarted { call: call.clone() }),
            read_receipt(&call),
        ]);
        let inspect = || {
            let mut info = inspect_interruption(&events).unwrap();
            info.check_workspace(&events, &policy, &checkpoint_root);
            info.auto_resume.reason
        };
        assert_eq!(inspect(), AutoResumeReason::WorkspaceUnverified);
        fs::write(
            &versions,
            json!({(key): {"digest":file_digest(b"original")}}).to_string(),
        )
        .unwrap();
        assert_eq!(inspect(), AutoResumeReason::Eligible);
        fs::write(root.join("fixture.txt"), "manual edit").unwrap();
        assert_eq!(inspect(), AutoResumeReason::WorkspaceChanged);
        fs::remove_file(root.join("fixture.txt")).unwrap();
        assert_eq!(inspect(), AutoResumeReason::WorkspaceChanged);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn denial_is_exact_scoped_and_ignores_runtime_bindings() {
        let mut call = ToolCall {
            id: "original".into(),
            name: "apply_patch".into(),
            arguments: json!({"path":"quote.txt","full_content":"synthetic"}),
        };
        let mut approved_call = call.clone();
        approved_call.arguments["expected_sha256"] = json!("internal-binding");
        approved_call.arguments["expected_resolved_path"] = json!("private-fixture-path");
        let mut events = vec![
            user(),
            event(EventKind::ToolApprovalRequested {
                request_id: "approval".into(),
                call: approved_call,
                preview: None,
            }),
            event(EventKind::ToolApprovalResolved {
                request_id: "approval".into(),
                decision: ApprovalDecision::Deny,
            }),
        ];
        call.id = "fresh-id".into();
        assert!(RecoveryDenials::from_events(&events)
            .denial_for(&call)
            .is_some());
        let mut independent = call.clone();
        independent.arguments["path"] = json!("other.txt");
        assert!(RecoveryDenials::from_events(&events)
            .denial_for(&independent)
            .is_none());
        events.push(user());
        assert!(RecoveryDenials::from_events(&events)
            .denial_for(&call)
            .is_none());
    }

    #[test]
    fn recovery_revision_reports_real_bytes_and_manual_change_without_file_contents() {
        let root = std::env::temp_dir().join(new_id("lizi_recovery_evidence"));
        fs::create_dir_all(&root).unwrap();
        let store = EventStore::default_in_workspace(&root).unwrap();
        let checkpoint_root = store.checkpoints_dir("ses_test");
        let path = root.join("fixture.txt");
        let id = CheckpointManager::new(&checkpoint_root)
            .write_checked(&path, None, b"synthetic-private-file-data", "fixture")
            .unwrap();
        let events = vec![
            user(),
            event(EventKind::CheckpointCreated {
                checkpoint_id: id,
                path: "fixture.txt".into(),
                reason: "before apply_patch".into(),
            }),
        ];
        let policy = SandboxPolicy::default_for_workspace(&root).unwrap();
        let ctrl = RunControl::new();
        let evidence = version_evidence(&events, &policy, &checkpoint_root, &ctrl);
        assert_eq!(evidence["files"][0]["status"], "confirmed");
        assert!(!evidence.to_string().contains("synthetic-private-file-data"));
        assert_eq!(evidence["files"][0]["path"], "fixture.txt");
        fs::write(&path, "manual edit").unwrap();
        let stale = version_evidence(&events, &policy, &checkpoint_root, &ctrl);
        assert_eq!(stale["files"][0]["status"], "stale_or_manual_change");
        assert_ne!(
            stale["files"][0]["expected_sha256"],
            stale["files"][0]["current_sha256"]
        );
        assert!(!stale.to_string().contains("manual edit"));
        let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(VERSION_FILE_BYTES + 1).unwrap();
        drop(file);
        assert_eq!(
            version_evidence(&events, &policy, &checkpoint_root, &ctrl)["files"][0]["status"],
            "unverified_size_or_type"
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn receipt_summary_is_bounded_and_does_not_copy_result_content() {
        let mut events = vec![user()];
        for index in 0..RECEIPTS_PER_STATUS + 4 {
            events.push(event(EventKind::ToolCallCompleted {
                result: ToolResult {
                    call_id: format!("call_{index}"),
                    tool_name: "exec_cmd".into(),
                    ok: true,
                    content: "synthetic_do_not_copy".to_string(),
                    truncated: false,
                    total_bytes: 21,
                    artifact_id: None,
                    duration_ms: 0,
                },
            }));
        }
        let evidence = recovery_receipts(&events);
        assert_eq!(
            evidence["receipts"]["write_or_action_receipt"]["total"],
            RECEIPTS_PER_STATUS + 4
        );
        assert_eq!(
            evidence["receipts"]["write_or_action_receipt"]["recent"]
                .as_array()
                .unwrap()
                .len(),
            RECEIPTS_PER_STATUS
        );
        assert!(!evidence.to_string().contains("synthetic_do_not_copy"));
    }

    #[test]
    fn unfinished_write_is_not_retried() {
        let call = ToolCall {
            id: "call1".into(),
            name: "exec_cmd".into(),
            arguments: json!({"command":"echo note"}),
        };
        let mut events = vec![
            event(EventKind::UserMessage {
                content: "sample".into(),
                attachments: vec![],
            }),
            event(EventKind::TurnPolicy {
                mode: ExecutionMode::Ask,
            }),
            event(EventKind::LlmResponse {
                step: 1,
                content: String::new(),
                reasoning: None,
                tool_calls: vec![call.clone()],
                usage: Usage::default(),
                latency_ms: 0,
            }),
        ];
        assert!(!inspect_interruption(&events).unwrap().uncertain);
        events.push(event(EventKind::ToolCallStarted { call }));
        let state = inspect_interruption(&events).unwrap();
        assert!(state.uncertain && state.read_only);
        assert_eq!(state.remaining_calls, 1);
        events.push(event(EventKind::RecoveryGuard {
            uncertain: true,
            read_only: true,
        }));
        events.push(event(EventKind::ToolCallCompleted {
            result: ToolResult {
                call_id: "call1".into(),
                tool_name: "exec_cmd".into(),
                ok: false,
                content: "missing receipt".into(),
                truncated: false,
                total_bytes: 15,
                artifact_id: None,
                duration_ms: 0,
            },
        }));
        let state = inspect_interruption(&events).unwrap();
        assert!(state.uncertain && state.read_only);
        assert_eq!(state.remaining_calls, 0);
        assert!(inspect_interruption(&events[..1]).unwrap().read_only);
        events.push(event(EventKind::TurnCompleted {
            status: TurnStatus::Unverified,
            verification_failure: None,
            steps: 1,
            final_answer: "ok".into(),
            total_usage: Usage::default(),
        }));
        assert!(inspect_interruption(&events).is_none());
    }
}

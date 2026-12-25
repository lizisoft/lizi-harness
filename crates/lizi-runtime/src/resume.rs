//! Resume a recorded turn without duplicating a user message or replaying an
//! external side effect. A tool start with no durable result is ambiguous.
use super::*;
use anyhow::{bail, Context};
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct Interruption {
    pub message: String,
    pub uncertain: bool,
    pub completed_tools: usize,
    pub remaining_calls: usize,
    pub last_event_id: String,
    pub read_only: bool,
    pub completed_steps: usize,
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
    let mut completed_tools = 0;
    let mut completed_steps = 0;
    let mut finished = false;
    // Legacy traces and a crash before the original policy was persisted
    // cannot prove that writes were authorized.
    let mut read_only = true;
    let mut previous_uncertainty = false;
    let mut verifier = false;
    let mut last_status = None;
    for ev in tail {
        match &ev.kind {
            EventKind::TurnPolicy { mode } => read_only = *mode == ExecutionMode::Plan,
            EventKind::RecoveryGuard {
                uncertain,
                read_only: guard,
            } => {
                read_only |= *guard;
                previous_uncertainty |= *uncertain;
                if *uncertain {
                    finished = false;
                }
            }
            EventKind::TurnResumed { uncertain, .. } => {
                finished = false;
                read_only |= *uncertain;
                previous_uncertainty |= *uncertain;
                last_status = None;
                verifier = false;
            }
            EventKind::LlmResponse { tool_calls, .. }
            | EventKind::WorkerPlanStarted { tool_calls } => {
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
                        if let Some(p) = pending.iter_mut().find(|p| p.call.id == *id) {
                            p.denied = true;
                        }
                    }
                }
            }
            EventKind::ToolCallStarted { call } => {
                if let Some(p) = pending.iter_mut().find(|p| p.call.id == call.id) {
                    p.started = true;
                }
            }
            EventKind::ToolCallCompleted { result } => {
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
        || pending
            .iter()
            .any(|p| p.started && !p.denied && has_uncertain_side_effect(&p.call.name));
    let why = match last_status {
        Some(TurnStatus::BudgetExhausted) => "上轮达到运行预算",
        Some(TurnStatus::Aborted) => "上轮已停止",
        Some(TurnStatus::Error) => "上轮遇到错误",
        _ => "上轮执行中断",
    };
    let message=format!("{why}。已记录 {completed_steps} 次模型回复和 {completed_tools} 项工具结果，另有 {} 项待核对。{}",
        pending.len(), if uncertain {"有操作已经开始但没有确认结果。继续时只读核查，请先核对现状，避免重复执行。"}
        else if read_only {"继续时保持只读。"} else {"继续时保留已完成步骤。写入和命令需重新确认。"});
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
            read_only: read_only || uncertain,
            completed_steps,
        },
    })
}

pub fn inspect_interruption(events: &[TraceEvent]) -> Option<Interruption> {
    analyze(events).map(|p| p.details)
}

impl LiziRuntime {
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
        opts.execution_mode = if p.details.read_only || opts.execution_mode == ExecutionMode::Plan {
            ExecutionMode::Plan
        } else {
            ExecutionMode::Ask
        };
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
        if p.details.read_only && self.continuing_turn && opts.execution_mode != ExecutionMode::Plan
        {
            bail!("当前断点只允许只读核对。")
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
            if !item.started {
                self.emit(EventKind::ToolCallStarted { call: call.clone() })?;
            }
            let result = if self.continuing_turn
                && !item.denied
                && !control.is_aborted()
                && approved_reads.iter().any(|spec| spec.name == call.name)
                && matches!(
                    call.name.as_str(),
                    "read_file" | "search_files" | "read_artifact"
                ) {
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
            let message = format!(
                "[恢复执行] {} 请结合已有结果从尚未完成的步骤继续，不重复执行已完成的操作。{}",
                p.details.message,
                if opts.execution_mode == ExecutionMode::Plan {
                    "当前仅可只读核查，不执行修改和外部操作。"
                } else {
                    ""
                }
            );
            self.emit(EventKind::TurnResumed {
                message: message.clone(),
                uncertain: p.details.uncertain,
            })?;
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

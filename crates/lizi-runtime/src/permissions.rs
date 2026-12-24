use super::*;

pub(super) enum Access {
    Granted,
    Denied,
    Aborted,
}

impl LiziRuntime {
    /// Compute the deterministic sorted list of tool specs visible to the LLM for this mode and depth.
    /// Exposes `save_memory` and `recall_memory`, plus `spawn_subagent` when `self.depth < MAX_SUBAGENT_DEPTH` (max depth 1).
    pub fn effective_tool_specs(&self, execution_mode: ExecutionMode) -> Vec<ToolSpec> {
        let all_specs = self.tools.specs();
        let mut specs: Vec<ToolSpec> = if execution_mode == ExecutionMode::Plan {
            all_specs
                .into_iter()
                .filter(|t| is_read_only_tool(&t.name))
                .collect()
        } else {
            all_specs
        };
        if execution_mode != ExecutionMode::Plan {
            specs.push(save_memory_spec());
        }
        specs.push(recall_memory_spec());
        if self.depth < MAX_SUBAGENT_DEPTH {
            specs.push(spawn_subagent_spec());
        }
        specs.sort_by(|a, b| a.name.cmp(&b.name));
        specs
    }

    /// Resolve the human decision before dispatch. The registered tool hook
    /// independently checks that the approved ID belongs to this exact call.
    pub(super) async fn authorize(
        &mut self,
        call: &ToolCall,
        ctx: &mut ToolContext,
        control: &RunControl,
    ) -> Result<Access> {
        ctx.approved_calls.clear();
        if ctx.execution_mode != ExecutionMode::Ask || !requires_approval(&call.name) {
            return Ok(Access::Granted);
        }
        if !control.is_tool_session_allowed(&call.name) {
            let request_id = new_id("apr");
            let rx = control.register_approval(&request_id);
            if let Err(err) = self.emit(EventKind::ToolApprovalRequested {
                request_id: request_id.clone(),
                call: call.clone(),
            }) {
                control.cancel_approval(&request_id);
                return Err(err);
            }
            let channel = self.approval_forward.as_ref().unwrap_or(&self.events_tx);
            if channel.receiver_count() == 0 {
                control.resolve_approval(&request_id, ApprovalDecision::Deny);
            }
            let decision = tokio::select! {
                biased;
                _ = control.wait_abort() => {
                    control.cancel_approval(&request_id);
                    return Ok(Access::Aborted);
                }
                res = rx => res.unwrap_or(ApprovalDecision::Deny),
            };
            self.emit(EventKind::ToolApprovalResolved { request_id, decision })?;
            match decision {
                ApprovalDecision::AllowOnce => {}
                ApprovalDecision::AllowSession => control.allow_tool_for_session(&call.name),
                ApprovalDecision::Deny => {
                    let content = format!("User denied execution of tool '{}'.", call.name);
                    let denied = ToolResult {
                        call_id: call.id.clone(),
                        tool_name: call.name.clone(),
                        ok: false,
                        total_bytes: content.len(),
                        content,
                        truncated: false,
                        artifact_id: None,
                        duration_ms: 0,
                    };
                    self.emit(EventKind::ToolCallStarted { call: call.clone() })?;
                    self.record_tool_result(denied)?;
                    return Ok(Access::Denied);
                }
            }
        }
        ctx.approved_calls.insert(call.id.clone());
        Ok(Access::Granted)
    }
}

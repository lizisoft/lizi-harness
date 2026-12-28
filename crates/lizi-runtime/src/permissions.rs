use super::*;

pub(super) enum Access {
    Granted,
    Denied,
    Aborted,
}

impl LiziRuntime {
    /// Compute the deterministic sorted list of tool specs visible to the LLM for this mode and depth.
    /// Includes only tool capabilities actually available in this turn.
    pub fn effective_tool_specs(&self, execution_mode: ExecutionMode) -> Vec<ToolSpec> {
        if self.provider.capabilities().tools == Some(false) {
            return Vec::new();
        }
        let mut all_specs = self.tools.specs();
        if !self.memory_enabled || !self.tools.is_project() {
            all_specs.retain(|tool| tool.name != "search_knowledge");
        }
        let mut specs: Vec<ToolSpec> = if execution_mode == ExecutionMode::Plan {
            all_specs
                .into_iter()
                .filter(|t| is_read_only_tool(&t.name))
                .collect()
        } else {
            all_specs
        };
        if self.isolated_worker {
            specs.retain(|t| {
                matches!(
                    t.name.as_str(),
                    "read_file" | "search_files" | "read_artifact" | "apply_patch"
                )
            });
            return specs;
        }
        if self.memory_enabled {
            if execution_mode != ExecutionMode::Plan && self.depth == 0 {
                specs.push(save_memory_spec());
            }
            specs.push(recall_memory_spec());
        }
        if self.delegation_allowed() {
            let mut spec = spawn_subagent_spec();
            spec.input_schema["properties"]["max_steps"]["maximum"] = json!(self.budget.max_steps);
            spec.description.push_str(&format!(
                " Limits for this turn: {} concurrent workers in the turn tree; current delegation depth {} of {}.",
                self.autonomy.worker_limit(),
                self.depth,
                self.autonomy.depth_limit()
            ));
            if self.depth > 0 {
                spec.input_schema["properties"]["read_only"]["const"] = json!(true);
                spec.description
                    .push_str(" This nested worker may delegate only read-only subtasks.");
            }
            specs.push(spec);
        }
        if self.autonomy.adaptive() && self.autonomy.planning_enabled && self.tools.is_project() {
            specs.push(autonomy::plan_spec());
        }
        specs.sort_by(|a, b| a.name.cmp(&b.name));
        specs
    }

    pub(super) async fn authorize(
        &mut self,
        call: &mut ToolCall,
        ctx: &mut ToolContext,
        control: &RunControl,
    ) -> Result<Access> {
        if call.name == "apply_patch"
            && ["raw_content", "merge_source"]
                .iter()
                .any(|key| call.arguments.get(key).is_some())
        {
            let content = "此字段仅供隔离副本合并使用，请使用常规文本编辑参数。".to_string();
            self.emit(EventKind::ToolCallStarted { call: call.clone() })?;
            self.record_tool_result(ToolResult {
                call_id: call.id.clone(),
                tool_name: call.name.clone(),
                ok: false,
                total_bytes: content.len(),
                content,
                truncated: false,
                artifact_id: None,
                duration_ms: 0,
            })?;
            return Ok(Access::Denied);
        }
        self.request_access(call, ctx, control, false).await
    }

    /// A proposed merge is a local action, not an extra tool call from the model.
    /// Its outcome is reported through the parent spawn call, never as an orphan result.
    pub(super) async fn authorize_worker_merge(
        &mut self,
        call: &mut ToolCall,
        ctx: &mut ToolContext,
        control: &RunControl,
    ) -> Result<Access> {
        self.request_access(call, ctx, control, true).await
    }

    async fn request_access(
        &mut self,
        call: &mut ToolCall,
        ctx: &mut ToolContext,
        control: &RunControl,
        merging: bool,
    ) -> Result<Access> {
        ctx.approved_calls.clear();
        let browser = call.name == "browser_run";
        let office = matches!(
            call.name.as_str(),
            "office_create" | "office_edit" | "office_compose"
        );
        let ask_once = merging
            || office
            || (browser && call.arguments.get("url").is_some_and(|v| !v.is_null()));
        if ctx.execution_mode == ExecutionMode::Plan {
            return Ok(if merging {
                Access::Denied
            } else {
                Access::Granted
            });
        }
        if ctx.execution_mode == ExecutionMode::Auto {
            ctx.approved_calls.insert(call.id.clone());
            return Ok(Access::Granted);
        }
        if !ask_once && !requires_approval(&call.name) {
            return Ok(Access::Granted);
        }

        // The same patch resolver drives the preview and commit. Bind the exact
        // preimage, including a non-existent target, without trusting model hashes.
        let preview = if office {
            match lizi_tools::office::prepare_office_preview(&call.name, &call.arguments, ctx) {
                Ok(mut data) => {
                    if let Some(args) = call.arguments.as_object_mut() {
                        for (binding, source) in [
                            ("expected_sha256", "before_sha256"),
                            ("expected_resolved_path", "resolved_path"),
                            ("expected_after_sha256", "after_sha256"),
                            ("expected_source_versions", "source_versions"),
                        ] {
                            args.insert(binding.to_owned(), data[source].clone());
                        }
                    }
                    if let Some(obj) = data.as_object_mut() {
                        obj.remove("resolved_path");
                    }
                    Some(data)
                }
                Err(err) => Some(json!({"error":format!("{err:#}")})),
            }
        } else if call.name == "apply_patch" {
            match lizi_tools::prepare_patch_preview(&call.arguments, ctx) {
                Ok(mut data) => {
                    if let Some(args) = call.arguments.as_object_mut() {
                        args.insert("expected_sha256".into(), data["before_sha256"].clone());
                        args.insert(
                            "expected_resolved_path".into(),
                            data["resolved_path"].clone(),
                        );
                    }
                    if let Some(obj) = data.as_object_mut() {
                        obj.remove("resolved_path");
                    }
                    Some(data)
                }
                Err(err) => Some(json!({"error":format!("{err:#}")})),
            }
        } else if matches!(call.name.as_str(), "exec_cmd" | "bg_exec" | "bg_input")
            || call.name.starts_with("mcp__")
        {
            let mode = ctx.sandbox.mode();
            Some(json!({"mode":mode, "shell":lizi_sandbox::sandbox_shell_name(mode)}))
        } else {
            None
        };
        let reject_reason = preview
            .as_ref()
            .and_then(|p| p["error"].as_str())
            .map(str::to_owned);
        let mut allowed =
            !ask_once && !browser && !office && control.is_tool_session_allowed(&call.name);
        if !allowed {
            let request_id = new_id("apr");
            let rx = control.register_approval(&request_id);
            if let Err(err) = self.emit(EventKind::ToolApprovalRequested {
                request_id: request_id.clone(),
                call: call.clone(),
                preview,
            }) {
                control.cancel_approval(&request_id);
                return Err(err);
            }
            let channel = self.approval_forward.as_ref().unwrap_or(&self.events_tx);
            if channel.receiver_count() == 0 {
                control.resolve_approval(&request_id, ApprovalDecision::Deny);
            }
            let mut decision = tokio::select! {
                biased;
                _ = control.wait_abort() => {
                    control.cancel_approval(&request_id);
                    self.emit(EventKind::ToolApprovalResolved { request_id, decision: ApprovalDecision::Deny })?;
                    return Ok(Access::Aborted);
                }
                res = rx => res.unwrap_or(ApprovalDecision::Deny),
            };
            if (ask_once || browser || office || reject_reason.is_some())
                && decision == ApprovalDecision::AllowSession
            {
                decision = ApprovalDecision::AllowOnce;
            }
            self.emit(EventKind::ToolApprovalResolved {
                request_id,
                decision,
            })?;
            allowed = decision != ApprovalDecision::Deny;
            if decision == ApprovalDecision::AllowSession {
                control.allow_tool_for_session(&call.name);
            }
        }
        if !allowed || reject_reason.is_some() {
            if !merging {
                let content = if !allowed {
                    format!("User denied execution of tool '{}'.", call.name)
                } else {
                    format!("Tool error: {}", reject_reason.unwrap_or_default())
                };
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
            }
            return Ok(Access::Denied);
        }
        ctx.approved_calls.insert(call.id.clone());
        Ok(Access::Granted)
    }
}

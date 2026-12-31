use super::*;

pub(super) enum WriterLease {
    Held(Option<std::fs::File>),
    Aborted,
}

impl LiziRuntime {
    pub(super) async fn acquire_workspace_writer(
        &self,
        control: &RunControl,
    ) -> Result<WriterLease> {
        if self.isolated_worker {
            return Ok(WriterLease::Held(None));
        }
        loop {
            if control.is_aborted() {
                return Ok(WriterLease::Aborted);
            }
            if let Some(guard) = self.store.try_writer_if_free()? {
                return Ok(WriterLease::Held(Some(guard)));
            }
            tokio::select! {
                biased;
                _ = control.wait_abort() => return Ok(WriterLease::Aborted),
                _ = tokio::time::sleep(std::time::Duration::from_millis(40)) => {}
            }
        }
    }

    pub async fn run_turn(&mut self, prompt: impl Into<String>) -> Result<TurnOutcome> {
        self.run_turn_with_control(prompt, TurnOptions::default(), RunControl::new())
            .await
    }

    /// Full turn execution with ReasoningEffort, Ask/Auto/Plan ExecutionMode, Image Attachments,
    /// LLM Semantic Compaction, Parallel Read-Only Tools, Isolated Subagents, Live Abort, and Mid-Turn Steering.
    pub async fn run_turn_with_control(
        &mut self,
        prompt: impl Into<String>,
        opts: TurnOptions,
        control: RunControl,
    ) -> Result<TurnOutcome> {
        if self.depth == 0 {
            control.shared_budget.start(
                self.budget.max_cost_usd,
                self.total_usage.estimated_cost_usd,
            );
        }
        // Children are scoped to the parent's lease; workspace writes serialize per mutation.
        let _session_lease = self.store.try_turn_writer(&self.session_id)?;
        if !control.is_aborted() {
            self.prepare_repo_map().await;
        }
        let prompt = prompt.into();
        if self.depth == 0 {
            self.prepare_interrupted_calls(&opts, &control).await?;
        }
        self.unresolved_merges = 0;
        self.refresh_knowledge(&prompt);
        let mut attempted = 0usize;
        let mode = opts.execution_mode;
        let mut outcome = match self
            .execute_turn(prompt, opts, control.clone(), &mut attempted)
            .await
        {
            Ok(outcome) => outcome,
            Err(e) => {
                let message = e.to_string();
                self.emit(EventKind::Error {
                    message: message.clone(),
                })?;
                TurnOutcome {
                    status: TurnStatus::Error,
                    verification_failure: None,
                    session_id: self.session_id.clone(),
                    final_answer: message,
                    steps: attempted,
                    total_usage: self.total_usage.clone(),
                    budget_stopped: false,
                    aborted: false,
                }
            }
        };
        control.close_input();
        self.publish_delivery(mode, &mut outcome).await?;
        self.emit(EventKind::TurnCompleted {
            status: outcome.status,
            verification_failure: outcome.verification_failure.clone(),
            steps: outcome.steps,
            final_answer: outcome.final_answer.clone(),
            total_usage: outcome.total_usage.clone(),
        })?;
        if !self.isolated_worker {
            self.record_experience_draft();
        }
        self.replayed_session = !matches!(
            outcome.status,
            TurnStatus::Verified
                | TurnStatus::Unverified
                | TurnStatus::VerificationFailed
                | TurnStatus::Partial
        );
        Ok(outcome)
    }

    pub(crate) async fn execute_turn(
        &mut self,
        prompt: String,
        opts: TurnOptions,
        control: RunControl,
        attempted: &mut usize,
    ) -> Result<TurnOutcome> {
        let effective_prompt = if opts.execution_mode == ExecutionMode::Plan {
            format!(
                "[PLAN MODE — READ-ONLY: Do NOT modify files or execute mutating commands. Inspect the workspace and produce a clear, actionable plan.]\n\n{}",
                prompt
            )
        } else {
            prompt.clone()
        };

        self.step_progress
            .start(&self.autonomy, self.budget.max_steps);
        self.context.set_runtime_guidance(None);
        if !self.continuing_turn {
            self.set_task_plan(None);
            self.context.set_verification_feedback(None);
            let message = Message::user_with_images(&effective_prompt, opts.images.clone());
            self.context.set_active_request(message.clone());
            self.context.push_message(message);
            let attachments = self
                .store
                .save_attachments(&self.session_id, &opts.images)?;
            self.emit(EventKind::UserMessage {
                content: prompt,
                attachments,
            })?;
            self.emit(EventKind::TurnPolicy {
                mode: opts.execution_mode,
            })?;
        }

        let tool_specs = self.effective_tool_specs(opts.execution_mode);
        let declared_tools: HashSet<&str> =
            tool_specs.iter().map(|spec| spec.name.as_str()).collect();
        let capabilities = self.provider.capabilities();
        self.emit(EventKind::InferenceConfigured {
            model: self.provider.model_name().to_string(),
            api: format!("{:?}", capabilities.api),
            mode: format!("{:?}", self.autonomy.mode),
            context_tokens: self.budget.max_context_tokens,
            step_limit: self.budget.max_steps,
            worker_model: self
                .worker_provider
                .as_ref()
                .map(|provider| provider.model_name().to_string()),
            selection: self.model_selection.clone(),
        })?;

        let mut steps = 0usize;
        let mut next_effort = None;
        let mut outstanding = None;
        let mut revision_status = None;
        let final_answer: String;
        let mut budget_stopped = false;
        let mut aborted = false;
        let mut verification = Verification::begin(self, &opts).await?;
        if self.continuing_turn && opts.execution_mode != ExecutionMode::Plan {
            verification.require_recheck();
        }
        let mut progress = progress::RepairProgress::default();
        // Continuations may run for many steps. Read the previous decisions once,
        // then refresh only when this run has actually registered another denial.
        let mut guard = self.recovery_denials()?;
        let mut seen_denials = self.review.denials;

        // An explicit work split from the UI is deterministic. It must not be
        // mistaken for a model completion or consume an artificial model step.
        let planned = std::mem::take(&mut self.planned_workers);
        if !planned.is_empty() {
            anyhow::ensure!(
                self.depth == 0
                    && self.delegation_allowed()
                    && !self.continuing_turn
                    && (2..=8).contains(&planned.len())
                    && planned.iter().all(|c| c.name == "spawn_subagent"
                        && c.arguments["isolation"] == "workspace"
                        && c.arguments["read_only"] == false)
                    && opts.execution_mode != ExecutionMode::Plan,
                "并行开发需要项目和多个独立的写入任务。"
            );
            self.emit(EventKind::WorkerPlanStarted {
                tool_calls: planned.clone(),
            })?;
            self.context
                .push_message(Message::assistant("", planned.clone()));
            self.step_progress.begin_calls(&planned);
            if self
                .execute_parallel_subagents(&planned, opts.execution_mode, &control)
                .await?
            {
                control.abort();
            }
            verification.observe(self).await?;
        }

        loop {
            if control.is_aborted() {
                aborted = true;
                self.emit(EventKind::RunAborted {
                    reason: "用户手动中断执行".into(),
                })?;
                final_answer = "[已由用户中断]".into();
                break;
            }

            // Inject any mid-turn Steering messages before next LLM step
            for steer_msg in control.drain_steers() {
                let message = Message::user(format!(
                    "[Mid-turn user steering / 中途插话指示]: {}",
                    steer_msg
                ));
                self.set_task_plan(None);
                self.context.set_active_steer(message.clone());
                self.context.push_message(message);
                self.emit(EventKind::UserSteered { content: steer_msg })?;
                if self.revision.is_some() {
                    self.context.set_verification_feedback(None);
                }
                next_effort = None;
                self.step_progress.mark_progress();
                self.context.set_runtime_guidance(None);
            }

            if steps >= self.budget.max_steps {
                budget_stopped = true;
                let reason = format!("max_steps ({}) reached", self.budget.max_steps);
                self.emit(EventKind::BudgetGuardTriggered {
                    reason: reason.clone(),
                })?;
                final_answer = format!("[Stopped by budget guard: {}]", reason);
                break;
            }
            if control.shared_budget.exhausted()
                || self.total_usage.estimated_cost_usd >= self.budget.max_cost_usd
            {
                budget_stopped = true;
                let reason = format!("max_cost_usd (${:.4}) exceeded", self.budget.max_cost_usd);
                self.emit(EventKind::BudgetGuardTriggered {
                    reason: reason.clone(),
                })?;
                final_answer = format!("[Stopped by budget guard: {}]", reason);
                break;
            }
            match self.step_progress.next_step(steps) {
                autonomy::StepDecision::Proceed => {}
                autonomy::StepDecision::Extended(new_limit) => {
                    self.emit(EventKind::AutonomyBudgetExtended {
                        previous_limit: steps,
                        new_limit,
                        reason: "已取得新的工具结果或用户指示，继续完成任务。".into(),
                    })?;
                }
                autonomy::StepDecision::Reconsider => {
                    let guidance = if self.revision.is_some() {
                        "近期重复操作没有取得新的文档证据。必要的分页、不同查询及新版本回读仍可使用；请根据已读证据和当前验收状态推进修复。若用户要求确已满足，直接提交候选进行独立复核。"
                    } else {
                        "The recent work window produced no new tool receipts. Reconsider the approach, choose a materially different diagnostic or summarize the concrete blocker. Avoid repeating identical calls."
                    };
                    self.context.set_runtime_guidance(Some(guidance.into()));
                    self.emit(EventKind::AutonomyBudgetExtended {
                        previous_limit: steps,
                        new_limit: steps.saturating_add(1),
                        reason: "近期未获得新的工具结果，追加一次调整方案的机会。".into(),
                    })?;
                }
                autonomy::StepDecision::Stalled => {
                    budget_stopped = true;
                    let reason = format!(
                        "已执行 {steps} 步，近期多次操作没有取得新结果，停止继续消耗运行预算。"
                    );
                    self.emit(EventKind::BudgetGuardTriggered {
                        reason: reason.clone(),
                    })?;
                    final_answer = reason;
                    break;
                }
            }

            // A scoped revision can request a single independent audit of its
            // validated snapshot. This uses the same request, limits and abort
            // controls as every agent step, with an independent read-only prompt.
            let review_context = self
                .revision
                .as_mut()
                .and_then(revision::RevisionGate::take_review_context);
            let reviewing_revision = review_context.is_some();
            if !reviewing_revision && self.maybe_compact(&tool_specs, &control).await? {
                aborted = true;
                self.emit(EventKind::RunAborted {
                    reason: "用户手动中断上下文压缩".into(),
                })?;
                final_answer = "[已由用户中断]".into();
                break;
            }

            // A compaction request may consume the last available credit.
            if control.shared_budget.exhausted() {
                continue;
            }
            steps += 1;
            *attempted = steps;
            let request_tools = if reviewing_revision {
                &[][..]
            } else {
                tool_specs.as_slice()
            };
            let resolution_hint = if reviewing_revision {
                None
            } else {
                self.revision
                    .as_mut()
                    .and_then(revision::RevisionGate::take_resolution_hint)
            };
            let one_shot_hint = resolution_hint.is_some();
            if let Some(hint) = resolution_hint {
                self.context.set_runtime_guidance(Some(hint));
            }
            let compiled = review_context.unwrap_or_else(|| {
                let mut compiled = self.context.compile(request_tools);
                if let Some(revision) = &self.revision {
                    revision.project_context(&mut compiled, self.budget.max_context_tokens);
                }
                compiled
            });
            if one_shot_hint {
                self.context.set_runtime_guidance(None);
            }
            if capabilities.vision == Some(false)
                && compiled
                    .messages
                    .iter()
                    .any(|message| !message.images.is_empty())
            {
                anyhow::bail!("当前模型声明不支持图片，请切换支持图像的模型或开启新的纯文字会话。");
            }
            self.emit(EventKind::LlmRequestStarted {
                step: steps,
                estimated_tokens: compiled.estimated_tokens,
                prefix_hash: compiled.prefix_hash.clone(),
            })?;

            let tx_text = self.events_tx.clone();
            let sid_text = self.session_id.clone();
            let parent_text = self.last_event_id.clone();
            let mut on_delta = move |chunk: &str| {
                if !reviewing_revision {
                    let _ = tx_text.send(TraceEvent::new(
                        &sid_text,
                        parent_text.clone(),
                        EventKind::LlmTextDelta {
                            delta: chunk.to_string(),
                        },
                    ));
                }
            };

            let tx_reason = self.events_tx.clone();
            let sid_reason = self.session_id.clone();
            let parent_reason = self.last_event_id.clone();
            let mut on_reasoning = move |chunk: &str| {
                if !reviewing_revision {
                    let _ = tx_reason.send(TraceEvent::new(
                        &sid_reason,
                        parent_reason.clone(),
                        EventKind::LlmReasoningDelta {
                            delta: chunk.to_string(),
                        },
                    ));
                }
            };

            let llm_opts = CompletionOptions {
                reasoning_effort: next_effort.take().unwrap_or(opts.reasoning_effort),
            };

            let completion_res = tokio::select! {
                _ = control.wait_abort() => {
                    aborted = true;
                    self.emit(EventKind::RunAborted { reason: "用户手动中断生成".into() })?;
                    final_answer = "[已由用户中断]".into();
                    break;
                }
                res = self.provider.complete(&compiled, request_tools, &llm_opts, &mut on_delta, &mut on_reasoning) => res,
            };

            let mut completion = match completion_res {
                Ok(completion) => completion,
                Err(error) => {
                    self.record_auxiliary_usage(
                        "request_failed".into(),
                        Usage {
                            estimated: true,
                            ..Default::default()
                        },
                    )?;
                    return Err(error);
                }
            };
            control
                .shared_budget
                .charge(completion.usage.estimated_cost_usd);
            if reviewing_revision {
                // Record real spending without making the auditor's interim
                // verdict or reasoning an assistant message in the work history.
                self.record_auxiliary_usage(
                    "revision_semantic_review".into(),
                    completion.usage.clone(),
                )?;
            } else {
                self.total_usage.add(&completion.usage);
                self.context.push_message(Message::assistant(
                    &completion.content,
                    completion.tool_calls.clone(),
                ));
                self.emit(EventKind::LlmResponse {
                    step: steps,
                    content: completion.content.clone(),
                    reasoning: completion.reasoning.clone(),
                    tool_calls: completion.tool_calls.clone(),
                    usage: completion.usage.clone(),
                    latency_ms: completion.latency_ms,
                })?;
            }

            if control.shared_budget.exhausted() && completion.usage.estimated_cost_usd > 0.0 {
                budget_stopped = true;
                let reason = "本次模型调用已用完可用预算，停止后续操作。".to_string();
                self.emit(EventKind::BudgetGuardTriggered {
                    reason: reason.clone(),
                })?;
                final_answer = reason;
                break;
            }
            if reviewing_revision || completion.tool_calls.is_empty() {
                // Check if user steered right while the final text was streaming!
                let late_steers = control.drain_steers();
                if !late_steers.is_empty() {
                    for s in late_steers {
                        let message = Message::user(format!(
                            "[Mid-turn user steering / 中途插话指示]: {}",
                            s
                        ));
                        self.set_task_plan(None);
                        self.context.set_active_steer(message.clone());
                        self.context.push_message(message);
                        self.emit(EventKind::UserSteered { content: s })?;
                        if self.revision.is_some() {
                            self.context.set_verification_feedback(None);
                        }
                        self.step_progress.mark_progress();
                        self.context.set_runtime_guidance(None);
                    }
                    continue;
                }

                if let Some(revision) = &mut self.revision {
                    let repeat_limit = self.autonomy.repeated_failures();
                    let decision = if reviewing_revision {
                        revision.finish_review(
                            &completion.content,
                            completion.tool_calls.is_empty(),
                            repeat_limit,
                        )
                    } else {
                        revision.check(
                            repeat_limit,
                            self.budget.max_context_tokens,
                            &completion.content,
                        )
                    };
                    match decision {
                        revision::Decision::Retry { report, changed } => {
                            self.context
                                .set_verification_feedback(Some(revision::feedback_text(&report)));
                            if changed {
                                self.step_progress.mark_progress();
                            }
                            continue;
                        }
                        revision::Decision::Review => {
                            self.step_progress.mark_progress();
                            continue;
                        }
                        revision::Decision::Accepted(answer) => {
                            if !control.finish_if_idle() {
                                continue;
                            }
                            revision_status = Some(TurnStatus::Verified);
                            final_answer = answer;
                            break;
                        }
                        revision::Decision::Question(question) => {
                            if !control.finish_if_idle() {
                                continue;
                            }
                            revision_status = Some(TurnStatus::Partial);
                            final_answer = question;
                            break;
                        }
                        revision::Decision::Stalled(reason) => {
                            if !control.finish_if_idle() {
                                continue;
                            }
                            verification.failure = Some(reason.clone());
                            revision_status = Some(TurnStatus::VerificationFailed);
                            final_answer = reason;
                            break;
                        }
                    }
                }

                match verification.finish(self, &control).await? {
                    verifier::Action::Abort => {
                        aborted = true;
                        self.emit(EventKind::RunAborted {
                            reason: "用户手动中断自动验证".into(),
                        })?;
                        final_answer = "[已由用户中断]".into();
                        break;
                    }
                    verifier::Action::Retry => {
                        if self.depth == 0 && self.autonomy.adaptive() && self.tools.is_project() {
                            next_effort = self.recovery_effort;
                        }
                        self.step_progress.mark_progress();
                        self.context.set_runtime_guidance(None);
                        continue;
                    }
                    verifier::Action::Finish => {}
                }
                if control
                    .steer_queue
                    .lock()
                    .is_ok_and(|q| !q.items.is_empty())
                {
                    continue;
                }
                if control.is_aborted() {
                    continue;
                }
                if verification.failure.is_none() {
                    match self.review_answer(
                        steps,
                        opts.execution_mode,
                        opts.reasoning_effort,
                        !control.shared_budget.exhausted(),
                    )? {
                        review::Decision::Reconsider(effort) => {
                            next_effort = Some(effort);
                            // Gives the model a chance to use this new diagnostic; the
                            // user-configured hard caps still run before every request.
                            self.step_progress.mark_progress();
                            continue;
                        }
                        review::Decision::Incomplete(reason) => {
                            if !control.finish_if_idle() {
                                continue;
                            }
                            final_answer = format!("任务部分完成。\n{reason}");
                            outstanding = Some(reason);
                            break;
                        }
                        review::Decision::Finish => {}
                    }
                }
                if !control.finish_if_idle() {
                    continue;
                }
                final_answer = match (&verification.failure, verification.automatic_summary()) {
                    (Some(reason), Some(_)) => format!("自动文件检查未通过。\n{reason}"),
                    (Some(reason), None) => format!("自动验证未通过，任务未验收。\n{reason}"),
                    (None, Some(summary)) if completion.content.is_empty() => summary.to_owned(),
                    // A dedicated evidence event carries the check, preserving the requested answer format.
                    (None, _) => completion.content,
                };
                break;
            }
            if self.continuing_turn {
                // Close only rejected operations, leaving independent calls available.
                if seen_denials != self.review.denials {
                    guard = self.recovery_denials()?;
                    seen_denials = self.review.denials;
                }
                let mut permitted = Vec::new();
                for call in completion.tool_calls {
                    if let Some(reason) = guard.denial_for(&call) {
                        self.emit(EventKind::ToolCallStarted { call: call.clone() })?;
                        self.record_tool_result(ToolResult {
                            call_id: call.id,
                            tool_name: call.name,
                            ok: false,
                            content: reason.to_string(),
                            total_bytes: reason.len(),
                            truncated: false,
                            artifact_id: None,
                            duration_ms: 0,
                        })?;
                    } else {
                        permitted.push(call);
                    }
                }
                completion.tool_calls = permitted;
                if completion.tool_calls.is_empty() {
                    continue;
                }
            }
            self.step_progress.begin_calls(&completion.tool_calls);

            let pending_checkpoints: Arc<Mutex<Vec<(String, String, String)>>> =
                Arc::new(Mutex::new(Vec::new()));
            let cp_collector = pending_checkpoints.clone();

            let mut tool_ctx = ToolContext {
                versions: self.versions.clone(),
                execution_mode: opts.execution_mode,
                approved_calls: HashSet::new(),
                session_id: self.session_id.clone(),
                store: self.store.clone(),
                sandbox: self.sandbox.clone(),
                checkpoints: self.checkpoints.clone(),
                max_inline_bytes: self.budget.max_inline_tool_bytes,
                exec_review: None,
                on_checkpoint: Some(Arc::new(move |id, path, reason| {
                    if let Ok(mut guard) = cp_collector.lock() {
                        guard.push((id, path, reason));
                    }
                })),
            };

            let all_subagents = completion.tool_calls.len() > 1
                && self.delegation_allowed()
                && declared_tools.contains("spawn_subagent")
                && completion
                    .tool_calls
                    .iter()
                    .all(|c| c.name == "spawn_subagent");

            let all_read_only = self.revision.is_none()
                && completion.tool_calls.len() > 1
                && capabilities.parallel_tools != Some(false)
                && completion.tool_calls.iter().all(|c| {
                    declared_tools.contains(c.name.as_str())
                        && is_read_only_tool(&c.name)
                        && self.isolated_tool_denial(c).is_none()
                });

            if all_subagents {
                if self
                    .execute_parallel_subagents(
                        &completion.tool_calls,
                        opts.execution_mode,
                        &control,
                    )
                    .await?
                {
                    aborted = true;
                }
                if completion
                    .tool_calls
                    .iter()
                    .any(|c| c.arguments["read_only"].as_bool() == Some(false))
                {
                    verification.observe(self).await?;
                }
            } else if all_read_only {
                if control.is_aborted() {
                    aborted = true;
                } else {
                    for call in &completion.tool_calls {
                        self.emit(EventKind::ToolCallStarted { call: call.clone() })?;
                    }
                    let futs = completion
                        .tool_calls
                        .iter()
                        .map(|call| self.tools.dispatch(call, &tool_ctx));

                    let results_opt = tokio::select! {
                        _ = control.wait_abort() => {
                            aborted = true;
                            None
                        }
                        results = join_all(futs) => Some(results),
                    };

                    if let Some(results) = results_opt {
                        let created_cps: Vec<(String, String, String)> = {
                            let mut guard = pending_checkpoints.lock().unwrap();
                            guard.drain(..).collect()
                        };
                        for (cp_id, path, reason) in created_cps {
                            self.emit(EventKind::CheckpointCreated {
                                checkpoint_id: cp_id,
                                path,
                                reason,
                            })?;
                        }
                        for result in results {
                            self.record_tool_result(result)?;
                        }
                    }
                }
            } else {
                for call in &completion.tool_calls {
                    if control.is_aborted() {
                        aborted = true;
                        break;
                    }

                    if let Some(content) = self.isolated_tool_denial(call) {
                        self.emit(EventKind::ToolCallStarted { call: call.clone() })?;
                        let result = ToolResult {
                            call_id: call.id.clone(),
                            tool_name: call.name.clone(),
                            ok: false,
                            total_bytes: content.len(),
                            content,
                            truncated: false,
                            artifact_id: None,
                            duration_ms: 0,
                        };
                        self.record_tool_result(result)?;
                        continue;
                    }

                    if !declared_tools.contains(call.name.as_str()) {
                        self.emit(EventKind::ToolCallStarted { call: call.clone() })?;
                        let content = if opts.execution_mode == ExecutionMode::Plan {
                            format!(
                                "Plan mode (read-only) blocked unavailable tool '{}'.",
                                call.name
                            )
                        } else {
                            format!("Tool '{}' is not available for the current model, session or execution mode.", call.name)
                        };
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
                        continue;
                    }

                    if call.name == "update_task_plan" {
                        self.emit(EventKind::ToolCallStarted { call: call.clone() })?;
                        let result = self.execute_task_plan(call);
                        if result.ok && self.review.has_reviewed() {
                            self.context.set_runtime_guidance(None);
                        }
                        self.record_tool_result(result)?;
                        continue;
                    }

                    if call.name == "save_memory" && opts.execution_mode != ExecutionMode::Plan {
                        let _writer = match self.acquire_workspace_writer(&control).await? {
                            WriterLease::Held(guard) => guard,
                            WriterLease::Aborted => {
                                aborted = true;
                                break;
                            }
                        };
                        self.emit(EventKind::ToolCallStarted { call: call.clone() })?;
                        let result = self.execute_save_memory(call)?;
                        drop(_writer);
                        self.record_tool_result(result)?;
                        continue;
                    }

                    if call.name == "recall_memory" {
                        self.emit(EventKind::ToolCallStarted { call: call.clone() })?;
                        let result = self.execute_recall_memory(call);
                        self.record_tool_result(result)?;
                        continue;
                    }

                    if call.name == "spawn_subagent" {
                        self.emit(EventKind::ToolCallStarted { call: call.clone() })?;
                        match self
                            .execute_spawn_subagent(call, opts.execution_mode, &control)
                            .await?
                        {
                            Some(result) => {
                                if call.arguments["read_only"].as_bool() == Some(false) {
                                    verification.observe(self).await?;
                                }
                                progress.record(self, call, result).await?;
                            }
                            None => {
                                aborted = true;
                                break;
                            }
                        }
                        continue;
                    }

                    let mut authorized = call.clone();
                    match self
                        .authorize(&mut authorized, &mut tool_ctx, &control)
                        .await?
                    {
                        permissions::Access::Granted => {}
                        permissions::Access::Denied => continue,
                        permissions::Access::Aborted => {
                            aborted = true;
                            break;
                        }
                    }
                    let call = &authorized;
                    let _writer = if !is_read_only_tool(&call.name) {
                        match self.acquire_workspace_writer(&control).await? {
                            WriterLease::Held(guard) => guard,
                            WriterLease::Aborted => {
                                aborted = true;
                                break;
                            }
                        }
                    } else {
                        None
                    };
                    self.emit(EventKind::ToolCallStarted { call: call.clone() })?;
                    let Some(result) = self
                        .dispatch_controlled(call, &mut tool_ctx, &control)
                        .await?
                    else {
                        aborted = true;
                        break;
                    };
                    drop(_writer);

                    let created_cps: Vec<(String, String, String)> = {
                        let mut guard = pending_checkpoints.lock().unwrap();
                        guard.drain(..).collect()
                    };
                    for (cp_id, path, reason) in created_cps {
                        self.emit(EventKind::CheckpointCreated {
                            checkpoint_id: cp_id,
                            path,
                            reason,
                        })?;
                    }

                    if !is_read_only_tool(&call.name) {
                        verification.observe(self).await?;
                    }

                    if self.revision.is_some() {
                        // These tools operate on the in-memory document. Their own
                        // structured receipts are the recovery evidence; filesystem
                        // heuristics would be unrelated to the candidate.
                        self.record_tool_result(result)?;
                        if self
                            .revision
                            .as_mut()
                            .is_some_and(|revision| revision.observe_read_progress(call))
                        {
                            self.step_progress.mark_progress();
                            self.context.set_runtime_guidance(None);
                        }
                    } else {
                        progress.record(self, call, result).await?;
                    }
                }
            }

            if !aborted && !control.is_aborted() {
                if let Some((update, changed)) = self
                    .revision
                    .as_mut()
                    .and_then(revision::RevisionGate::refresh_feedback)
                {
                    match update {
                        revision::FeedbackUpdate::Replace(report) => self
                            .context
                            .set_verification_feedback(Some(revision::feedback_text(&report))),
                        revision::FeedbackUpdate::Clear => {
                            self.context.set_verification_feedback(None)
                        }
                    }
                    if changed {
                        self.step_progress.mark_progress();
                        self.context.set_runtime_guidance(None);
                    }
                }
            }

            if aborted {
                self.emit(EventKind::RunAborted {
                    reason: "用户中断了工具执行".into(),
                })?;
                final_answer = "[已由用户中断]".into();
                break;
            }
        }

        let status = if aborted {
            TurnStatus::Aborted
        } else if budget_stopped {
            TurnStatus::BudgetExhausted
        } else if let Some(reason) = outstanding {
            verification.failure = Some(reason);
            TurnStatus::Partial
        } else if self.unresolved_merges > 0 {
            let mut message=format!("本轮有 {} 项修改未合并。请核对各子任务的方案与冲突，检查结果只适用于实际写入的文件。",self.unresolved_merges);
            if let Some(detail) = verification.failure.take() {
                message.push('\n');
                message.push_str(&detail);
            }
            verification.failure = Some(message);
            TurnStatus::Partial
        } else {
            revision_status.unwrap_or_else(|| verification.status())
        };
        Ok(TurnOutcome {
            status,
            verification_failure: verification.failure,
            session_id: self.session_id.clone(),
            final_answer,
            steps,
            total_usage: self.total_usage.clone(),
            budget_stopped,
            aborted,
        })
    }
}

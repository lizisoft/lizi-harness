use super::*;

impl LiziRuntime {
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
            control
                .shared_budget
                .start(self.budget.max_cost_usd, self.total_usage.estimated_cost_usd);
        }
        // Children are scoped to the parent's lease; explicit Plan turns can run concurrently.
        let _writer = if self.depth == 0 && opts.execution_mode != ExecutionMode::Plan {
            Some(self.store.try_writer()?)
        } else {
            None
        };
        if !control.is_aborted() {
            self.prepare_repo_map().await;
        }
        let mut attempted = 0usize;
        let outcome = match self
            .execute_turn(prompt.into(), opts, control, &mut attempted)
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
        self.emit(EventKind::TurnCompleted {
            status: outcome.status,
            verification_failure: outcome.verification_failure.clone(),
            steps: outcome.steps,
            final_answer: outcome.final_answer.clone(),
            total_usage: outcome.total_usage.clone(),
        })?;
        Ok(outcome)
    }

    async fn execute_turn(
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

        if !opts.images.is_empty() {
            self.context
                .push_message(Message::user_with_images(&effective_prompt, opts.images.clone()));
        } else {
            self.context.push_message(Message::user(&effective_prompt));
        }
        let attachments = self.store.save_attachments(&self.session_id, &opts.images)?;
        self.emit(EventKind::UserMessage {
            content: prompt,
            attachments,
        })?;

        let tool_specs = self.effective_tool_specs(opts.execution_mode);

        let mut steps = 0usize;
        let final_answer: String;
        let mut budget_stopped = false;
        let mut aborted = false;
        let mut verification = Verification::begin(self, &opts).await?;
        let mut progress = progress::RepairProgress::default();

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
                self.context.push_message(Message::user(format!(
                    "[Mid-turn user steering / 中途插话指示]: {}",
                    steer_msg
                )));
                self.emit(EventKind::UserSteered { content: steer_msg })?;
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

            if self.maybe_compact(&tool_specs, &control).await? {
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
            let compiled = self.context.compile(&tool_specs);
            self.emit(EventKind::LlmRequestStarted {
                step: steps,
                estimated_tokens: compiled.estimated_tokens,
                prefix_hash: compiled.prefix_hash.clone(),
            })?;

            let tx_text = self.events_tx.clone();
            let sid_text = self.session_id.clone();
            let parent_text = self.last_event_id.clone();
            let mut on_delta = move |chunk: &str| {
                let _ = tx_text.send(TraceEvent::new(
                    &sid_text,
                    parent_text.clone(),
                    EventKind::LlmTextDelta {
                        delta: chunk.to_string(),
                    },
                ));
            };

            let tx_reason = self.events_tx.clone();
            let sid_reason = self.session_id.clone();
            let parent_reason = self.last_event_id.clone();
            let mut on_reasoning = move |chunk: &str| {
                let _ = tx_reason.send(TraceEvent::new(
                    &sid_reason,
                    parent_reason.clone(),
                    EventKind::LlmReasoningDelta {
                        delta: chunk.to_string(),
                    },
                ));
            };

            let llm_opts = CompletionOptions {
                reasoning_effort: opts.reasoning_effort,
            };

            let completion_res = tokio::select! {
                _ = control.wait_abort() => {
                    aborted = true;
                    self.emit(EventKind::RunAborted { reason: "用户手动中断生成".into() })?;
                    final_answer = "[已由用户中断]".into();
                    break;
                }
                res = self.provider.complete(&compiled, &tool_specs, &llm_opts, &mut on_delta, &mut on_reasoning) => res,
            };

            let completion = match completion_res {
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
            control.shared_budget.charge(completion.usage.estimated_cost_usd);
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

            if control.shared_budget.exhausted() && completion.usage.estimated_cost_usd > 0.0 {
                budget_stopped = true;
                let reason = "本次模型调用已用完可用预算，停止后续操作。".to_string();
                self.emit(EventKind::BudgetGuardTriggered {
                    reason: reason.clone(),
                })?;
                final_answer = reason;
                break;
            }
            if completion.tool_calls.is_empty() {
                // Check if user steered right while the final text was streaming!
                let late_steers = control.drain_steers();
                if !late_steers.is_empty() {
                    for s in late_steers {
                        self.context.push_message(Message::user(format!(
                            "[Mid-turn user steering / 中途插话指示]: {}",
                            s
                        )));
                        self.emit(EventKind::UserSteered { content: s })?;
                    }
                    continue;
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
                    verifier::Action::Retry => continue,
                    verifier::Action::Finish => {}
                }
                if control.steer_queue.lock().is_ok_and(|q| !q.is_empty()) {
                    continue;
                }
                final_answer = match &verification.failure {
                    Some(reason) => format!("自动验证未通过，任务未验收。\n{}", reason),
                    None => completion.content,
                };
                break;
            }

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
                on_checkpoint: Some(Arc::new(move |id, path, reason| {
                    if let Ok(mut guard) = cp_collector.lock() {
                        guard.push((id, path, reason));
                    }
                })),
            };

            let all_subagents = completion.tool_calls.len() > 1
                && self.depth == 0
                && completion.tool_calls.iter().all(|c| c.name == "spawn_subagent");

            let all_read_only = completion.tool_calls.len() > 1
                && completion
                    .tool_calls
                    .iter()
                    .all(|c| is_read_only_tool(&c.name));

            if all_subagents {
                if self
                    .execute_parallel_subagents(&completion.tool_calls, opts.execution_mode, &control)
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

                    if call.name == "save_memory" && opts.execution_mode != ExecutionMode::Plan {
                        self.emit(EventKind::ToolCallStarted { call: call.clone() })?;
                        let result = self.execute_save_memory(call)?;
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

                    match self.authorize(call, &mut tool_ctx, &control).await? {
                        permissions::Access::Granted => {}
                        permissions::Access::Denied => continue,
                        permissions::Access::Aborted => {
                            aborted = true;
                            break;
                        }
                    }
                    self.emit(EventKind::ToolCallStarted { call: call.clone() })?;
                    let result = tokio::select! {
                        _ = control.wait_abort() => {
                            aborted = true;
                            break;
                        }
                        r = self.tools.dispatch(call, &tool_ctx) => r,
                    };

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

                    progress.record(self, call, result).await?;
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
        } else {
            verification.status()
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

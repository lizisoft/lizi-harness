use super::*;
use lizi_protocol::TurnStatus;
#[path = "workers.rs"]
mod workers;
use workers::{ProposedChange, WorkerWorkspace, WorkspaceSnapshot};

enum PreparedSubagent {
    Rejected(ToolResult),
    Ready {
        runtime: LiziRuntime,
        call: ToolCall,
        id: String,
        task: String,
        mode: ExecutionMode,
        start: Instant,
        effort: ReasoningEffort,
        workspace: Option<WorkerWorkspace>,
    },
}

struct FinishedSubagent {
    result: ToolResult,
    completion: Option<SubagentCompletion>,
    workspace: Option<WorkerWorkspace>,
}

struct SubagentCompletion {
    id: String,
    steps: usize,
    usage: Option<Usage>,
}

fn requested_read_only(call: &ToolCall) -> bool {
    call.arguments["read_only"].as_bool().unwrap_or(true)
}

fn requested_isolation(call: &ToolCall) -> bool {
    call.arguments["isolation"].as_str() == Some("workspace")
}

fn is_workspace_writer(call: &ToolCall, parent_mode: ExecutionMode) -> bool {
    requested_isolation(call) && !requested_read_only(call) && parent_mode != ExecutionMode::Plan
}

fn effective_child_mode(parent_mode: ExecutionMode, requested_read_only: bool) -> ExecutionMode {
    if requested_read_only {
        ExecutionMode::Plan
    } else {
        parent_mode
    }
}

fn tool_result(call: &ToolCall, start: Instant, ok: bool, content: String) -> ToolResult {
    ToolResult {
        call_id: call.id.clone(),
        tool_name: call.name.clone(),
        ok,
        total_bytes: content.len(),
        content,
        truncated: false,
        artifact_id: None,
        duration_ms: start.elapsed().as_millis() as u64,
    }
}

impl PreparedSubagent {
    async fn run(self, control: RunControl) -> FinishedSubagent {
        let (mut runtime, call, id, task, mode, start, effort, workspace) = match self {
            Self::Rejected(result) => {
                return FinishedSubagent {
                    result,
                    completion: None,
                    workspace: None,
                };
            }
            Self::Ready {
                runtime,
                call,
                id,
                task,
                mode,
                start,
                effort,
                workspace,
            } => (runtime, call, id, task, mode, start, effort, workspace),
        };

        let options = TurnOptions {
            reasoning_effort: effort,
            execution_mode: mode,
            images: Vec::new(),
            verify_command: None,
        };
        let outcome = Box::pin(runtime.run_turn_with_control(task, options, control)).await;
        let (steps, usage, ok, content) = match outcome {
            Ok(outcome) => {
                let ok = matches!(
                    outcome.status,
                    TurnStatus::Verified | TurnStatus::Unverified
                );
                let content = if ok {
                    outcome.final_answer
                } else {
                    let detail = outcome.verification_failure.unwrap_or(outcome.final_answer);
                    format!(
                        "Subagent ended with status {:?}. {}",
                        outcome.status, detail
                    )
                };
                let mut usage = outcome.total_usage;
                usage.estimated |=
                    matches!(outcome.status, TurnStatus::Error | TurnStatus::Aborted);
                (outcome.steps, Some(usage), ok, content)
            }
            Err(error) => (
                0,
                Some(Usage {
                    estimated: true,
                    ..Default::default()
                }),
                false,
                format!("Subagent execution failed: {error}"),
            ),
        };
        FinishedSubagent {
            result: tool_result(&call, start, ok, content),
            completion: Some(SubagentCompletion { id, steps, usage }),
            workspace,
        }
    }

    fn isolated(&self) -> bool {
        matches!(
            self,
            Self::Ready {
                workspace: Some(_),
                ..
            }
        )
    }
}

impl LiziRuntime {
    fn prepare_subagent(
        &mut self,
        call: &ToolCall,
        parent_mode: ExecutionMode,
        snapshot: Option<&Arc<WorkspaceSnapshot>>,
    ) -> Result<PreparedSubagent> {
        let start = Instant::now();
        let rejected = |message: String| {
            Ok(PreparedSubagent::Rejected(tool_result(
                call, start, false, message,
            )))
        };
        if !self.delegation_allowed() {
            return Ok(PreparedSubagent::Rejected(tool_result(
                call,
                start,
                false,
                format!("Subagent recursion denied: maximum subagent depth ({}) reached or delegation is unavailable in this worker/session.", self.autonomy.depth_limit()),
            )));
        }
        if self.depth > 0 && !requested_read_only(call) {
            return rejected("Nested delegation is restricted to read-only subtasks.".into());
        }

        let task = call.arguments["task"].as_str().unwrap_or("").trim();
        if task.is_empty() {
            return Ok(PreparedSubagent::Rejected(tool_result(
                call,
                start,
                false,
                "Tool error: missing non-empty 'task' string for spawn_subagent.".into(),
            )));
        }
        if !self
            .tools
            .specs()
            .iter()
            .any(|spec| spec.name == "apply_patch")
        {
            return rejected("Subagents require a project with local tools available.".into());
        }

        let mode = effective_child_mode(parent_mode, requested_read_only(call));
        let provider = self
            .worker_provider
            .as_ref()
            .unwrap_or(&self.provider)
            .clone();
        if mode != ExecutionMode::Plan && provider.capabilities().tools == Some(false) {
            return rejected("The configured worker model declares no tool support; it cannot perform a writable assignment. Choose a tool-capable worker or handle the edit in the parent.".into());
        }
        if let Some(isolation) = call.arguments.get("isolation") {
            if !matches!(isolation.as_str(), Some("shared" | "workspace")) {
                return rejected("isolation must be either 'shared' or 'workspace'.".into());
            }
        }
        if requested_isolation(call) && mode == ExecutionMode::Plan {
            return rejected("Workspace write isolation requires read_only=false and a writable parent execution mode.".into());
        }
        let steps = match call.arguments.get("max_steps") {
            Some(value) => match value.as_u64().and_then(|value| usize::try_from(value).ok()) {
                Some(steps) if steps >= 1 && steps <= self.budget.max_steps => steps,
                _ => {
                    return rejected(format!(
                        "max_steps must be within 1..={}",
                        self.budget.max_steps
                    ))
                }
            },
            None => {
                if self.autonomy.adaptive() {
                    self.budget.max_steps
                } else {
                    8.min(self.budget.max_steps)
                }
            }
        };
        if steps == 0 {
            return rejected("No model steps are available for this worker.".into());
        }
        let effort = match call.arguments.get("reasoning_effort") {
            Some(value) => match serde_json::from_value(value.clone()) {
                Ok(effort) => effort,
                Err(_) => return rejected("invalid reasoning_effort".into()),
            },
            None => ReasoningEffort::Off,
        };
        let role = match call.arguments.get("role") {
            Some(value) => match value.as_str() {
                Some(role) if role.chars().count() <= 300 => Some(role),
                _ => return rejected("role must be a string of at most 300 characters".into()),
            },
            None => None,
        };
        let workspace = if requested_isolation(call) {
            if !self
                .tools
                .specs()
                .iter()
                .any(|spec| spec.name == "apply_patch")
            {
                return rejected(
                    "Workspace isolation requires a project with file editing available.".into(),
                );
            }
            let Some(snapshot) = snapshot else {
                return rejected("The worker snapshot could not be prepared.".into());
            };
            let scope = match workers::writable_paths(call) {
                Ok(scope) => scope,
                Err(error) => return rejected(format!("Invalid worker scope: {error}")),
            };
            match snapshot.create_worker(scope) {
                Ok(workspace) => Some(workspace),
                Err(error) => {
                    return rejected(format!(
                        "Unable to prepare independent worker copy: {error}"
                    ))
                }
            }
        } else {
            if call.arguments.get("writable_paths").is_some() {
                return rejected("writable_paths requires isolation='workspace'.".into());
            }
            None
        };
        let id = new_id("sub");
        self.emit(EventKind::SubagentStarted {
            subagent_id: id.clone(),
            task: task.into(),
            read_only: mode == ExecutionMode::Plan,
        })?;

        let allow_nested = self.autonomy.adaptive()
            && mode == ExecutionMode::Plan
            && self.depth + 1 < self.autonomy.depth_limit()
            && workspace.is_none();
        let mut child_prompt = format!(
            "{DEFAULT_SYSTEM_PROMPT}\n\nYou are a child subagent ({id}). Complete ONLY the delegated subtask and return a concise, high-signal final summary of your findings or changes. {}",
            if allow_nested {
                "When it concretely helps this read-only assignment, you may delegate narrowly scoped read-only tasks. You are responsible for integrating and checking their receipts."
            } else {
                "You cannot delegate further tasks."
            }
        );
        if let Some(workspace) = &workspace {
            child_prompt.push_str(&format!("\nYou are working on an independent temporary project copy. Relative file edits stay in that copy until separately approved and merged by the parent. Use read_file, search_files, read_artifact and apply_patch only. Do not request shell execution, external tools, or shared memory writes. Report any tests or operations that the parent must perform. Writable scope: {:?}. Omitted {} private, linked, generated or oversized entries.",
                workspace.scope, snapshot.map_or(0, |snapshot| snapshot.skipped)));
            self.emit(EventKind::WorkerWorkspacePrepared {
                subagent_id: id.clone(),
                workspace: workspace.root().to_string_lossy().into_owned(),
                copied_files: workspace.copied_files(),
            })?;
        }
        let budget = BudgetConfig {
            max_steps: steps,
            max_context_tokens: self.budget.max_context_tokens.min(
                provider
                    .capabilities()
                    .prompt_budget(self.budget.max_context_tokens),
            ),
            ..self.budget.clone()
        };
        let mut runtime = LiziRuntime::start_new_with_kind(
            workspace.as_ref().map_or_else(
                || self.sandbox.policy().workspace_root.clone(),
                |workspace| workspace.root().to_owned(),
            ),
            self.store.clone(),
            provider,
            self.tools.clone(),
            workspace.as_ref().map_or_else(
                || self.sandbox.clone(),
                |workspace| workspace.sandbox(self.sandbox.as_ref()),
            ),
            budget,
            Some(child_prompt),
            SessionKind::Internal,
        )?
        .with_depth(self.depth + 1)
        .with_autonomy(self.autonomy.clone());
        runtime.delegation_read_only = allow_nested;
        if !self.memory_enabled {
            runtime = runtime.without_memory();
        }
        // The child logs locally and sends approval events directly to the live parent stream.
        runtime.approval_forward = Some(self.events_tx.clone());
        if let Some(workspace) = &workspace {
            runtime.isolated_worker = true;
            runtime.isolated_writable_paths = workspace.scope.clone();
        }

        Ok(PreparedSubagent::Ready {
            runtime,
            call: call.clone(),
            id,
            task: role.map_or_else(
                || task.to_owned(),
                |role| format!("Delegated role: {role}\n\n{task}"),
            ),
            mode,
            start,
            effort,
            workspace,
        })
    }

    fn finish_subagent(&mut self, finished: FinishedSubagent) -> Result<ToolResult> {
        if let Some(completion) = finished.completion {
            if let Some(usage) = completion.usage {
                self.record_auxiliary_usage(format!("subagent:{}", completion.id), usage)?;
            }
            self.emit(EventKind::SubagentCompleted {
                subagent_id: completion.id,
                summary: finished.result.content.clone(),
                steps: completion.steps,
            })?;
        }
        Ok(finished.result)
    }

    /// Review the complete fan-out before merging anything. Cross-worker and
    /// host-version conflicts are preserved as alternatives in parent artifacts.
    async fn review_and_merge_workers(
        &mut self,
        finished: &mut [FinishedSubagent],
        parent_mode: ExecutionMode,
        control: &RunControl,
    ) -> Result<()> {
        let mut changesets = Vec::with_capacity(finished.len());
        for child in finished.iter_mut() {
            let changes = match child
                .workspace
                .as_ref()
                .map(WorkerWorkspace::collect_changes)
            {
                Some(Ok(changes)) => changes,
                Some(Err(error)) => {
                    child.result.ok = false;
                    child
                        .result
                        .content
                        .push_str(&format!("\nWorker copy review failed: {error}"));
                    Vec::new()
                }
                None => Vec::new(),
            };
            changesets.push(changes);
        }
        let overlaps = workers::overlapping_paths(&changesets);
        for (child, mut changes) in finished.iter_mut().zip(changesets) {
            let (Some(workspace), Some(completion)) = (&child.workspace, &child.completion) else {
                continue;
            };
            workers::mark_overlapping(&mut changes, &overlaps);
            for change in &mut changes {
                if change.conflict.is_none() {
                    if !child.result.ok {
                        change.conflict = Some("worker did not complete successfully".into());
                    } else if let Err(error) = workspace.host_conflict(change) {
                        change.conflict = Some(error.to_string());
                    }
                }
            }
            let id = &completion.id;
            let artifact = self
                .store
                .save_artifact(&self.session_id, &workspace.review_artifact(&changes)?)?;
            let files: Vec<_> = changes
                .iter()
                .filter(|change| change.conflict.is_none())
                .map(|change| change.path.to_string_lossy().into_owned())
                .collect();
            let mut conflicts: Vec<_> = changes
                .iter()
                .filter_map(|change| {
                    change
                        .conflict
                        .as_ref()
                        .map(|reason| format!("{}: {reason}", change.path.display()))
                })
                .collect();
            if !child.result.ok && changes.is_empty() {
                conflicts.push("Worker failed or its copy could not be reviewed.".into());
            }
            self.emit(EventKind::WorkerMergePreview {
                subagent_id: id.clone(),
                artifact_id: artifact.clone(),
                files,
                conflicts: conflicts.clone(),
            })?;
            let mut merged = Vec::new();
            for change in changes.iter().filter(|change| change.conflict.is_none()) {
                let path = change.path.to_string_lossy().into_owned();
                if control.is_aborted() {
                    conflicts.push(format!("{path}: merge cancelled"));
                    continue;
                }
                match self
                    .merge_worker_file(id, &artifact, workspace, change, parent_mode, control)
                    .await
                {
                    Ok(()) => merged.push(path),
                    Err(error) => conflicts.push(format!("{path}: {error}")),
                }
            }
            self.emit(EventKind::WorkerMergeCompleted {
                subagent_id: id.clone(),
                merged_files: merged.clone(),
                conflicts: conflicts.clone(),
            })?;
            child.result.ok &= conflicts.is_empty();
            child.result.content.push_str(&format!(
                "\nWorker change review artifact: {artifact}. Merged {} file(s): {}.",
                merged.len(),
                if merged.is_empty() {
                    "(none)".into()
                } else {
                    merged.join(", ")
                }
            ));
            if !conflicts.is_empty() {
                child.result.content.push_str(&format!(
                    "\nUnmerged changes (alternatives in the review artifact):\n{}",
                    conflicts.join("\n")
                ));
            }
            child.result.total_bytes = child.result.content.len();
            // The review is a separate durable artifact. Keep its ID in the
            // result even when the inline child summary is short.
            if child.result.content.len() > self.budget.max_inline_tool_bytes {
                child.result.content = format!("{}\n[Additional worker changes in artifact {artifact}; inspect WorkerMergeCompleted for merge outcomes.]",
                    truncate_chars(&child.result.content, self.budget.max_inline_tool_bytes / 2));
                child.result.truncated = true;
            }
            child.result.artifact_id = Some(artifact);
        }
        Ok(())
    }

    async fn merge_worker_file(
        &mut self,
        worker_id: &str,
        artifact: &str,
        workspace: &WorkerWorkspace,
        change: &ProposedChange,
        parent_mode: ExecutionMode,
        control: &RunControl,
    ) -> Result<()> {
        workspace.host_conflict(change)?;
        let path = change.path.to_string_lossy().into_owned();
        let text = change
            .content
            .as_deref()
            .ok_or_else(|| anyhow::anyhow!("unsupported proposed file"))?;
        let mut call = ToolCall {
            id: new_id("merge"),
            name: "apply_patch".into(),
            arguments: json!({ "path": path, "raw_content": text, "expected_sha256": change.expected,
                "merge_source": worker_id, "merge_artifact_id": artifact }),
        };
        let checkpoints = Arc::new(Mutex::new(Vec::<(String, String, String)>::new()));
        let collector = checkpoints.clone();
        let mut ctx = ToolContext {
            versions: self.versions.clone(),
            execution_mode: parent_mode,
            approved_calls: HashSet::new(),
            session_id: self.session_id.clone(),
            store: self.store.clone(),
            sandbox: self.sandbox.clone(),
            checkpoints: self.checkpoints.clone(),
            max_inline_bytes: self.budget.max_inline_tool_bytes,
            exec_review: None,
            on_checkpoint: Some(Arc::new(move |id, path, reason| {
                if let Ok(mut checkpoints) = collector.lock() {
                    checkpoints.push((id, path, reason));
                }
            })),
        };
        match self
            .authorize_worker_merge(&mut call, &mut ctx, control)
            .await?
        {
            permissions::Access::Granted => {}
            permissions::Access::Denied => anyhow::bail!("merge approval denied"),
            permissions::Access::Aborted => anyhow::bail!("merge approval cancelled"),
        }
        // Revalidate location as well as byte version after the potentially
        // long human approval wait. apply_patch's expected digest is additionally
        // checked in the same write/checkpoint critical section.
        anyhow::ensure!(!control.is_aborted(), "merge cancelled");
        let _writer = match self.acquire_workspace_writer(control).await? {
            super::loop_exec::WriterLease::Held(guard) => guard,
            super::loop_exec::WriterLease::Aborted => anyhow::bail!("merge cancelled"),
        };
        workspace.host_conflict(change)?;
        let result = self.tools.dispatch(&call, &ctx).await;
        let created = checkpoints
            .lock()
            .map_err(|_| anyhow::anyhow!("checkpoint collector locked"))?
            .drain(..)
            .collect::<Vec<_>>();
        for (checkpoint_id, path, reason) in created {
            self.emit(EventKind::CheckpointCreated {
                checkpoint_id,
                path,
                reason,
            })?;
        }
        // This synthetic apply_patch is deliberately not a context ToolResult:
        // its originating model call is the encompassing spawn_subagent result.
        anyhow::ensure!(result.ok, "{}", result.content);
        Ok(())
    }

    /// Start read-only workers and explicitly isolated writers together,
    /// then review the whole batch and record results in call order.
    /// A shared abort signal lets children finish their own approval and trace cleanup.
    pub(super) async fn execute_parallel_subagents(
        &mut self,
        calls: &[ToolCall],
        parent_mode: ExecutionMode,
        control: &RunControl,
    ) -> Result<bool> {
        if control.is_aborted() {
            return Ok(true);
        }

        for call in calls {
            self.emit(EventKind::ToolCallStarted { call: call.clone() })?;
        }
        let snapshot = if self.delegation_allowed()
            && calls
                .iter()
                .any(|call| is_workspace_writer(call, parent_mode))
            && self
                .tools
                .specs()
                .iter()
                .any(|spec| spec.name == "apply_patch")
        {
            Some(self.worker_snapshot())
        } else {
            None
        };
        let mut prepared = Vec::with_capacity(calls.len());
        let mut slots = Vec::with_capacity(calls.len());
        let mut isolated_count = 0;
        for call in calls {
            let Some(slot) = control.try_worker_slot(self.autonomy.worker_limit()) else {
                prepared.push(PreparedSubagent::Rejected(tool_result(
                    call,
                    Instant::now(),
                    false,
                    format!("No available worker slot (maximum {} concurrent subtasks in this turn tree). Use a smaller batch or complete the remaining work after integrating these results.", self.autonomy.worker_limit()),
                )));
                slots.push(None);
                continue;
            };
            let child = if is_workspace_writer(call, parent_mode) {
                isolated_count += 1;
                if isolated_count > workers::MAX_ISOLATED_WORKERS {
                    PreparedSubagent::Rejected(tool_result(
                        call,
                        Instant::now(),
                        false,
                        format!(
                            "A batch may have at most {} isolated writers.",
                            workers::MAX_ISOLATED_WORKERS
                        ),
                    ))
                } else if let Some(Err(error)) = &snapshot {
                    PreparedSubagent::Rejected(tool_result(
                        call,
                        Instant::now(),
                        false,
                        format!("Cannot prepare isolated workspace: {error}"),
                    ))
                } else {
                    self.prepare_subagent(
                        call,
                        parent_mode,
                        snapshot
                            .as_ref()
                            .and_then(|snapshot| snapshot.as_ref().ok()),
                    )?
                }
            } else if requested_read_only(call) {
                self.prepare_subagent(call, parent_mode, None)?
            } else {
                PreparedSubagent::Rejected(tool_result(
                    call,
                    Instant::now(),
                    false,
                    "Parallel shared-workspace subagent batches are read-only. Submit this writable task in a separate, single spawn_subagent call, or explicitly set isolation='workspace' on writable workers for independent copies and reviewed merges.".into(),
                ))
            };
            if matches!(child, PreparedSubagent::Ready { .. }) {
                slots.push(Some(slot));
            } else {
                slots.push(None);
            }
            prepared.push(child);
        }
        let mut remaining = prepared
            .iter()
            .filter(|child| matches!(child, PreparedSubagent::Ready { .. }))
            .count();
        let reserve_parent = self.autonomy.adaptive();
        let pending = prepared.into_iter().zip(slots).map(|(child, slot)| {
            let child_control = if matches!(&child, PreparedSubagent::Ready { .. }) {
                let mut child_control = control.for_child(remaining, reserve_parent);
                if child.isolated() {
                    // Approval for writing inside a worker copy never grants
                    // session-wide permission to write to the host.
                    child_control.session_allowed_tools = Arc::default();
                }
                remaining -= 1;
                child_control
            } else {
                control.clone()
            };
            async move {
                let _slot = slot;
                child.run(child_control).await
            }
        });
        let mut finished = join_all(pending).await;
        self.review_and_merge_workers(&mut finished, parent_mode, control)
            .await?;
        for finished in finished {
            let result = self.finish_subagent(finished)?;
            self.record_tool_result(result)?;
        }

        Ok(control.is_aborted())
    }

    /// Run an isolated child and return its summary, or `None` after a parent abort.
    pub(super) async fn execute_spawn_subagent(
        &mut self,
        call: &ToolCall,
        parent_mode: ExecutionMode,
        control: &RunControl,
    ) -> Result<Option<ToolResult>> {
        if control.is_aborted() {
            return Ok(None);
        }
        let Some(_slot) = control.try_worker_slot(self.autonomy.worker_limit()) else {
            return Ok(Some(tool_result(
                call,
                Instant::now(),
                false,
                format!(
                    "No available worker slot (maximum {} concurrent subtasks in this turn tree).",
                    self.autonomy.worker_limit()
                ),
            )));
        };
        let snapshot = if self.delegation_allowed()
            && is_workspace_writer(call, parent_mode)
            && self
                .tools
                .specs()
                .iter()
                .any(|spec| spec.name == "apply_patch")
        {
            match self.worker_snapshot() {
                Ok(snapshot) => Some(snapshot),
                Err(error) => {
                    return Ok(Some(tool_result(
                        call,
                        Instant::now(),
                        false,
                        format!("Cannot prepare isolated workspace: {error}"),
                    )))
                }
            }
        } else {
            None
        };
        let prepared = self.prepare_subagent(call, parent_mode, snapshot.as_ref())?;
        let mut child_control = control.for_child(1, self.autonomy.adaptive());
        if prepared.isolated() {
            child_control.session_allowed_tools = Arc::default();
        }
        let mut finished = prepared.run(child_control).await;
        self.review_and_merge_workers(std::slice::from_mut(&mut finished), parent_mode, control)
            .await?;
        let result = self.finish_subagent(finished)?;
        Ok((!control.is_aborted()).then_some(result))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lizi_context::CompiledContext;
    use lizi_llm::LlmCompletion;
    use lizi_sandbox::{LocalGuardedSandbox, SandboxPolicy};
    use std::{fs, future::Future, path::Path, pin::Pin, time::Duration};

    #[derive(Default)]
    struct PatchProvider {
        repeat: bool,
        read_barrier: Option<Arc<tokio::sync::Barrier>>,
        write_barrier: Option<Arc<tokio::sync::Barrier>>,
    }

    impl LlmProvider for PatchProvider {
        fn provider_name(&self) -> &str {
            "subagent-test"
        }

        fn model_name(&self) -> &str {
            "subagent-test"
        }

        fn complete<'a, 'b, 'c, 'd, 'e, 'f, 'async_trait>(
            &'a self,
            context: &'b CompiledContext,
            _tools: &'c [ToolSpec],
            _opts: &'d CompletionOptions,
            _on_delta: &'e mut (dyn for<'chunk> FnMut(&'chunk str) + Send),
            _on_reasoning_delta: &'f mut (dyn for<'chunk> FnMut(&'chunk str) + Send),
        ) -> Pin<Box<dyn Future<Output = Result<LlmCompletion>> + Send + 'async_trait>>
        where
            'a: 'async_trait,
            'b: 'async_trait,
            'c: 'async_trait,
            'd: 'async_trait,
            'e: 'async_trait,
            'f: 'async_trait,
            Self: 'async_trait,
        {
            let has_tool_result = context
                .messages
                .iter()
                .any(|message| message.role == Role::Tool);
            let task = context
                .messages
                .iter()
                .find(|message| message.role == Role::User)
                .map(|message| message.content.as_str())
                .unwrap_or("");
            let path = if task.contains("second") {
                "second.txt"
            } else {
                "first.txt"
            };
            let is_read = task.contains("inspect");
            let read_barrier = if is_read && !has_tool_result {
                self.read_barrier.clone()
            } else if !has_tool_result {
                self.write_barrier.clone()
            } else {
                None
            };
            let tool_calls = if has_tool_result && !self.repeat {
                Vec::new()
            } else if is_read {
                vec![ToolCall {
                    id: new_id("read"),
                    name: "read_file".into(),
                    arguments: json!({ "path": path }),
                }]
            } else {
                let content = if task.contains("alternative") {
                    "alternate write"
                } else {
                    "child write"
                };
                vec![ToolCall {
                    id: new_id("patch"),
                    name: "apply_patch".into(),
                    arguments: json!({ "path": path, "full_content": content }),
                }]
            };
            Box::pin(async move {
                if let Some(barrier) = read_barrier {
                    barrier.wait().await;
                }
                Ok(LlmCompletion {
                    content: "child summary".into(),
                    reasoning: None,
                    tool_calls,
                    usage: Usage::default(),
                    latency_ms: 0,
                })
            })
        }
    }

    fn runtime(workspace: &Path, provider: PatchProvider) -> LiziRuntime {
        fs::create_dir_all(workspace).unwrap();
        let store = EventStore::new(workspace.join("test-store")).unwrap();
        let sandbox_policy = SandboxPolicy::default_for_workspace(workspace).unwrap();
        LiziRuntime::start_new(
            workspace.to_path_buf(),
            store,
            Arc::new(provider),
            Arc::new(ToolRegistry::with_core_tools()),
            Arc::new(LocalGuardedSandbox::new(sandbox_policy)),
            BudgetConfig::default(),
            None,
        )
        .unwrap()
    }

    fn spawn_call(task: &str, read_only: bool) -> ToolCall {
        ToolCall {
            id: new_id("delegate"),
            name: "spawn_subagent".into(),
            arguments: json!({ "task": task, "read_only": read_only }),
        }
    }

    fn isolated_call(task: &str, path: &str) -> ToolCall {
        ToolCall {
            arguments: json!({ "task": task, "read_only": false, "isolation": "workspace",
                "role": "developer", "reasoning_effort": "low", "max_steps": 5,
                "writable_paths": [path] }),
            ..spawn_call(task, false)
        }
    }

    #[tokio::test]
    async fn isolated_workers_edit_in_parallel_then_merge_with_individual_approval_and_rewind() {
        let tmp = std::env::temp_dir().join(new_id("lizi_iso_merge"));
        let mut runtime = runtime(
            &tmp,
            PatchProvider {
                write_barrier: Some(Arc::new(tokio::sync::Barrier::new(2))),
                ..Default::default()
            },
        );
        let host_first = tmp.join("first.txt");
        let host_second = tmp.join("second.txt");
        fs::write(&host_first, "dirty local version").unwrap();
        let control = RunControl::new();
        let mut events = runtime.subscribe();
        let calls = [
            isolated_call("first worker", "first.txt"),
            isolated_call("second worker", "second.txt"),
        ];
        let run = runtime.execute_parallel_subagents(&calls, ExecutionMode::Ask, &control);
        let approve = async {
            let mut roots = HashSet::new();
            let mut previews = 0;
            let mut approvals = 0;
            while approvals < 2 {
                match events.recv().await.unwrap().kind {
                    EventKind::WorkerWorkspacePrepared {
                        workspace,
                        copied_files,
                        ..
                    } => {
                        assert!(copied_files >= 1);
                        assert!(roots.insert(workspace.clone()));
                        assert!(!Path::new(&workspace).starts_with(&tmp));
                    }
                    EventKind::WorkerMergePreview { .. } => previews += 1,
                    EventKind::ToolApprovalRequested {
                        request_id,
                        call,
                        preview,
                        ..
                    } => {
                        assert_eq!(call.name, "apply_patch");
                        if call.arguments["merge_source"].is_null() {
                            assert!(control.resolve_approval(&request_id, ApprovalDecision::AllowOnce));
                            continue;
                        }
                        assert_eq!(roots.len(), 2);
                        assert!(previews > 0);
                        assert!(preview.is_some());
                        if approvals == 0 {
                            assert_eq!(
                                fs::read_to_string(&host_first).unwrap(),
                                "dirty local version"
                            );
                            assert!(!host_second.exists());
                        } else {
                            assert_eq!(fs::read_to_string(&host_first).unwrap(), "child write");
                            assert!(!host_second.exists());
                        }
                        assert!(
                            control.resolve_approval(&request_id, ApprovalDecision::AllowSession)
                        );
                        approvals += 1;
                    }
                    _ => {}
                }
            }
        };
        let (ran, _) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(run, approve)
        })
        .await
        .expect("both workers must reach the model barrier and each merge must be approved");
        assert!(!ran.unwrap());
        assert_eq!(fs::read_to_string(&host_first).unwrap(), "child write");
        assert_eq!(fs::read_to_string(&host_second).unwrap(), "child write");
        assert!(
            !control.is_tool_session_allowed("apply_patch"),
            "merge approval cannot grant future host writes"
        );
        let history = runtime.store.load_events(&runtime.session_id).unwrap();
        let cp = history
            .iter()
            .find_map(|event| match &event.kind {
                EventKind::CheckpointCreated {
                    checkpoint_id,
                    path,
                    ..
                } if path == "first.txt" => Some(checkpoint_id.clone()),
                _ => None,
            })
            .expect("host merge must create a rewindable checkpoint");
        assert_eq!(runtime.rewind(&cp).unwrap(), 1);
        assert_eq!(
            fs::read_to_string(&host_first).unwrap(),
            "dirty local version"
        );
        assert!(history.iter().filter(|event| matches!(&event.kind, EventKind::ToolCallCompleted { result } if result.tool_name == "spawn_subagent" && result.ok)).count() == 2);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn isolated_workers_auto_merge_without_approval_in_auto_mode() {
        let tmp = std::env::temp_dir().join(new_id("lizi_iso_auto_merge"));
        let mut runtime = runtime(
            &tmp,
            PatchProvider {
                write_barrier: Some(Arc::new(tokio::sync::Barrier::new(2))),
                ..Default::default()
            },
        );
        let host_first = tmp.join("first.txt");
        let host_second = tmp.join("second.txt");
        fs::write(&host_first, "dirty local version").unwrap();
        let control = RunControl::new();
        let calls = [
            isolated_call("first worker", "first.txt"),
            isolated_call("second worker", "second.txt"),
        ];
        let aborted = tokio::time::timeout(
            Duration::from_secs(10),
            runtime.execute_parallel_subagents(&calls, ExecutionMode::Auto, &control),
        )
        .await
        .expect("auto merge must complete without waiting for approval")
        .unwrap();
        assert!(!aborted);
        assert_eq!(fs::read_to_string(&host_first).unwrap(), "child write");
        assert_eq!(fs::read_to_string(&host_second).unwrap(), "child write");
        let history = runtime.store.load_events(&runtime.session_id).unwrap();
        assert!(!history
            .iter()
            .any(|event| matches!(&event.kind, EventKind::ToolApprovalRequested { .. })));
        let cp = history
            .iter()
            .find_map(|event| match &event.kind {
                EventKind::CheckpointCreated {
                    checkpoint_id,
                    path,
                    ..
                } if path == "first.txt" => Some(checkpoint_id.clone()),
                _ => None,
            })
            .expect("auto merge must still create a rewindable checkpoint");
        assert_eq!(runtime.rewind(&cp).unwrap(), 1);
        assert_eq!(
            fs::read_to_string(&host_first).unwrap(),
            "dirty local version"
        );
        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn isolated_workers_preserve_same_file_alternatives_without_overwriting_host() {
        let tmp = std::env::temp_dir().join(new_id("lizi_iso_conflict"));
        let mut runtime = runtime(
            &tmp,
            PatchProvider {
                write_barrier: Some(Arc::new(tokio::sync::Barrier::new(2))),
                ..Default::default()
            },
        );
        let file = tmp.join("first.txt");
        fs::write(&file, "uncommitted source").unwrap();
        let calls = [
            isolated_call("first worker", "first.txt"),
            isolated_call("first alternative", "first.txt"),
        ];
        let control = RunControl::new();
        assert!(!tokio::time::timeout(
            Duration::from_secs(10),
            runtime.execute_parallel_subagents(&calls, ExecutionMode::Auto, &control)
        )
        .await
        .unwrap()
        .unwrap());
        assert_eq!(fs::read_to_string(file).unwrap(), "uncommitted source");
        let history = runtime.store.load_events(&runtime.session_id).unwrap();
        assert!(!history.iter().any(|event| matches!(
            &event.kind,
            EventKind::ToolApprovalRequested { .. } | EventKind::CheckpointCreated { .. }
        )));
        let artifacts: Vec<_> = history
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::WorkerMergePreview {
                    artifact_id,
                    conflicts,
                    files,
                    ..
                } => {
                    assert!(files.is_empty());
                    assert!(conflicts[0].contains("其他子任务也改动"));
                    Some(
                        runtime
                            .store
                            .read_artifact(&runtime.session_id, artifact_id)
                            .unwrap(),
                    )
                }
                _ => None,
            })
            .collect();
        assert_eq!(artifacts.len(), 2);
        assert!(artifacts[0].contains("child write"));
        assert!(artifacts[1].contains("alternate write"));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn isolated_worker_merge_detects_manual_host_write_during_approval() {
        let tmp = std::env::temp_dir().join(new_id("lizi_iso_manual"));
        let mut runtime = runtime(&tmp, PatchProvider::default());
        let file = tmp.join("first.txt");
        fs::write(&file, "original").unwrap();
        let control = RunControl::new();
        let mut events = runtime.subscribe();
        let call = isolated_call("first worker", "first.txt");
        let run = runtime.execute_spawn_subagent(&call, ExecutionMode::Ask, &control);
        let approve = async {
            loop {
                if let EventKind::ToolApprovalRequested {
                    request_id, call, ..
                } = events.recv().await.unwrap().kind
                {
                    if call.arguments["merge_source"].is_null() {
                        assert!(control.resolve_approval(&request_id, ApprovalDecision::AllowOnce));
                        continue;
                    }
                    fs::write(&file, "manual edit").unwrap();
                    assert!(control.resolve_approval(&request_id, ApprovalDecision::AllowOnce));
                    break;
                }
            }
        };
        let (result, _) = tokio::time::timeout(Duration::from_secs(10), async {
            tokio::join!(run, approve)
        })
        .await
        .unwrap();
        let result = result.unwrap().unwrap();
        assert!(!result.ok);
        assert_eq!(fs::read_to_string(&file).unwrap(), "manual edit");
        assert!(result.content.contains("原文件已在分工后改变"));
        assert!(runtime
            .store
            .read_artifact(&runtime.session_id, result.artifact_id.as_deref().unwrap())
            .unwrap()
            .contains("child write"));
        let history = runtime.store.load_events(&runtime.session_id).unwrap();
        assert!(!history
            .iter()
            .any(|event| matches!(&event.kind, EventKind::CheckpointCreated { .. })));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn isolated_worker_cannot_write_outside_delegated_path() {
        let tmp = std::env::temp_dir().join(new_id("lizi_iso_scope"));
        let mut runtime = runtime(&tmp, PatchProvider::default());
        let call = isolated_call("first worker", "second.txt");
        let result = runtime
            .execute_spawn_subagent(&call, ExecutionMode::Auto, &RunControl::new())
            .await
            .unwrap()
            .unwrap();
        assert!(result.content.contains("Merged 0 file(s)"));
        assert!(!tmp.join("first.txt").exists());
        let child_sessions = internal_session_ids(&runtime.store, &runtime.session_id);
        let trace = runtime.store.load_events(&child_sessions[0]).unwrap();
        assert!(trace.iter().any(|event| matches!(&event.kind, EventKind::ToolCallCompleted { result } if !result.ok && result.content.contains("outside delegated writable_paths"))));
        let _ = fs::remove_dir_all(&tmp);
    }

    fn internal_session_ids(store: &EventStore, parent: &str) -> Vec<String> {
        let parent_dir = store.session_dir(parent);
        let visible = store.list_sessions().unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].session_id, parent);

        fs::read_dir(parent_dir.parent().unwrap())
            .unwrap()
            .map(|entry| entry.unwrap())
            .filter(|entry| entry.file_type().unwrap().is_dir())
            .map(|entry| entry.file_name().into_string().unwrap())
            .filter(|id| id != parent)
            .inspect(|id| assert_eq!(store.load_meta(id).unwrap().kind, SessionKind::Internal))
            .collect()
    }

    #[test]
    fn effective_mode_never_grants_more_than_parent_or_request() {
        for mode in [ExecutionMode::Plan, ExecutionMode::Ask, ExecutionMode::Auto] {
            assert_eq!(effective_child_mode(mode, true), ExecutionMode::Plan);
            assert_eq!(effective_child_mode(mode, false), mode);
        }
    }

    #[tokio::test]
    async fn ask_writers_submitted_individually_use_parent_approval_and_keep_child_traces() {
        let tmp = std::env::temp_dir().join(new_id("lizi_sub_approval"));
        let mut runtime = runtime(&tmp, PatchProvider::default());
        let mut events = runtime.subscribe();
        let root_session = runtime.session_id.clone();
        let store = runtime.store.clone();
        let control = RunControl::new();
        control.steer("parent only");
        let first_file = tmp.join("first.txt");
        let second_file = tmp.join("second.txt");
        let calls = [spawn_call("first", false), spawn_call("second", false)];

        let run = async {
            for call in &calls {
                assert!(runtime
                    .execute_spawn_subagent(call, ExecutionMode::Ask, &control)
                    .await
                    .unwrap()
                    .is_some());
            }
        };
        let approve = async {
            let mut requests = HashMap::new();
            let mut resolved = 0;
            while resolved < calls.len() {
                let event = events.recv().await.unwrap();
                match event.kind {
                    EventKind::ToolApprovalRequested {
                        request_id, call, ..
                    } => {
                        assert_ne!(event.session_id, root_session);
                        let decision = match call.arguments["path"].as_str() {
                            Some("first.txt") => {
                                assert!(!first_file.exists());
                                ApprovalDecision::Deny
                            }
                            Some("second.txt") => {
                                assert_eq!(resolved, 1, "writers must be submitted separately");
                                assert!(!second_file.exists());
                                ApprovalDecision::AllowSession
                            }
                            path => panic!("unexpected approval path: {path:?}"),
                        };
                        assert!(control.resolve_approval(&request_id, decision));
                        requests.insert(request_id, decision);
                    }
                    EventKind::ToolApprovalResolved {
                        request_id,
                        decision,
                    } => {
                        assert_ne!(event.session_id, root_session);
                        assert_eq!(requests.remove(&request_id), Some(decision));
                        resolved += 1;
                    }
                    EventKind::LlmResponse { .. } => {
                        panic!("child model output was forwarded to the parent");
                    }
                    _ => {}
                }
            }
        };
        tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(run, approve) })
            .await
            .expect("child approval must reach the parent before completion");

        assert!(!first_file.exists());
        assert_eq!(fs::read_to_string(second_file).unwrap(), "child write");
        assert!(control.is_tool_session_allowed("apply_patch"));
        assert_eq!(control.drain_steers(), ["parent only"]);
        let parent_events = store.load_events(&root_session).unwrap();
        assert!(!parent_events.iter().any(|event| matches!(
            event.kind,
            EventKind::ToolApprovalRequested { .. }
                | EventKind::ToolApprovalResolved { .. }
                | EventKind::LlmResponse { .. }
        )));
        let child_sessions = internal_session_ids(&store, &root_session);
        assert_eq!(child_sessions.len(), 2);
        for session in child_sessions {
            let child_events = store.load_events(&session).unwrap();
            assert!(child_events
                .iter()
                .any(|event| matches!(event.kind, EventKind::ToolApprovalRequested { .. })));
            assert!(child_events
                .iter()
                .any(|event| matches!(event.kind, EventKind::ToolApprovalResolved { .. })));
            assert!(child_events
                .iter()
                .any(|event| matches!(event.kind, EventKind::LlmResponse { .. })));
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn mixed_parallel_batch_runs_its_readers_concurrently_and_rejects_the_writer() {
        let tmp = std::env::temp_dir().join(new_id("lizi_sub_parallel_read"));
        let mut runtime = runtime(
            &tmp,
            PatchProvider {
                read_barrier: Some(Arc::new(tokio::sync::Barrier::new(2))),
                ..PatchProvider::default()
            },
        );
        fs::write(tmp.join("first.txt"), "readable first").unwrap();
        fs::write(tmp.join("second.txt"), "readable second").unwrap();

        let calls = [
            spawn_call("first", false),
            spawn_call("inspect first", true),
            ToolCall {
                arguments: json!({ "task": "inspect second" }),
                ..spawn_call("inspect second", true)
            },
        ];
        let control = RunControl::new();
        assert!(!tokio::time::timeout(
            Duration::from_secs(5),
            runtime.execute_parallel_subagents(&calls, ExecutionMode::Auto, &control),
        )
        .await
        .expect("both readers must enter their model concurrently")
        .unwrap());

        assert_eq!(
            fs::read_to_string(tmp.join("first.txt")).unwrap(),
            "readable first"
        );
        assert_eq!(
            fs::read_to_string(tmp.join("second.txt")).unwrap(),
            "readable second"
        );
        let events = runtime.store.load_events(&runtime.session_id).unwrap();
        let started: Vec<_> = events
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::SubagentStarted {
                    task, read_only, ..
                } => Some((task.as_str(), *read_only)),
                _ => None,
            })
            .collect();
        assert_eq!(started, [("inspect first", true), ("inspect second", true)]);
        let results: Vec<_> = events
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::ToolCallCompleted { result } => Some(result),
                _ => None,
            })
            .collect();
        assert_eq!(results.len(), calls.len());
        for (call, result) in calls.iter().zip(&results) {
            assert_eq!(call.id, result.call_id);
        }
        assert!(!results[0].ok);
        assert!(results[0].content.contains("separate, single"));
        assert!(results[1..].iter().all(|result| result.ok));

        let child_sessions = internal_session_ids(&runtime.store, &runtime.session_id);
        assert_eq!(child_sessions.len(), 2);
        for session in child_sessions {
            let events = runtime.store.load_events(&session).unwrap();
            assert!(events.iter().any(|event| matches!(
                &event.kind,
                EventKind::ToolCallCompleted { result } if result.tool_name == "read_file" && result.ok
            )));
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn parallel_batch_rejects_all_writers_without_launching_them() {
        let tmp = std::env::temp_dir().join(new_id("lizi_sub_batched_writers"));
        let mut runtime = runtime(&tmp, PatchProvider::default());
        let calls = [spawn_call("first", false), spawn_call("second", false)];

        let aborted = runtime
            .execute_parallel_subagents(&calls, ExecutionMode::Auto, &RunControl::new())
            .await
            .unwrap();
        assert!(!aborted);
        assert!(!tmp.join("first.txt").exists());
        assert!(!tmp.join("second.txt").exists());
        assert!(internal_session_ids(&runtime.store, &runtime.session_id).is_empty());

        let events = runtime.store.load_events(&runtime.session_id).unwrap();
        assert!(!events
            .iter()
            .any(|event| matches!(&event.kind, EventKind::SubagentStarted { .. })));
        let results: Vec<_> = events
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::ToolCallCompleted { result } => Some(result),
                _ => None,
            })
            .collect();
        assert_eq!(results.len(), calls.len());
        for (call, result) in calls.iter().zip(results) {
            assert_eq!(call.id, result.call_id);
            assert!(!result.ok);
            assert!(result.content.contains("separate, single"));
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn aborting_parent_cancels_child_approval_and_records_child_terminal_state() {
        let tmp = std::env::temp_dir().join(new_id("lizi_sub_abort"));
        let mut runtime = runtime(&tmp, PatchProvider::default());
        let mut events = runtime.subscribe();
        let store = runtime.store.clone();
        let control = RunControl::new();
        let call = spawn_call("first", false);
        let run = runtime.execute_spawn_subagent(&call, ExecutionMode::Ask, &control);
        let abort = async {
            loop {
                let event = events.recv().await.unwrap();
                if let EventKind::ToolApprovalRequested { request_id, .. } = event.kind {
                    control.abort();
                    return (event.session_id, request_id);
                }
            }
        };
        let (result, (child_session, request_id)) =
            tokio::time::timeout(Duration::from_secs(5), async { tokio::join!(run, abort) })
                .await
                .expect("child approval must let the parent cancel promptly");
        assert!(result.unwrap().is_none());
        assert!(!control.resolve_approval(&request_id, ApprovalDecision::AllowOnce));
        assert!(!tmp.join("first.txt").exists());
        let events = store.load_events(&child_session).unwrap();
        assert!(events.iter().any(|event| matches!(
            event.kind,
            EventKind::TurnCompleted {
                status: TurnStatus::Aborted,
                ..
            }
        )));
        let _ = fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn plan_child_cannot_write_and_budget_stop_is_reported_as_failure() {
        let tmp = std::env::temp_dir().join(new_id("lizi_sub_budget"));
        let mut runtime = runtime(
            &tmp,
            PatchProvider {
                repeat: true,
                ..PatchProvider::default()
            },
        );
        let call = spawn_call("first", false);
        let result = runtime
            .execute_spawn_subagent(&call, ExecutionMode::Plan, &RunControl::new())
            .await
            .unwrap()
            .unwrap();
        assert!(!result.ok);
        assert!(result.content.contains("BudgetExhausted"));
        assert!(!tmp.join("first.txt").exists());
        let _ = fs::remove_dir_all(&tmp);
    }
}

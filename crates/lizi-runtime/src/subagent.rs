use super::*;
use lizi_protocol::TurnStatus;

enum PreparedSubagent {
    Rejected(ToolResult),
    Ready {
        runtime: LiziRuntime,
        call: ToolCall,
        id: String,
        task: String,
        mode: ExecutionMode,
        start: Instant,
    },
}

struct FinishedSubagent {
    result: ToolResult,
    completion: Option<SubagentCompletion>,
}

struct SubagentCompletion {
    id: String,
    steps: usize,
    usage: Option<Usage>,
}

fn requested_read_only(call: &ToolCall) -> bool {
    call.arguments["read_only"].as_bool().unwrap_or(true)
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
        let (mut runtime, call, id, task, mode, start) = match self {
            Self::Rejected(result) => {
                return FinishedSubagent {
                    result,
                    completion: None,
                };
            }
            Self::Ready {
                runtime,
                call,
                id,
                task,
                mode,
                start,
            } => (runtime, call, id, task, mode, start),
        };

        let options = TurnOptions {
            reasoning_effort: ReasoningEffort::Off,
            execution_mode: mode,
            images: Vec::new(),
            verify_command: None,
        };
        let outcome = Box::pin(runtime.run_turn_with_control(task, options, control)).await;
        let (steps, usage, ok, content) = match outcome {
            Ok(outcome) => {
                let ok = matches!(outcome.status, TurnStatus::Verified | TurnStatus::Unverified);
                let content = if ok {
                    outcome.final_answer
                } else {
                    let detail = outcome.verification_failure.unwrap_or(outcome.final_answer);
                    format!("Subagent ended with status {:?}. {}", outcome.status, detail)
                };
                let mut usage = outcome.total_usage;
                usage.estimated |= matches!(outcome.status, TurnStatus::Error | TurnStatus::Aborted);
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
        }
    }
}

impl LiziRuntime {
    fn prepare_subagent(&mut self, call: &ToolCall, parent_mode: ExecutionMode) -> Result<PreparedSubagent> {
        let start = Instant::now();
        if self.depth >= MAX_SUBAGENT_DEPTH {
            return Ok(PreparedSubagent::Rejected(tool_result(
                call,
                start,
                false,
                format!("Subagent recursion denied: maximum subagent depth ({MAX_SUBAGENT_DEPTH}) reached."),
            )));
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

        let mode = effective_child_mode(parent_mode, requested_read_only(call));
        let id = new_id("sub");
        self.emit(EventKind::SubagentStarted {
            subagent_id: id.clone(),
            task: task.into(),
            read_only: mode == ExecutionMode::Plan,
        })?;

        let child_prompt = format!(
            "{DEFAULT_SYSTEM_PROMPT}\n\nYou are running as an isolated child subagent ({id}). Complete ONLY the delegated subtask and return a concise, high-signal final summary of your findings or changes."
        );
        let budget = BudgetConfig {
            max_steps: 8,
            ..self.budget.clone()
        };
        let mut runtime = LiziRuntime::start_new_with_kind(
            self.sandbox.policy().workspace_root.clone(),
            self.store.clone(),
            self.provider.clone(),
            self.tools.clone(),
            self.sandbox.clone(),
            budget,
            Some(child_prompt),
            SessionKind::Internal,
        )?
        .with_depth(self.depth + 1);
        // The child logs locally and sends approval events directly to the live parent stream.
        runtime.approval_forward = Some(self.events_tx.clone());

        Ok(PreparedSubagent::Ready {
            runtime,
            call: call.clone(),
            id,
            task: task.into(),
            mode,
            start,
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

    /// Start read-only workers together, then record results in call order.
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
        let mut prepared = Vec::with_capacity(calls.len());
        for call in calls {
            let child = if requested_read_only(call) {
                self.prepare_subagent(call, parent_mode)?
            } else {
                PreparedSubagent::Rejected(tool_result(
                    call,
                    Instant::now(),
                    false,
                    "Parallel subagent batches are read-only. Submit this writable task in a separate, single spawn_subagent call and wait for it to complete before submitting another writer. Automatic parallel write alternatives and merging are unavailable.".into(),
                ))
            };
            prepared.push(child);
        }
        let mut remaining = prepared
            .iter()
            .filter(|child| matches!(child, PreparedSubagent::Ready { .. }))
            .count();
        let pending = prepared.into_iter().map(|child| {
            let child_control = if matches!(&child, PreparedSubagent::Ready { .. }) {
                let child_control = control.for_child(remaining);
                remaining -= 1;
                child_control
            } else {
                control.clone()
            };
            child.run(child_control)
        });
        for finished in join_all(pending).await {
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
        let prepared = self.prepare_subagent(call, parent_mode)?;
        let finished = prepared.run(control.for_child(1)).await;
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
            let has_tool_result = context.messages.iter().any(|message| message.role == Role::Tool);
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
                vec![ToolCall {
                    id: new_id("patch"),
                    name: "apply_patch".into(),
                    arguments: json!({ "path": path, "full_content": "child write" }),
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
                    EventKind::ToolApprovalRequested { request_id, call } => {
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
                    EventKind::ToolApprovalResolved { request_id, decision } => {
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
                EventKind::SubagentStarted { task, read_only, .. } => Some((task.as_str(), *read_only)),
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

mod autonomous;
mod continuity;
mod profiles;
use super::*;
use lizi_llm::MockProvider;
use lizi_sandbox::{LocalGuardedSandbox, SandboxPolicy};
use std::env;
use std::fs;

#[tokio::test]
async fn run_control_resolve_approval_and_session_allow() {
    let control = RunControl::new();
    assert!(!control.is_tool_session_allowed("exec_cmd"));

    let rx = control.register_approval("apr_1");
    assert!(control.resolve_approval("apr_1", ApprovalDecision::AllowSession));
    // Second resolve on the same id must fail cleanly
    assert!(!control.resolve_approval("apr_1", ApprovalDecision::Deny));
    assert!(!control.resolve_approval("apr_missing", ApprovalDecision::AllowOnce));

    let decision = rx.await.expect("should receive approval decision");
    assert_eq!(decision, ApprovalDecision::AllowSession);

    control.allow_tool_for_session("exec_cmd");
    assert!(control.is_tool_session_allowed("exec_cmd"));
    assert!(!control.is_tool_session_allowed("apply_patch"));
}

#[tokio::test]
async fn spawn_subagent_depth_guard_enforced() {
    let tmp = env::temp_dir().join(format!("lizi_rt_sub_{}", new_id("t")));
    fs::create_dir_all(&tmp).unwrap();

    let store = EventStore::default_in_workspace(&tmp).unwrap();
    let provider: Arc<dyn LlmProvider> = Arc::new(MockProvider::new("mock-v1"));
    let tools = Arc::new(ToolRegistry::with_core_tools());
    let policy = SandboxPolicy::default_for_workspace(&tmp).unwrap();
    let sandbox: Arc<dyn SandboxBackend> = Arc::new(LocalGuardedSandbox::new(policy));

    // Root runtime (depth 0) exposes spawn_subagent
    let root_rt = LiziRuntime::start_new(
        tmp.clone(),
        store.clone(),
        provider.clone(),
        tools.clone(),
        sandbox.clone(),
        BudgetConfig::default(),
        None,
    )
    .unwrap();
    assert_eq!(root_rt.depth(), 0);
    assert!(root_rt
        .effective_tool_specs(ExecutionMode::Auto)
        .iter()
        .any(|t| t.name == "spawn_subagent"));
    assert!(root_rt
        .effective_tool_specs(ExecutionMode::Plan)
        .iter()
        .any(|t| t.name == "spawn_subagent"));

    // Child runtime (depth 1) must NOT expose spawn_subagent and must reject direct calls
    let mut child_rt = root_rt.with_depth(MAX_SUBAGENT_DEPTH);
    assert!(!child_rt
        .effective_tool_specs(ExecutionMode::Auto)
        .iter()
        .any(|t| t.name == "spawn_subagent"));

    let call = ToolCall {
        id: "call_nested".into(),
        name: "spawn_subagent".into(),
        arguments: json!({ "task": "recurse infinitely", "read_only": true }),
    };
    let control = RunControl::new();
    let res = child_rt
        .execute_spawn_subagent(&call, ExecutionMode::Auto, &control)
        .await
        .unwrap()
        .expect("should return ToolResult");
    assert!(!res.ok);
    assert!(res.content.contains("maximum subagent depth"));

    let _ = fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn spawn_subagent_runs_isolated_child_and_returns_summary() {
    let tmp = env::temp_dir().join(format!("lizi_rt_sub_ok_{}", new_id("t")));
    fs::create_dir_all(&tmp).unwrap();

    let store = EventStore::default_in_workspace(&tmp).unwrap();
    let provider: Arc<dyn LlmProvider> = Arc::new(MockProvider::new("mock-v1"));
    let tools = Arc::new(ToolRegistry::with_core_tools());
    let policy = SandboxPolicy::default_for_workspace(&tmp).unwrap();
    let sandbox: Arc<dyn SandboxBackend> = Arc::new(LocalGuardedSandbox::new(policy));

    let mut root_rt = LiziRuntime::start_new(
        tmp.clone(),
        store.clone(),
        provider,
        tools,
        sandbox,
        BudgetConfig::default(),
        None,
    )
    .unwrap();

    let call = ToolCall {
        id: "call_sub_1".into(),
        name: "spawn_subagent".into(),
        arguments: json!({ "task": "Inspect workspace status", "read_only": true }),
    };
    let control = RunControl::new();
    let res = root_rt
        .execute_spawn_subagent(&call, ExecutionMode::Auto, &control)
        .await
        .unwrap()
        .expect("should return summary ToolResult");
    assert!(res.ok);
    assert!(res.content.contains("Inspect workspace status"));

    let events = store.load_events(&root_rt.session_id).unwrap();
    assert!(events.iter().any(|e| matches!(
        e.kind,
        EventKind::SubagentStarted {
            read_only: true,
            ..
        }
    )));
    assert!(events
        .iter()
        .any(|e| matches!(e.kind, EventKind::SubagentCompleted { steps: 1, .. })));

    let _ = fs::remove_dir_all(&tmp);
}

struct ScriptedProvider {
    handler: Arc<
        dyn Fn(&lizi_context::CompiledContext, &[ToolSpec]) -> lizi_llm::LlmCompletion
            + Send
            + Sync,
    >,
}

impl LlmProvider for ScriptedProvider {
    fn provider_name(&self) -> &str {
        "scripted"
    }

    fn model_name(&self) -> &str {
        "scripted-v1"
    }

    fn complete<'life0, 'life1, 'life2, 'life3, 'life4, 'life5, 'async_trait>(
        &'life0 self,
        ctx: &'life1 lizi_context::CompiledContext,
        tools: &'life2 [ToolSpec],
        _opts: &'life3 CompletionOptions,
        _on_delta: &'life4 mut (dyn for<'a> FnMut(&'a str) + Send),
        _on_reasoning_delta: &'life5 mut (dyn for<'a> FnMut(&'a str) + Send),
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<lizi_llm::LlmCompletion>> + Send + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
        'life4: 'async_trait,
        'life5: 'async_trait,
        Self: 'async_trait,
    {
        let res = (self.handler)(ctx, tools);
        Box::pin(async move { Ok(res) })
    }
}

struct ConcurrentSubagentProvider {
    barrier: Arc<tokio::sync::Barrier>,
    parent_step: Arc<std::sync::atomic::AtomicUsize>,
}

impl LlmProvider for ConcurrentSubagentProvider {
    fn provider_name(&self) -> &str {
        "concurrent-mock"
    }

    fn model_name(&self) -> &str {
        "concurrent-v1"
    }

    fn complete<'life0, 'life1, 'life2, 'life3, 'life4, 'life5, 'async_trait>(
        &'life0 self,
        ctx: &'life1 lizi_context::CompiledContext,
        _tools: &'life2 [ToolSpec],
        _opts: &'life3 CompletionOptions,
        _on_delta: &'life4 mut (dyn for<'a> FnMut(&'a str) + Send),
        _on_reasoning_delta: &'life5 mut (dyn for<'a> FnMut(&'a str) + Send),
    ) -> std::pin::Pin<
        Box<
            dyn std::future::Future<Output = Result<lizi_llm::LlmCompletion>> + Send + 'async_trait,
        >,
    >
    where
        'life0: 'async_trait,
        'life1: 'async_trait,
        'life2: 'async_trait,
        'life3: 'async_trait,
        'life4: 'async_trait,
        'life5: 'async_trait,
        Self: 'async_trait,
    {
        let is_parent = !ctx.immutable_prefix.contains("You are a child subagent");
        let barrier = self.barrier.clone();
        let parent_step = self.parent_step.clone();
        let last_msg = ctx
            .messages
            .last()
            .map(|m| m.content.clone())
            .unwrap_or_default();
        let tool_outputs: Vec<String> = ctx
            .messages
            .iter()
            .filter(|m| m.role == Role::Tool)
            .map(|m| m.content.clone())
            .collect();

        Box::pin(async move {
            if is_parent {
                let step = parent_step.fetch_add(1, Ordering::SeqCst);
                if step == 0 {
                    Ok(lizi_llm::LlmCompletion {
                        content: "Spawning two workers concurrently.".into(),
                        reasoning: None,
                        tool_calls: vec![
                            ToolCall {
                                id: "call_w1".into(),
                                name: "spawn_subagent".into(),
                                arguments: json!({ "task": "Inspect alpha", "read_only": true }),
                            },
                            ToolCall {
                                id: "call_w2".into(),
                                name: "spawn_subagent".into(),
                                arguments: json!({ "task": "Inspect beta", "read_only": true }),
                            },
                        ],
                        usage: Usage::default(),
                        latency_ms: 1,
                    })
                } else {
                    Ok(lizi_llm::LlmCompletion {
                        content: format!("Combined: {}", tool_outputs.join(" | ")),
                        reasoning: None,
                        tool_calls: Vec::new(),
                        usage: Usage::default(),
                        latency_ms: 1,
                    })
                }
            } else {
                // Barrier proves both subagents entered complete() concurrently!
                tokio::time::timeout(std::time::Duration::from_secs(5), barrier.wait())
                    .await
                    .expect("subagents must execute concurrently");
                let summary = if last_msg.contains("Inspect alpha") {
                    "Alpha OK"
                } else if last_msg.contains("Inspect beta") {
                    "Beta OK"
                } else {
                    "Unknown"
                };
                Ok(lizi_llm::LlmCompletion {
                    content: summary.into(),
                    reasoning: None,
                    tool_calls: Vec::new(),
                    usage: Usage::default(),
                    latency_ms: 1,
                })
            }
        })
    }
}

#[tokio::test]
async fn memory_tools_save_and_recall_persist_and_emit_event() {
    let tmp = env::temp_dir().join(format!("lizi_rt_mem_{}", new_id("t")));
    fs::create_dir_all(&tmp).unwrap();

    let store = EventStore::default_in_workspace(&tmp).unwrap();
    let step_counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let sc = step_counter.clone();
    let provider: Arc<dyn LlmProvider> = Arc::new(ScriptedProvider {
        handler: Arc::new(move |ctx, tools| {
            assert!(tools.iter().any(|t| t.name == "save_memory"));
            assert!(tools.iter().any(|t| t.name == "recall_memory"));
            let step = sc.fetch_add(1, Ordering::SeqCst);
            match step {
                0 => lizi_llm::LlmCompletion {
                    content: "Saving architecture rule.".into(),
                    reasoning: None,
                    tool_calls: vec![ToolCall {
                        id: "call_mem_save".into(),
                        name: "save_memory".into(),
                        arguments: json!({
                            "scope": "project",
                            "category": "architecture",
                            "content": "Always run cargo test after edits",
                            "tags": ["rust", "testing"]
                        }),
                    }],
                    usage: Usage::default(),
                    latency_ms: 1,
                },
                1 => lizi_llm::LlmCompletion {
                    content: "Recalling memory.".into(),
                    reasoning: None,
                    tool_calls: vec![ToolCall {
                        id: "call_mem_recall".into(),
                        name: "recall_memory".into(),
                        arguments: json!({ "query": "cargo test" }),
                    }],
                    usage: Usage::default(),
                    latency_ms: 1,
                },
                _ => {
                    let last_tool = ctx
                        .messages
                        .iter()
                        .rev()
                        .find(|m| m.role == Role::Tool)
                        .map(|m| m.content.clone())
                        .unwrap_or_default();
                    lizi_llm::LlmCompletion {
                        content: format!("Recalled: {}", last_tool),
                        reasoning: None,
                        tool_calls: Vec::new(),
                        usage: Usage::default(),
                        latency_ms: 1,
                    }
                }
            }
        }),
    });

    let tools = Arc::new(ToolRegistry::with_core_tools());
    let policy = SandboxPolicy::default_for_workspace(&tmp).unwrap();
    let sandbox: Arc<dyn SandboxBackend> = Arc::new(LocalGuardedSandbox::new(policy));

    let mut rt = LiziRuntime::start_new(
        tmp.clone(),
        store.clone(),
        provider.clone(),
        tools.clone(),
        sandbox.clone(),
        BudgetConfig::default(),
        None,
    )
    .unwrap();

    let outcome = rt.run_turn("Remember our testing rule").await.unwrap();
    assert!(outcome
        .final_answer
        .contains("Always run cargo test after edits"));

    // Verify persisted in EventStore
    let persisted = store.load_memories();
    assert_eq!(persisted.len(), 1);
    assert_eq!(persisted[0].scope, "project");
    assert_eq!(persisted[0].category, "architecture");
    assert_eq!(persisted[0].content, "Always run cargo test after edits");

    // Verify EventKind::MemorySaved emitted
    let events = store.load_events(&rt.session_id).unwrap();
    assert!(events.iter().any(|e| matches!(
        &e.kind,
        EventKind::MemorySaved { scope, content, .. }
        if scope == "project" && content == "Always run cargo test after edits"
    )));

    // Verify a new session automatically injects persisted memories into Layer 1
    let rt2 = LiziRuntime::start_new(
        tmp.clone(),
        store.clone(),
        provider.clone(),
        tools.clone(),
        sandbox.clone(),
        BudgetConfig::default(),
        None,
    )
    .unwrap();
    let compiled2 = rt2.context.compile(&[]);
    assert!(compiled2.messages[0]
        .content
        .contains("[project/architecture] Always run cargo test after edits"));

    // Verify resumed session also loads persisted memories
    let resumed = LiziRuntime::resume(
        rt.session_id.clone(),
        store.clone(),
        provider,
        tools,
        sandbox,
        BudgetConfig::default(),
        None,
    )
    .unwrap();
    let compiled_resumed = resumed.context.compile(&[]);
    assert!(compiled_resumed.messages.iter().any(|message| message
        .content
        .contains("[project/architecture] Always run cargo test after edits")));

    let _ = fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn parallel_spawn_subagent_fan_out_executes_concurrently() {
    let tmp = env::temp_dir().join(format!("lizi_rt_par_sub_{}", new_id("t")));
    fs::create_dir_all(&tmp).unwrap();

    let store = EventStore::default_in_workspace(&tmp).unwrap();
    let provider: Arc<dyn LlmProvider> = Arc::new(ConcurrentSubagentProvider {
        barrier: Arc::new(tokio::sync::Barrier::new(2)),
        parent_step: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
    });
    let tools = Arc::new(ToolRegistry::with_core_tools());
    let policy = SandboxPolicy::default_for_workspace(&tmp).unwrap();
    let sandbox: Arc<dyn SandboxBackend> = Arc::new(LocalGuardedSandbox::new(policy));

    let mut rt = LiziRuntime::start_new(
        tmp.clone(),
        store.clone(),
        provider,
        tools,
        sandbox,
        BudgetConfig::default(),
        None,
    )
    .unwrap();

    let outcome = rt.run_turn("Run two workers in parallel").await.unwrap();
    assert_eq!(outcome.final_answer, "Combined: Alpha OK | Beta OK");

    let events = store.load_events(&rt.session_id).unwrap();
    let started_indices: Vec<usize> = events
        .iter()
        .enumerate()
        .filter_map(|(i, e)| matches!(e.kind, EventKind::SubagentStarted { .. }).then_some(i))
        .collect();
    let completed_indices: Vec<usize> = events
        .iter()
        .enumerate()
        .filter_map(|(i, e)| matches!(e.kind, EventKind::SubagentCompleted { .. }).then_some(i))
        .collect();

    assert_eq!(started_indices.len(), 2);
    assert_eq!(completed_indices.len(), 2);
    // Both SubagentStarted events must be emitted before either SubagentCompleted
    assert!(started_indices[1] < completed_indices[0]);

    let _ = fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn autonomous_verifier_triggers_after_apply_patch_and_retries_on_failure() {
    let tmp = env::temp_dir().join(format!("lizi_rt_verify_{}", new_id("t")));
    fs::create_dir_all(&tmp).unwrap();

    let store = EventStore::default_in_workspace(&tmp).unwrap();
    let step_counter = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let sc = step_counter.clone();
    let saw_verifier_failure_feedback = Arc::new(AtomicBool::new(false));
    let saw_fb = saw_verifier_failure_feedback.clone();

    let provider: Arc<dyn LlmProvider> = Arc::new(ScriptedProvider {
        handler: Arc::new(move |ctx, _tools| {
            let step = sc.fetch_add(1, Ordering::SeqCst);
            match step {
                0 => lizi_llm::LlmCompletion {
                    content: "Writing initial version.".into(),
                    reasoning: None,
                    tool_calls: vec![ToolCall {
                        id: "call_patch_1".into(),
                        name: "apply_patch".into(),
                        arguments: json!({
                            "path": "status.txt",
                            "full_content": "BROKEN"
                        }),
                    }],
                    usage: Usage::default(),
                    latency_ms: 1,
                },
                1 => lizi_llm::LlmCompletion {
                    content: "Initial edit complete.".into(),
                    reasoning: None,
                    tool_calls: Vec::new(),
                    usage: Usage::default(),
                    latency_ms: 1,
                },
                2 => {
                    if ctx.messages.iter().any(|m| {
                        m.content
                            .contains("[Autonomous Verifier Failed (attempt 1/")
                    }) {
                        saw_fb.store(true, Ordering::SeqCst);
                    }
                    lizi_llm::LlmCompletion {
                        content: "Fixing status.txt after verifier failure.".into(),
                        reasoning: None,
                        tool_calls: vec![ToolCall {
                            id: "call_patch_2".into(),
                            name: "apply_patch".into(),
                            arguments: json!({
                                "path": "status.txt",
                                "full_content": "OK"
                            }),
                        }],
                        usage: Usage::default(),
                        latency_ms: 1,
                    }
                }
                _ => lizi_llm::LlmCompletion {
                    content: "All fixed and verified!".into(),
                    reasoning: None,
                    tool_calls: Vec::new(),
                    usage: Usage::default(),
                    latency_ms: 1,
                },
            }
        }),
    });

    let tools = Arc::new(ToolRegistry::with_core_tools());
    let policy = SandboxPolicy::default_for_workspace(&tmp).unwrap();
    let sandbox: Arc<dyn SandboxBackend> = Arc::new(LocalGuardedSandbox::new(policy));

    let mut rt = LiziRuntime::start_new(
        tmp.clone(),
        store.clone(),
        provider,
        tools,
        sandbox,
        BudgetConfig::default(),
        None,
    )
    .unwrap();

    let verify_cmd = if cfg!(windows) {
        "if ((Get-Content status.txt -Raw).Trim() -eq 'OK') { Write-Output 'VERIFIED'; exit 0 } else { Write-Error 'STATUS_BROKEN'; exit 1 }"
    } else {
        "if [ \"$(cat status.txt)\" = \"OK\" ]; then echo VERIFIED; exit 0; else echo STATUS_BROKEN >&2; exit 1; fi"
    };

    let opts = TurnOptions {
        reasoning_effort: ReasoningEffort::Off,
        execution_mode: ExecutionMode::Auto,
        images: Vec::new(),
        verify_command: Some(verify_cmd.into()),
    };

    let outcome = rt
        .run_turn_with_control("Update status.txt", opts, RunControl::new())
        .await
        .unwrap();

    assert_eq!(outcome.status, TurnStatus::Verified);
    assert_eq!(outcome.final_answer, "All fixed and verified!");
    assert!(saw_verifier_failure_feedback.load(Ordering::SeqCst));
    assert_eq!(fs::read_to_string(tmp.join("status.txt")).unwrap(), "OK");

    let events = store.load_events(&rt.session_id).unwrap();
    let started_attempts: Vec<usize> = events
        .iter()
        .filter_map(|e| match e.kind {
            EventKind::VerifierStarted { attempt, .. } => Some(attempt),
            _ => None,
        })
        .collect();
    let completed: Vec<(usize, bool)> = events
        .iter()
        .filter_map(|e| match e.kind {
            EventKind::VerifierCompleted {
                attempt, passed, ..
            } => Some((attempt, passed)),
            _ => None,
        })
        .collect();

    assert_eq!(started_attempts, vec![1, 2]);
    assert_eq!(completed, vec![(1, false), (2, true)]);

    let _ = fs::remove_dir_all(&tmp);
}

#[test]
fn tool_permission_classification_covers_background_and_readonly_tools() {
    for approved in [
        "apply_patch",
        "exec_cmd",
        "bg_exec",
        "bg_stop",
        "mcp__fs__write",
    ] {
        assert!(
            requires_approval(approved),
            "expected '{}' to require approval in Ask mode",
            approved
        );
    }
    for ro in [
        "read_file",
        "search_files",
        "read_artifact",
        "web_fetch",
        "web_search",
        "bg_logs",
        "git_status_diff",
    ] {
        assert!(
            is_read_only_tool(ro),
            "expected '{}' to be classified as read-only",
            ro
        );
        assert!(
            !requires_approval(ro),
            "expected read-only tool '{}' not to require approval",
            ro
        );
    }
}

#[tokio::test]
async fn resume_restores_project_memory_skills_and_compaction_summary() {
    let tmp = env::temp_dir().join(format!("lizi_rt_resume_{}", new_id("t")));
    fs::create_dir_all(tmp.join(".lizi").join("skills")).unwrap();
    fs::write(tmp.join("LIZI.md"), "INVARIANT_777: Never break resume.").unwrap();
    fs::write(tmp.join(".lizi").join("skills").join("audit.md"), "# Audit").unwrap();

    let store = EventStore::default_in_workspace(&tmp).unwrap();
    let sid = new_id("ses");

    let e1 = TraceEvent::new(
        &sid,
        None,
        EventKind::SessionStarted {
            provider: "mock".into(),
            model: "mock-v1".into(),
            workspace: tmp.to_string_lossy().to_string(),
            forked_from: None,
        },
    );
    store.append(&e1).unwrap();

    let e2 = TraceEvent::new(
        &sid,
        Some(e1.event_id.clone()),
        EventKind::UserMessage {
            attachments: Vec::new(),
            content: "old message 1".into(),
        },
    );
    store.append(&e2).unwrap();

    let e3 = TraceEvent::new(
        &sid,
        Some(e2.event_id.clone()),
        EventKind::CompactionPerformed {
            dropped_messages: 1,
            summary: "COMPACTED_SUMMARY_888".into(),
        },
    );
    store.append(&e3).unwrap();

    let e4 = TraceEvent::new(
        &sid,
        Some(e3.event_id.clone()),
        EventKind::UserMessage {
            attachments: Vec::new(),
            content: "recent question".into(),
        },
    );
    store.append(&e4).unwrap();

    let provider: Arc<dyn LlmProvider> = Arc::new(MockProvider::new("mock-v1"));
    let tools = Arc::new(ToolRegistry::with_core_tools());
    let policy = SandboxPolicy::default_for_workspace(&tmp).unwrap();
    let sandbox: Arc<dyn SandboxBackend> = Arc::new(LocalGuardedSandbox::new(policy));

    let resumed = LiziRuntime::resume(
        sid,
        store,
        provider,
        tools,
        sandbox,
        BudgetConfig::default(),
        None,
    )
    .unwrap();

    let compiled = resumed.context.compile(&[]);
    let working_set = &compiled.messages[0].content;
    assert!(working_set.contains("INVARIANT_777"));
    assert!(working_set.contains("audit.md"));
    assert!(
        !working_set.contains("COMPACTED_SUMMARY_888"),
        "static prefix must remain stable"
    );
    assert!(compiled.messages[1]
        .content
        .contains("COMPACTED_SUMMARY_888"));
    assert_eq!(resumed.context.turns().len(), 1);
    assert_eq!(resumed.context.turns()[0].content, "recent question");

    let _ = fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn plan_mode_blocks_hallucinated_mutating_tool_call() {
    let tmp = env::temp_dir().join(format!("lizi_rt_plan_guard_{}", new_id("t")));
    fs::create_dir_all(&tmp).unwrap();

    let store = EventStore::default_in_workspace(&tmp).unwrap();
    let call_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let cc = call_count.clone();
    let provider: Arc<dyn LlmProvider> = Arc::new(ScriptedProvider {
        handler: Arc::new(move |_ctx, _tools| {
            let n = cc.fetch_add(1, Ordering::SeqCst);
            if n == 0 {
                lizi_llm::LlmCompletion {
                    content: "Trying bg_exec anyway".into(),
                    reasoning: None,
                    tool_calls: vec![ToolCall {
                        id: "call_bad".into(),
                        name: "bg_exec".into(),
                        arguments: json!({"command": "echo should-not-run"}),
                    }],
                    usage: Usage::default(),
                    latency_ms: 1,
                }
            } else {
                lizi_llm::LlmCompletion {
                    content: "Understood, staying read-only.".into(),
                    reasoning: None,
                    tool_calls: Vec::new(),
                    usage: Usage::default(),
                    latency_ms: 1,
                }
            }
        }),
    });

    let tools = Arc::new(ToolRegistry::with_core_tools());
    let policy = SandboxPolicy::default_for_workspace(&tmp).unwrap();
    let sandbox: Arc<dyn SandboxBackend> = Arc::new(LocalGuardedSandbox::new(policy));

    let mut rt = LiziRuntime::start_new(
        tmp.clone(),
        store.clone(),
        provider,
        tools,
        sandbox,
        BudgetConfig::default(),
        None,
    )
    .unwrap();

    let opts = TurnOptions {
        execution_mode: ExecutionMode::Plan,
        ..TurnOptions::default()
    };
    let out = rt
        .run_turn_with_control("Plan refactor", opts, RunControl::new())
        .await
        .unwrap();
    assert_eq!(out.final_answer, "Understood, staying read-only.");

    let events = store.load_events(&rt.session_id).unwrap();
    assert!(events.iter().any(|e| matches!(
        &e.kind,
        EventKind::ToolCallCompleted { result }
            if result.tool_name == "bg_exec"
                && !result.ok
                && result.content.contains("Plan mode (read-only) blocked")
    )));

    let _ = fs::remove_dir_all(&tmp);
}

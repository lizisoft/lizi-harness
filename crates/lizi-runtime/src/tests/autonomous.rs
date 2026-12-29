use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

fn answer(content: &str, calls: Vec<ToolCall>) -> lizi_llm::LlmCompletion {
    lizi_llm::LlmCompletion {
        content: content.into(),
        reasoning: None,
        tool_calls: calls,
        usage: Usage::default(),
        latency_ms: 1,
    }
}

fn call(id: &str, name: &str, arguments: serde_json::Value) -> ToolCall {
    ToolCall {
        id: id.into(),
        name: name.into(),
        arguments,
    }
}

fn runtime(
    dir: &std::path::Path,
    provider: Arc<dyn LlmProvider>,
    config: AutonomyConfig,
    hard_steps: usize,
) -> LiziRuntime {
    fs::create_dir_all(dir).unwrap();
    let store = EventStore::new(dir.join("fixture-store")).unwrap();
    let policy = SandboxPolicy::default_for_workspace(dir).unwrap();
    LiziRuntime::start_new(
        dir.to_owned(),
        store,
        provider,
        Arc::new(ToolRegistry::with_core_tools()),
        Arc::new(LocalGuardedSandbox::new(policy)),
        BudgetConfig {
            max_steps: hard_steps,
            ..Default::default()
        },
        None,
    )
    .unwrap()
    .with_autonomy(config)
}

fn extensions(rt: &LiziRuntime) -> Vec<(usize, usize)> {
    rt.store
        .load_events(&rt.session_id)
        .unwrap()
        .iter()
        .filter_map(|event| match event.kind {
            EventKind::AutonomyBudgetExtended {
                previous_limit,
                new_limit,
                ..
            } => Some((previous_limit, new_limit)),
            _ => None,
        })
        .collect()
}

#[tokio::test]
async fn real_new_receipts_extend_soft_budget_up_to_explicit_hard_cap() {
    let dir = env::temp_dir().join(new_id("lizi_adaptive_steps"));
    let counter = Arc::new(AtomicUsize::new(0));
    let steps = counter.clone();
    let provider = Arc::new(ScriptedProvider {
        handler: Arc::new(move |_, _| {
            let step = steps.fetch_add(1, Ordering::SeqCst);
            answer(
                "",
                vec![call(
                    &format!("read{step}"),
                    "read_file",
                    json!({"path":format!("file{step}.txt")}),
                )],
            )
        }),
    });
    let mut rt = runtime(
        &dir,
        provider,
        AutonomyConfig {
            initial_steps: 2,
            step_extension: 2,
            ..Default::default()
        },
        5,
    );
    for index in 0..5 {
        fs::write(
            dir.join(format!("file{index}.txt")),
            format!("unique fixture {index}"),
        )
        .unwrap();
    }
    let outcome = rt
        .run_turn("Read independent fixture files.")
        .await
        .unwrap();
    assert_eq!(outcome.status, TurnStatus::BudgetExhausted);
    assert_eq!(outcome.steps, 5);
    assert_eq!(counter.load(Ordering::SeqCst), 5);
    assert_eq!(extensions(&rt), vec![(2, 4), (4, 5)]);
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn stale_reads_get_one_reconsideration_then_stop_before_hard_cap() {
    let dir = env::temp_dir().join(new_id("lizi_stale_reads"));
    let counter = AtomicUsize::new(0);
    let provider = Arc::new(ScriptedProvider {
        handler: Arc::new(move |_, _| {
            let step = counter.fetch_add(1, Ordering::SeqCst);
            answer(
                "",
                vec![call(
                    &format!("read{step}"),
                    "read_file",
                    json!({"path":"same.txt"}),
                )],
            )
        }),
    });
    let mut rt = runtime(
        &dir,
        provider,
        AutonomyConfig {
            initial_steps: 2,
            step_extension: 2,
            ..Default::default()
        },
        20,
    );
    fs::write(dir.join("same.txt"), "unchanged").unwrap();
    let outcome = rt.run_turn("Read fixture and assess it.").await.unwrap();
    assert_eq!(outcome.status, TurnStatus::BudgetExhausted);
    assert_eq!(outcome.steps, 5);
    assert_eq!(extensions(&rt), vec![(2, 4), (4, 5)]);
    assert!(outcome.final_answer.contains("没有取得新结果"));
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn persisted_plan_is_recovered_and_revised_after_an_explicit_continue() {
    let dir = env::temp_dir().join(new_id("lizi_plan_resume"));
    let counter = AtomicUsize::new(0);
    let saw_recovered = Arc::new(AtomicBool::new(false));
    let recovered = saw_recovered.clone();
    let provider = Arc::new(ScriptedProvider {
        handler: Arc::new(move |ctx, _| {
            let step = counter.fetch_add(1, Ordering::SeqCst);
            match step {
                0 => answer(
                    "",
                    vec![call(
                        "plan1",
                        "update_task_plan",
                        json!({
                            "goal":"Inspect fixture", "steps":[{"id":"inspect","task":"Review source","status":"pending"}]
                        }),
                    )],
                ),
                1 => {
                    recovered.store(
                        ctx.messages.iter().any(|m| {
                            m.content.contains("Current model working plan")
                                && m.content.contains("Review source")
                        }),
                        Ordering::SeqCst,
                    );
                    answer(
                        "",
                        vec![call(
                            "plan2",
                            "update_task_plan",
                            json!({
                                "goal":"Inspect fixture", "steps":[{"id":"inspect","task":"Review alternate source","status":"blocked","evidence":"No fixture provided"}],
                                "revision_reason":"Source missing"
                            }),
                        )],
                    )
                }
                _ => answer("Source still missing.", vec![]),
            }
        }),
    });
    let mut rt = runtime(&dir, provider.clone(), AutonomyConfig::default(), 1);
    let outcome = rt.run_turn("Inspect fixture.").await.unwrap();
    assert_eq!(outcome.status, TurnStatus::BudgetExhausted);
    let history = rt.store.load_events(&rt.session_id).unwrap();
    let plan = task_plan_from_history(&history).unwrap();
    assert_eq!(plan["steps"][0]["status"], "pending");
    let mut resumed = LiziRuntime::resume(
        rt.session_id.clone(),
        rt.store.clone(),
        provider,
        rt.tools.clone(),
        rt.sandbox.clone(),
        BudgetConfig {
            max_steps: 5,
            ..rt.budget.clone()
        },
        None,
    )
    .unwrap();
    let recovered_outcome = resumed
        .continue_turn_with_control(TurnOptions::default(), RunControl::new())
        .await
        .unwrap();
    assert_eq!(recovered_outcome.status, TurnStatus::Unverified);
    assert!(saw_recovered.load(Ordering::SeqCst));
    let history = rt.store.load_events(&rt.session_id).unwrap();
    let updated = task_plan_from_history(&history).unwrap();
    assert_eq!(updated["revision_reason"], "Source missing");
    assert_eq!(updated["steps"][0]["status"], "blocked");
    assert_eq!(
        history
            .iter()
            .filter(|e| matches!(e.kind, EventKind::UserMessage { .. }))
            .count(),
        1
    );
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn configured_verifier_can_repair_more_than_twice_when_revisions_change() {
    let dir = env::temp_dir().join(new_id("lizi_adaptive_verify"));
    let counter = AtomicUsize::new(0);
    let provider = Arc::new(ScriptedProvider {
        handler: Arc::new(move |_, _| {
            let step = counter.fetch_add(1, Ordering::SeqCst);
            match step {
                0 | 2 | 4 => {
                    let version = if step == 4 {
                        "OK".into()
                    } else {
                        format!("BROKEN-{step}")
                    };
                    answer(
                        "",
                        vec![call(
                            &format!("edit{step}"),
                            "apply_patch",
                            json!({"path":"status.txt","full_content":version}),
                        )],
                    )
                }
                _ => answer("Check the changed file.", vec![]),
            }
        }),
    });
    let mut rt = runtime(
        &dir,
        provider,
        AutonomyConfig {
            max_verification_attempts: 4,
            ..Default::default()
        },
        12,
    );
    let command = if cfg!(windows) {
        "if ((Get-Content status.txt -Raw).Trim() -eq 'OK') { Write-Output 'VERIFIED'; exit 0 } else { Write-Error 'BROKEN'; exit 1 }"
    } else {
        "if [ \"$(cat status.txt)\" = \"OK\" ]; then echo VERIFIED; exit 0; else echo BROKEN >&2; exit 1; fi"
    };
    let outcome = rt
        .run_turn_with_control(
            "Repair status.txt",
            TurnOptions {
                execution_mode: ExecutionMode::Auto,
                verify_command: Some(command.into()),
                ..Default::default()
            },
            RunControl::new(),
        )
        .await
        .unwrap();
    assert_eq!(outcome.status, TurnStatus::Verified);
    assert_eq!(fs::read_to_string(dir.join("status.txt")).unwrap(), "OK");
    let history = rt.store.load_events(&rt.session_id).unwrap();
    let results = history
        .iter()
        .filter_map(|event| match event.kind {
            EventKind::VerifierCompleted {
                attempt, passed, ..
            } => Some((attempt, passed)),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(results, vec![(1, false), (2, false), (3, true)]);
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn nested_read_only_workers_can_delegate_with_no_mutating_tool_access() {
    let dir = env::temp_dir().join(new_id("lizi_nested_worker"));
    let child_calls = Arc::new(AtomicUsize::new(0));
    let children = child_calls.clone();
    let parent = Arc::new(ScriptedProvider {
        handler: Arc::new(move |ctx, _| {
            if ctx.messages.iter().any(|m| m.role == Role::Tool) {
                assert!(ctx
                    .messages
                    .iter()
                    .any(|m| m.content.contains("nested checked")));
                answer("Integrated result", vec![])
            } else {
                answer(
                    "",
                    vec![call(
                        "worker1",
                        "spawn_subagent",
                        json!({"task":"level one","read_only":true}),
                    )],
                )
            }
        }),
    });
    let worker = Arc::new(ScriptedProvider {
        handler: Arc::new(move |ctx, specs| {
            children.fetch_add(1, Ordering::SeqCst);
            assert!(!specs.iter().any(|spec| spec.name == "apply_patch"));
            let level_two = ctx
                .messages
                .iter()
                .any(|m| m.role == Role::User && m.content.ends_with("level two"));
            let tool_result = ctx.messages.iter().any(|m| m.role == Role::Tool);
            if level_two {
                assert!(!specs.iter().any(|spec| spec.name == "spawn_subagent"));
                if tool_result {
                    assert!(ctx
                        .messages
                        .iter()
                        .any(|m| m.content.contains("Plan mode (read-only) blocked")));
                    answer("nested checked", vec![])
                } else {
                    answer(
                        "",
                        vec![call(
                            "blocked",
                            "apply_patch",
                            json!({"path":"unsafe.txt","full_content":"must not write"}),
                        )],
                    )
                }
            } else {
                assert!(specs.iter().any(|spec| spec.name == "spawn_subagent"));
                if tool_result {
                    assert!(ctx
                        .messages
                        .iter()
                        .any(|m| m.content.contains("nested checked")));
                    answer("nested checked", vec![])
                } else {
                    answer(
                        "",
                        vec![call(
                            "worker2",
                            "spawn_subagent",
                            json!({"task":"level two","read_only":true}),
                        )],
                    )
                }
            }
        }),
    });
    let mut rt = runtime(
        &dir,
        parent,
        AutonomyConfig {
            max_subagent_depth: 2,
            max_parallel_workers: 2,
            ..Default::default()
        },
        12,
    )
    .with_worker_provider(worker);
    let outcome = rt.run_turn("Review nested fixture.").await.unwrap();
    assert_eq!(outcome.final_answer, "Integrated result");
    assert_eq!(child_calls.load(Ordering::SeqCst), 4);
    assert!(!dir.join("unsafe.txt").exists());
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn basic_has_no_plan_and_disabled_virtual_tools_cannot_be_forged() {
    let dir = env::temp_dir().join(new_id("lizi_virtual_guard"));
    let counter = AtomicUsize::new(0);
    let provider = Arc::new(ScriptedProvider {
        handler: Arc::new(move |ctx, tools| {
            for name in [
                "update_task_plan",
                "save_memory",
                "recall_memory",
                "search_knowledge",
                "spawn_subagent",
            ] {
                assert!(!tools.iter().any(|spec| spec.name == name));
            }
            if counter.fetch_add(1, Ordering::SeqCst) == 0 {
                answer(
                    "",
                    vec![
                        call(
                            "plan",
                            "update_task_plan",
                            json!({"goal":"Forbidden","steps":[]}),
                        ),
                        call("save", "save_memory", json!({"content":"do not persist"})),
                        call(
                            "search",
                            "search_knowledge",
                            json!({"query":"old preference"}),
                        ),
                        call(
                            "delegate",
                            "spawn_subagent",
                            json!({"task":"no","read_only":true}),
                        ),
                    ],
                )
            } else {
                assert_eq!(
                    ctx.messages.iter().filter(|m| m.role == Role::Tool).count(),
                    4
                );
                answer("Denied tools acknowledged", vec![])
            }
        }),
    });
    let mut rt = runtime(&dir, provider, AutonomyConfig::basic(), 8)
        .without_memory()
        .without_delegation();
    let outcome = rt.run_turn("Constrained fixture.").await.unwrap();
    assert_eq!(outcome.final_answer, "Denied tools acknowledged");
    assert!(extensions(&rt).is_empty());
    let history = rt.store.load_events(&rt.session_id).unwrap();
    assert!(task_plan_from_history(&history).is_none());
    assert_eq!(
        history
            .iter()
            .filter(|e| matches!(&e.kind, EventKind::ToolCallCompleted { result } if !result.ok))
            .count(),
        4
    );
    assert!(!history.iter().any(|e| matches!(
        e.kind,
        EventKind::SubagentStarted { .. } | EventKind::MemorySaved { .. }
    )));
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn a_model_without_tools_declares_none_and_cannot_receive_a_writable_assignment() {
    let dir = env::temp_dir().join(new_id("lizi_worker_capability_guard"));
    let provider = Arc::new(
        lizi_llm::OpenAiCompatProvider::new(
            "http://127.0.0.1:1/v1",
            "synthetic",
            "fixture-no-tools",
        )
        .with_capabilities(lizi_llm::ModelCapabilities {
            tools: Some(false),
            context_window: Some(12_000),
            max_output_tokens: Some(2_000),
            ..Default::default()
        }),
    );
    let rt = runtime(&dir, provider.clone(), AutonomyConfig::default(), 12);
    assert!(rt.effective_tool_specs(ExecutionMode::Auto).is_empty());
    assert_eq!(rt.budget.max_context_tokens, 10_000);
    let caller = Arc::new(MockProvider::new("fixture"));
    let mut parent =
        runtime(&dir, caller, AutonomyConfig::default(), 12).with_worker_provider(provider);
    let result = parent
        .execute_spawn_subagent(
            &call(
                "write",
                "spawn_subagent",
                json!({"task":"Write unsafe.txt","read_only":false}),
            ),
            ExecutionMode::Auto,
            &RunControl::new(),
        )
        .await
        .unwrap()
        .unwrap();
    assert!(!result.ok);
    assert!(result.content.contains("declares no tool support"));
    assert!(!dir.join("unsafe.txt").exists());
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn unfinished_work_gets_one_reconciliation_then_stops_on_no_progress() {
    let dir = env::temp_dir().join(new_id("lizi_missing_delivery"));
    let n = Arc::new(AtomicUsize::new(0));
    let count = n.clone();
    let provider = Arc::new(ScriptedProvider {
        handler: Arc::new(move |ctx, _| match count.fetch_add(1, Ordering::SeqCst) {
            0 => answer(
                "",
                vec![call(
                    "p",
                    "update_task_plan",
                    json!({
                        "goal":"Complete a release","steps":[
                          {"id":"api","task":"Update API","status":"done"},
                          {"id":"client","task":"Update client","status":"pending"}
                        ],"outputs":["client.js"]
                    }),
                )],
            ),
            1 => answer("I am finished.", vec![]),
            2 => {
                let feedback = &ctx.messages.last().unwrap().content;
                assert!(feedback.contains("Lizi task review") && feedback.contains("client.js"));
                answer("I am still finished.", vec![])
            }
            3 => {
                assert!(!ctx
                    .messages
                    .last()
                    .unwrap()
                    .content
                    .contains("Lizi task review"));
                answer("Hi", vec![])
            }
            _ => panic!("a plan without further progress must not loop"),
        }),
    });
    let mut rt = runtime(&dir, provider, AutonomyConfig::default(), 10);
    let outcome = rt.run_turn("Update both.").await.unwrap();
    assert_eq!(outcome.status, TurnStatus::Partial);
    assert!(!outcome.final_answer.contains("I am still finished"));
    assert!(outcome.verification_failure.unwrap().contains("client.js"));
    assert_eq!(outcome.steps, 3);
    let next = rt.run_turn("New question.").await.unwrap();
    assert_eq!(next.final_answer, "Hi");
    assert_eq!(next.steps, 1);
    assert_eq!(n.load(Ordering::SeqCst), 4);
    let states = rt
        .store
        .load_events(&rt.session_id)
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::TaskReview { state, .. } => Some(state),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(states, ["reviewing", "incomplete"]);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn steering_and_stop_must_not_be_acknowledged_after_delivery_starts() {
    let control = RunControl::new();
    assert!(control.try_steer("new direction"));
    assert!(!control.finish_if_idle());
    assert_eq!(control.drain_steers(), ["new direction"]);
    assert!(control.finish_if_idle());
    assert!(!control.try_steer("late correction"));
    assert!(!control.try_abort());
    assert!(!control.is_aborted());
    let stopped = RunControl::new();
    assert!(stopped.try_abort());
    assert!(!stopped.try_abort());
    assert!(!stopped.try_steer("too late"));
}

#[tokio::test]
async fn user_steering_can_explicitly_supersede_a_multi_step_goal() {
    let dir = env::temp_dir().join(new_id("lizi_review_steer"));
    let control = RunControl::new();
    let steering = control.clone();
    let n = AtomicUsize::new(0);
    let provider = Arc::new(ScriptedProvider {
        handler: Arc::new(move |ctx, _| match n.fetch_add(1, Ordering::SeqCst) {
            0 => answer(
                "",
                vec![call(
                    "p",
                    "update_task_plan",
                    json!({"goal":"Prepare files","steps":[],
                "outputs":["one.txt","two.txt"]}),
                )],
            ),
            1 => {
                steering.steer("Cancel the edits. Just report progress.");
                answer("Draft", vec![])
            }
            2 => {
                assert!(ctx
                    .messages
                    .last()
                    .unwrap()
                    .content
                    .contains("Cancel the edits."));
                assert!(!ctx.messages.last().unwrap().content.contains("task review"));
                answer("No edits made.", vec![])
            }
            _ => panic!("superseded edits must not be prompted again"),
        }),
    });
    let mut rt = runtime(&dir, provider, AutonomyConfig::default(), 8);
    let outcome = rt
        .run_turn_with_control("Prepare files.", TurnOptions::default(), control)
        .await
        .unwrap();
    assert_eq!(outcome.status, TurnStatus::Unverified);
    assert_eq!(outcome.final_answer, "No edits made.");
    assert!(!dir.join("one.txt").exists() && !dir.join("two.txt").exists());
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn direct_mode_omits_verbose_first_failure_advice_and_keeps_repeat_guard() {
    let dir = env::temp_dir().join(new_id("lizi_direct_mode"));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("sample.txt"), "alpha\nalpha\n").unwrap();
    let n = AtomicUsize::new(0);
    let saw_first_advice = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = saw_first_advice.clone();
    let provider = Arc::new(ScriptedProvider {
        handler: Arc::new(move |ctx, _| {
            let step = n.fetch_add(1, Ordering::SeqCst);
            if step == 1 {
                let text = ctx
                    .messages
                    .iter()
                    .map(|m| m.content.as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                if text.contains("唯一定位") || text.contains("匹配位置") {
                    flag.store(true, Ordering::SeqCst);
                }
            }
            if step < 4 {
                answer(
                    "",
                    vec![call(
                        &format!("p{step}"),
                        "apply_patch",
                        json!({"path": "sample.txt", "target": "alpha", "replacement": "beta"}),
                    )],
                )
            } else {
                answer("Done", vec![])
            }
        }),
    });
    let mut rt = runtime(&dir, provider, AutonomyConfig::direct(), 10);
    let outcome = rt
        .run_turn_with_control(
            "Update sample.txt",
            TurnOptions {
                execution_mode: ExecutionMode::Auto,
                ..Default::default()
            },
            RunControl::new(),
        )
        .await
        .unwrap();
    assert!(!saw_first_advice.load(Ordering::SeqCst));
    assert_eq!(outcome.status, TurnStatus::Error);
    assert!(outcome.final_answer.contains("同类修复失败"));
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn task_review_flags_unresolved_failed_command_after_write_until_retest_passes() {
    let dir = env::temp_dir().join(new_id("lizi_review_cmd"));
    fs::create_dir_all(&dir).unwrap();
    fs::write(dir.join("flag.txt"), "old\n").unwrap();
    let check_cmd = if cfg!(windows) {
        "if (Test-Path repaired.txt) { exit 0 } else { exit 1 }"
    } else {
        "test -f repaired.txt"
    };
    let unrelated_cmd = if cfg!(windows) {
        "Write-Output unrelated"
    } else {
        "echo unrelated"
    };
    let n = AtomicUsize::new(0);
    let provider = Arc::new(ScriptedProvider {
        handler: Arc::new(move |ctx, _| match n.fetch_add(1, Ordering::SeqCst) {
            0 => answer(
                "",
                vec![call(
                    "w1",
                    "apply_patch",
                    json!({"path": "flag.txt", "target": "old", "replacement": "new"}),
                )],
            ),
            1 => answer(
                "",
                vec![call("c1", "exec_cmd", json!({"command": check_cmd}))],
            ),
            2 => answer(
                "",
                vec![call(
                    "unrelated",
                    "exec_cmd",
                    json!({"command": unrelated_cmd}),
                )],
            ),
            3 => answer("All good!", vec![]),
            4 => {
                let fb = &ctx.messages.last().unwrap().content;
                assert!(fb.contains("[Lizi task review]") && fb.contains("尚未通过复测"));
                answer(
                    "",
                    vec![call(
                        "repair",
                        "apply_patch",
                        json!({"path":"repaired.txt","full_content":"ready"}),
                    )],
                )
            }
            5 => answer(
                "",
                vec![call("c2", "exec_cmd", json!({"command": check_cmd}))],
            ),
            6 => answer("Verified after retest.", vec![]),
            _ => panic!("unexpected extra step"),
        }),
    });
    let mut rt = runtime(&dir, provider, AutonomyConfig::direct(), 10);
    let outcome = rt
        .run_turn_with_control(
            "Update flag and verify.",
            TurnOptions {
                execution_mode: ExecutionMode::Auto,
                ..Default::default()
            },
            RunControl::new(),
        )
        .await
        .unwrap();
    assert_eq!(outcome.status, TurnStatus::Unverified);
    assert_eq!(outcome.final_answer, "Verified after retest.");
    let states = rt
        .store
        .load_events(&rt.session_id)
        .unwrap()
        .into_iter()
        .filter_map(|e| match e.kind {
            EventKind::TaskReview { state, .. } => Some(state),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(states, ["reviewing", "resolved"]);
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn continue_turn_preserves_auto_mode_without_approval() {
    let dir = env::temp_dir().join(new_id("lizi_resume_auto_mode"));
    let step = AtomicUsize::new(0);
    let provider = Arc::new(ScriptedProvider {
        handler: Arc::new(move |_, _| match step.fetch_add(1, Ordering::SeqCst) {
            0 => answer(
                "",
                vec![call(
                    "p1",
                    "apply_patch",
                    json!({"path": "first.txt", "full_content": "part1"}),
                )],
            ),
            1 => answer(
                "",
                vec![call(
                    "p2",
                    "apply_patch",
                    json!({"path": "second.txt", "full_content": "part2"}),
                )],
            ),
            _ => answer("Done after resume.", vec![]),
        }),
    });
    let mut rt = runtime(&dir, provider.clone(), AutonomyConfig::basic(), 1);
    let outcome = rt
        .run_turn_with_control(
            "Create both files.",
            TurnOptions {
                execution_mode: ExecutionMode::Auto,
                ..Default::default()
            },
            RunControl::new(),
        )
        .await
        .unwrap();
    assert_eq!(outcome.status, TurnStatus::BudgetExhausted);
    assert_eq!(fs::read_to_string(dir.join("first.txt")).unwrap(), "part1");
    assert!(!dir.join("second.txt").exists());

    let mut resumed = LiziRuntime::resume(
        rt.session_id.clone(),
        rt.store.clone(),
        provider,
        rt.tools.clone(),
        rt.sandbox.clone(),
        BudgetConfig {
            max_steps: 5,
            ..rt.budget.clone()
        },
        None,
    )
    .unwrap();
    let resumed_outcome = resumed
        .continue_turn_with_control(
            TurnOptions {
                execution_mode: ExecutionMode::Auto,
                ..Default::default()
            },
            RunControl::new(),
        )
        .await
        .unwrap();
    assert_eq!(resumed_outcome.status, TurnStatus::Unverified);
    assert_eq!(fs::read_to_string(dir.join("second.txt")).unwrap(), "part2");
    let history = rt.store.load_events(&rt.session_id).unwrap();
    assert!(!history
        .iter()
        .any(|e| matches!(e.kind, EventKind::ToolApprovalRequested { .. })));
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn office_create_skips_approval_in_auto_and_requires_it_in_ask() {
    let dir = env::temp_dir().join(new_id("lizi_office_auto_mode"));
    let auto_step = AtomicUsize::new(0);
    let auto_provider = Arc::new(ScriptedProvider {
        handler: Arc::new(move |_, _| match auto_step.fetch_add(1, Ordering::SeqCst) {
            0 => answer(
                "",
                vec![call(
                    "doc_auto",
                    "office_create",
                    json!({
                        "path": "report.docx",
                        "content": {
                            "blocks": [
                                {"type": "title", "text": "Report"},
                                {"type": "paragraph", "text": "Auto generated"}
                            ]
                        }
                    }),
                )],
            ),
            _ => answer("Created report.docx.", vec![]),
        }),
    });
    let mut auto_rt = runtime(&dir, auto_provider, AutonomyConfig::basic(), 5);
    let auto_outcome = auto_rt
        .run_turn_with_control(
            "Create report.docx",
            TurnOptions {
                execution_mode: ExecutionMode::Auto,
                ..Default::default()
            },
            RunControl::new(),
        )
        .await
        .unwrap();
    assert_eq!(auto_outcome.status, TurnStatus::Unverified);
    assert!(dir.join("report.docx").is_file());
    let auto_history = auto_rt.store.load_events(&auto_rt.session_id).unwrap();
    assert!(!auto_history
        .iter()
        .any(|e| matches!(e.kind, EventKind::ToolApprovalRequested { .. })));

    let ask_step = AtomicUsize::new(0);
    let ask_provider = Arc::new(ScriptedProvider {
        handler: Arc::new(move |_, _| match ask_step.fetch_add(1, Ordering::SeqCst) {
            0 => answer(
                "",
                vec![call(
                    "doc_ask",
                    "office_create",
                    json!({
                        "path": "ask_report.docx",
                        "content": {
                            "blocks": [
                                {"type": "title", "text": "Report"},
                                {"type": "paragraph", "text": "Ask generated"}
                            ]
                        }
                    }),
                )],
            ),
            _ => answer("Denied.", vec![]),
        }),
    });
    let mut ask_rt = runtime(&dir, ask_provider, AutonomyConfig::basic(), 5);
    let control = RunControl::new();
    let mut events = ask_rt.subscribe();
    let run = ask_rt.run_turn_with_control(
        "Create ask_report.docx",
        TurnOptions {
            execution_mode: ExecutionMode::Ask,
            ..Default::default()
        },
        control.clone(),
    );
    let deny = async {
        loop {
            if let EventKind::ToolApprovalRequested {
                request_id, call, ..
            } = events.recv().await.unwrap().kind
            {
                assert_eq!(call.name, "office_create");
                assert!(control.resolve_approval(&request_id, ApprovalDecision::Deny));
                break;
            }
        }
    };
    let (ask_outcome, _) = tokio::time::timeout(std::time::Duration::from_secs(10), async {
        tokio::join!(run, deny)
    })
    .await
    .expect("Ask mode must still request approval for office_create");
    assert!(ask_outcome.is_ok());
    assert!(!dir.join("ask_report.docx").exists());
    fs::remove_dir_all(dir).unwrap();
}

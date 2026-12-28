use super::*;

fn fixture(path: &std::path::Path) -> LiziRuntime {
    let store = EventStore::default_in_workspace(path).unwrap();
    let sandbox = LocalGuardedSandbox::new(SandboxPolicy::default_for_workspace(path).unwrap());
    LiziRuntime::start_new(
        path.into(),
        store,
        Arc::new(MockProvider::new("mock-v1")),
        Arc::new(ToolRegistry::with_core_tools()),
        Arc::new(sandbox),
        BudgetConfig::default(),
        None,
    )
    .unwrap()
}

#[test]
fn plan_exposes_only_read_only_tools_and_delegation() {
    let path = env::temp_dir().join(new_id("lizi_profile"));
    let rt = fixture(&path);
    let names = |mode| {
        rt.effective_tool_specs(mode)
            .into_iter()
            .map(|t| t.name)
            .collect::<Vec<_>>()
    };
    let auto = names(ExecutionMode::Auto);
    assert_eq!(names(ExecutionMode::Ask), auto);
    assert!(auto.iter().any(|name| name == "save_memory"));
    let plan = names(ExecutionMode::Plan);
    assert!(plan.iter().all(|name| {
        is_read_only_tool(name)
            || matches!(
                name.as_str(),
                "recall_memory" | "spawn_subagent" | "update_task_plan"
            )
    }));
    for name in [
        "read_file",
        "search_files",
        "recall_memory",
        "spawn_subagent",
    ] {
        assert!(plan.iter().any(|tool| tool == name));
    }
    fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn turn_protects_config_during_parallel_inspection_and_editing() {
    let path = env::temp_dir().join(new_id("lizi_policy_turn"));
    fs::create_dir_all(path.join(".lizi")).unwrap();
    let config = path.join(".lizi/config.json");
    let original = "{\"api_key\":\"runtime-private-fixture\"}";
    fs::write(&config, original).unwrap();
    fs::write(path.join("notes.txt"), "runtime-public-fixture").unwrap();

    let step = std::sync::atomic::AtomicUsize::default();
    let provider = Arc::new(ScriptedProvider {
        handler: Arc::new(move |context, _| {
            assert!(context
                .messages
                .iter()
                .all(|message| !message.content.contains("runtime-private-fixture")));
            let tool_calls = match step.fetch_add(1, Ordering::Relaxed) {
                0 => vec![
                    ToolCall {
                        id: "read-config".into(),
                        name: "read_file".into(),
                        arguments: json!({"path": ".lizi/config.json"}),
                    },
                    ToolCall {
                        id: "search-workspace".into(),
                        name: "search_files".into(),
                        arguments: json!({"query": "runtime-(?:private|public)-fixture"}),
                    },
                ],
                1 => vec![ToolCall {
                    id: "edit-config".into(),
                    name: "apply_patch".into(),
                    arguments: json!({"path": ".lizi/config.json", "full_content": "{}"}),
                }],
                _ => Vec::new(),
            };
            lizi_llm::LlmCompletion {
                content: "Inspection finished".into(),
                reasoning: None,
                tool_calls,
                usage: Usage::default(),
                latency_ms: 0,
            }
        }),
    });
    let mut rt = fixture(&path);
    rt.provider = provider;
    let options = TurnOptions {
        execution_mode: ExecutionMode::Auto,
        ..TurnOptions::default()
    };
    let outcome = rt
        .run_turn_with_control("Inspect the workspace", options, RunControl::new())
        .await
        .unwrap();
    assert_eq!(outcome.status, TurnStatus::Unverified);
    assert_eq!(fs::read_to_string(config).unwrap(), original);

    let events = rt.store.load_events(&rt.session_id).unwrap();
    let results: Vec<_> = events
        .iter()
        .filter_map(|event| match &event.kind {
            EventKind::ToolCallCompleted { result } => Some(result),
            _ => None,
        })
        .collect();
    assert_eq!(results.len(), 3);
    assert_eq!(results[0].call_id, "read-config");
    assert_eq!(results[1].call_id, "search-workspace");
    assert_eq!(results[2].call_id, "edit-config");
    assert!(!results[0].ok && !results[2].ok);
    assert!(results[1].ok && results[1].content.contains("runtime-public-fixture"));
    assert!(results
        .iter()
        .all(|result| !result.content.contains("runtime-private-fixture")));
    assert!(!events
        .iter()
        .any(|event| matches!(event.kind, EventKind::CheckpointCreated { .. })));
    fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn independent_writer_leases_exclude_each_other_but_not_plan() {
    let path = env::temp_dir().join(new_id("lizi_writer"));
    let rt = fixture(&path);
    let mut peer = fixture(&path);
    let hold = rt.store.try_writer().unwrap();
    // Direct workspace writer leases remain mutually exclusive (used by rewind/office commit).
    assert!(peer.store.try_writer().is_err());

    // Pure chat turns run concurrently in BOTH Plan and Auto modes while writer.lock is held.
    let plan_opts = TurnOptions {
        execution_mode: ExecutionMode::Plan,
        ..Default::default()
    };
    let plan_outcome = peer
        .run_turn_with_control("hello", plan_opts, RunControl::new())
        .await
        .unwrap();
    assert_eq!(plan_outcome.status, TurnStatus::Unverified);

    let auto_opts = TurnOptions {
        execution_mode: ExecutionMode::Auto,
        ..Default::default()
    };
    let auto_outcome = peer
        .run_turn_with_control("hello", auto_opts, RunControl::new())
        .await
        .unwrap();
    assert_eq!(auto_outcome.status, TurnStatus::Unverified);

    // A mutating tool cooperatively waits until writer.lock is released, then completes.
    let step = std::sync::atomic::AtomicUsize::new(0);
    let write_provider = Arc::new(ScriptedProvider {
        handler: Arc::new(move |_, _| {
            if step.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                lizi_llm::LlmCompletion {
                    content: String::new(),
                    reasoning: None,
                    tool_calls: vec![ToolCall {
                        id: "w1".into(),
                        name: "apply_patch".into(),
                        arguments: json!({"path": "concurrent.txt", "full_content": "ok"}),
                    }],
                    usage: Usage::default(),
                    latency_ms: 1,
                }
            } else {
                lizi_llm::LlmCompletion {
                    content: "done".into(),
                    reasoning: None,
                    tool_calls: Vec::new(),
                    usage: Usage::default(),
                    latency_ms: 1,
                }
            }
        }),
    });
    let mut writer_rt = LiziRuntime::start_new(
        path.clone(),
        EventStore::default_in_workspace(&path).unwrap(),
        write_provider,
        Arc::new(ToolRegistry::with_core_tools()),
        Arc::new(LocalGuardedSandbox::new(
            SandboxPolicy::default_for_workspace(&path).unwrap(),
        )),
        BudgetConfig::default(),
        None,
    )
    .unwrap();
    let releaser = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        drop(hold);
    });
    let write_outcome = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        writer_rt.run_turn_with_control(
            "write concurrent.txt",
            TurnOptions {
                execution_mode: ExecutionMode::Auto,
                ..Default::default()
            },
            RunControl::new(),
        ),
    )
    .await
    .expect("waiting write must complete once lock is released")
    .unwrap();
    releaser.await.unwrap();
    assert_eq!(write_outcome.status, TurnStatus::Unverified);
    assert_eq!(
        fs::read_to_string(path.join("concurrent.txt")).unwrap(),
        "ok"
    );

    // Abort immediately unblocks a turn waiting on writer.lock.
    let hold2 = rt.store.try_writer().unwrap();
    let abort_step = std::sync::atomic::AtomicUsize::new(0);
    let abort_provider = Arc::new(ScriptedProvider {
        handler: Arc::new(move |_, _| {
            if abort_step.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 0 {
                lizi_llm::LlmCompletion {
                    content: String::new(),
                    reasoning: None,
                    tool_calls: vec![ToolCall {
                        id: "w2".into(),
                        name: "apply_patch".into(),
                        arguments: json!({"path": "aborted.txt", "full_content": "no"}),
                    }],
                    usage: Usage::default(),
                    latency_ms: 1,
                }
            } else {
                lizi_llm::LlmCompletion {
                    content: "unexpected".into(),
                    reasoning: None,
                    tool_calls: Vec::new(),
                    usage: Usage::default(),
                    latency_ms: 1,
                }
            }
        }),
    });
    let mut abort_rt = LiziRuntime::start_new(
        path.clone(),
        EventStore::default_in_workspace(&path).unwrap(),
        abort_provider,
        Arc::new(ToolRegistry::with_core_tools()),
        Arc::new(LocalGuardedSandbox::new(
            SandboxPolicy::default_for_workspace(&path).unwrap(),
        )),
        BudgetConfig::default(),
        None,
    )
    .unwrap();
    let ctrl = RunControl::new();
    let ctrl_cancel = ctrl.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        ctrl_cancel.abort();
    });
    let abort_outcome = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        abort_rt.run_turn_with_control(
            "write aborted.txt",
            TurnOptions {
                execution_mode: ExecutionMode::Auto,
                ..Default::default()
            },
            ctrl,
        ),
    )
    .await
    .expect("abort must promptly unblock a writer waiting for writer.lock")
    .unwrap();
    assert_eq!(abort_outcome.status, TurnStatus::Aborted);
    assert!(!path.join("aborted.txt").exists());
    drop(hold2);
    let _ = fs::remove_dir_all(path);
}

#[tokio::test]
async fn two_failures_only_stop_without_progress() {
    let path = env::temp_dir().join(new_id("lizi_repair"));
    let mut rt = fixture(&path).with_autonomy(AutonomyConfig::basic());
    let mut progress = progress::RepairProgress::default();
    let call = ToolCall {
        id: "p1".into(),
        name: "apply_patch".into(),
        arguments: json!({"path":"a.txt"}),
    };
    let failure = ToolResult {
        call_id: "p1".into(),
        tool_name: "apply_patch".into(),
        ok: false,
        content: "target text not found".into(),
        truncated: false,
        total_bytes: 21,
        artifact_id: None,
        duration_ms: 1,
    };
    progress
        .record(&mut rt, &call, failure.clone())
        .await
        .unwrap();
    fs::write(path.join("a.txt"), "new input").unwrap();
    progress
        .record(&mut rt, &call, failure.clone())
        .await
        .unwrap();
    let message = progress
        .record(&mut rt, &call, failure)
        .await
        .unwrap_err()
        .to_string();
    assert!(
        message.contains("复现")
            && message.contains("差异")
            && message.contains("target text not found")
    );
    fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn adaptive_repair_gives_new_approaches_a_chance_before_repeated_failure_guard() {
    let path = env::temp_dir().join(new_id("lizi_adaptive_repair"));
    let mut rt = fixture(&path).with_autonomy(AutonomyConfig {
        max_repeated_failures: 4,
        ..Default::default()
    });
    let mut progress = progress::RepairProgress::default();
    let call = ToolCall {
        id: "patch".into(),
        name: "apply_patch".into(),
        arguments: json!({"path":"a.txt"}),
    };
    let failure = ToolResult {
        call_id: "patch".into(),
        tool_name: "apply_patch".into(),
        ok: false,
        content: "target text not found".into(),
        truncated: false,
        total_bytes: 21,
        artifact_id: None,
        duration_ms: 0,
    };
    for _ in 0..3 {
        progress
            .record(&mut rt, &call, failure.clone())
            .await
            .unwrap();
    }
    assert!(rt
        .context
        .compile(&[])
        .messages
        .iter()
        .any(|m| m.content.contains("修复已失败 3 次")));
    let error = progress.record(&mut rt, &call, failure).await.unwrap_err();
    assert!(error.to_string().contains("4 次同类修复失败"));
    fs::remove_dir_all(path).unwrap();
}

#[tokio::test]
async fn top_level_repo_map_respects_opt_in_and_child_boundaries() {
    let root = env::temp_dir().join(new_id("lizi_repo_map_runtime_test"));
    struct Scratch(std::path::PathBuf);
    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    fs::create_dir(&root).unwrap();
    let scratch = Scratch(root);
    let (store, workspace) = (
        EventStore::new(scratch.0.join("store")).unwrap(),
        scratch.0.join("workspace"),
    );
    fs::create_dir(&workspace).unwrap();

    let seen = Arc::new(Mutex::new(Vec::new()));
    let seen_by_provider = Arc::clone(&seen);
    let provider: Arc<dyn LlmProvider> = Arc::new(ScriptedProvider {
        handler: Arc::new(move |context, _| {
            let symbol = context
                .messages
                .iter()
                .any(|message| message.content.contains("pub fn late_arrival()"));
            seen_by_provider
                .lock()
                .unwrap()
                .push((context.prefix_hash.clone(), symbol));
            lizi_llm::LlmCompletion {
                content: "ok".into(),
                reasoning: None,
                tool_calls: Vec::new(),
                usage: Usage::default(),
                latency_ms: 0,
            }
        }),
    });
    let start = |general: bool| {
        let sandbox = Arc::new(LocalGuardedSandbox::new(
            SandboxPolicy::default_for_workspace(&workspace).unwrap(),
        ));
        let tools = Arc::new(if general {
            ToolRegistry::with_general_tools()
        } else {
            ToolRegistry::with_core_tools()
        });
        LiziRuntime::start_new(
            workspace.clone(),
            store.clone(),
            provider.clone(),
            tools,
            sandbox,
            BudgetConfig::default(),
            None,
        )
        .unwrap()
    };

    let mut enabled = start(false).with_repo_map(true);
    assert!(!enabled.repo_map_scanned);
    fs::write(workspace.join("sample.rs"), "pub fn late_arrival() {}\n").unwrap();
    enabled.run_turn("inspect").await.unwrap();
    assert!(enabled.repo_map_scanned);
    fs::remove_file(workspace.join("sample.rs")).unwrap();
    enabled.run_turn("inspect again").await.unwrap();

    fs::write(workspace.join("sample.rs"), "pub fn late_arrival() {}\n").unwrap();
    let mut unset = start(false);
    unset.run_turn("inspect").await.unwrap();
    assert!(!unset.repo_map_scanned);

    let mut disabled = enabled.with_repo_map(false);
    disabled.run_turn("inspect again").await.unwrap();
    assert!(!disabled.repo_map_scanned);

    let mut general = start(true).with_repo_map(false);
    general.run_turn("inspect").await.unwrap();
    assert!(!general.repo_map_scanned);

    let mut child = start(false).with_depth(1).with_repo_map(true);
    child.run_turn("inspect").await.unwrap();
    assert!(!child.repo_map_scanned);

    let seen = seen.lock().unwrap();
    assert_eq!(
        seen.iter().map(|entry| entry.1).collect::<Vec<_>>(),
        [true, true, false, false, false, false]
    );
    assert_eq!(seen[0].0, seen[2].0);
    assert_eq!(seen[0].0, seen[3].0);
}

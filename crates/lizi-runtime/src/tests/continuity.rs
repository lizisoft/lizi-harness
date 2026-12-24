use super::*;

fn runtime(workspace: &std::path::Path) -> LiziRuntime {
    let llm = Arc::new(ScriptedProvider {
        handler: Arc::new(|_, _| lizi_llm::LlmCompletion {
            content: "ok".into(),
            reasoning: None,
            tool_calls: Vec::new(),
            usage: Usage {
                raw_input_tokens: 1000,
                input_tokens: 400,
                cache_read_tokens: 600,
                output_tokens: 10,
                estimated_cost_usd: 0.00065,
                price_table_version: Some("test".into()),
                ..Default::default()
            },
            latency_ms: 1,
        }),
    });
    let policy = SandboxPolicy::default_for_workspace(workspace).unwrap();
    LiziRuntime::start_new(
        workspace.to_owned(),
        EventStore::default_in_workspace(workspace).unwrap(),
        llm,
        Arc::new(ToolRegistry::with_core_tools()),
        Arc::new(LocalGuardedSandbox::new(policy)),
        BudgetConfig {
            max_context_tokens: 4_000,
            ..BudgetConfig::default()
        },
        None,
    )
    .unwrap()
}

fn reload(rt: &LiziRuntime) -> LiziRuntime {
    LiziRuntime::resume(
        rt.session_id.clone(),
        rt.store.clone(),
        rt.provider.clone(),
        rt.tools.clone(),
        rt.sandbox.clone(),
        rt.budget.clone(),
        None,
    )
    .unwrap()
}

#[tokio::test]
async fn resume_restores_paid_summary_and_child_exactly_once() {
    let dir = env::temp_dir().join(new_id("lizi_ledger"));
    fs::create_dir(&dir).unwrap();
    let mut rt = runtime(&dir);
    for _ in 0..6 {
        rt.run_turn("z".repeat(2100)).await.unwrap();
    }
    let control = RunControl::new();
    control
        .shared_budget
        .start(2.0, rt.total_usage.estimated_cost_usd);
    let task = ToolCall {
        id: "child".into(),
        name: "spawn_subagent".into(),
        arguments: json!({"task":"Inspect files.", "read_only":true}),
    };
    let result = rt
        .execute_spawn_subagent(&task, ExecutionMode::Ask, &control)
        .await
        .unwrap()
        .unwrap();
    assert!(result.ok);
    let history = rt.store.load_events(&rt.session_id).unwrap();
    let sources: Vec<_> = history
        .iter()
        .filter_map(|ev| match &ev.kind {
            EventKind::AuxiliaryUsageRecorded { source, .. } => Some(source.as_str()),
            _ => None,
        })
        .collect();
    assert!(sources.contains(&"compaction"));
    assert!(sources.iter().any(|s| s.starts_with("subagent:")));
    assert_eq!(rt.total_usage.raw_input_tokens, 1000 * (6 + sources.len() as u64));
    assert_eq!(reload(&rt).total_usage, rt.total_usage);
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn image_history_uses_references_and_explains_a_missing_file() {
    let dir = env::temp_dir().join(new_id("lizi_history"));
    fs::create_dir(&dir).unwrap();
    let mut rt = runtime(&dir);
    let data = "iVBORw0KGgo=";
    let opts = TurnOptions {
        images: vec![ImageAttachment {
            name: "合同摘录.png".into(),
            mime_type: "image/png".into(),
            data_base64: data.into(),
        }],
        ..Default::default()
    };
    rt.run_turn_with_control("image", opts, RunControl::new())
        .await
        .unwrap();
    let trace = fs::read_to_string(rt.store.trace_path(&rt.session_id)).unwrap();
    assert!(!trace.contains(data));
    assert_eq!(reload(&rt).context.turns()[0].images[0].data_base64, data);
    let attachment = fs::read_dir(rt.store.session_dir(&rt.session_id).join("attachments"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    fs::remove_file(attachment).unwrap();
    let restored = reload(&rt);
    assert!(restored.context.turns()[0].images.is_empty());
    assert!(restored.context.turns()[0]
        .content
        .contains("[历史图片附件已不可用]"));
    fs::remove_dir_all(dir).unwrap();
}

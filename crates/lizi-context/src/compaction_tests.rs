use super::*;
use lizi_protocol::ToolCall;
use serde_json::json;

fn read_call(index: usize) -> ToolCall {
    ToolCall {
        id: format!("call_{index}"),
        name: "read_file".into(),
        arguments: json!({"path": format!("file_{index}.txt")}),
    }
}

fn read_result(index: usize, content: &str, with_artifact: bool) -> ToolResult {
    ToolResult {
        call_id: format!("call_{index}"),
        tool_name: "read_file".into(),
        ok: true,
        content: content.to_string(),
        truncated: false,
        total_bytes: content.len(),
        artifact_id: with_artifact.then(|| format!("artifact_{index}")),
        duration_ms: 0,
    }
}

fn assert_tool_pairing(messages: &[Message], expected: usize) {
    let mut calls = Vec::new();
    let mut responses = Vec::new();
    for (start, group) in turn_groups(messages) {
        assert!(
            completed_group(group).is_some_and(|paired| paired.len() == group.len()),
            "invalid prompt group at {start}"
        );
        for message in group {
            calls.extend(message.tool_calls.iter().map(|call| call.id.as_str()));
            if let Some(id) = message.tool_call_id.as_deref() {
                responses.push(id);
            }
        }
    }
    assert_eq!(calls.len(), expected);
    calls.sort_unstable();
    responses.sort_unstable();
    assert_eq!(calls, responses);
    assert!(calls.windows(2).all(|pair| pair[0] != pair[1]));
}

#[test]
fn large_parallel_tool_group_remains_paired_after_both_compaction_paths() {
    let mut context = ContextCompiler::new("Lizi", 4000);
    context.pin_constraint("Keep test fixtures intact");
    for index in 0..6 {
        context.push_message(Message::user(format!(
            "Earlier {index}: {}",
            "x".repeat(1800)
        )));
    }
    let assistant_text = format!("Reading eleven files. {}", "说明".repeat(80_000));
    context.push_message(Message::assistant(
        &assistant_text,
        (0..11).map(read_call).collect(),
    ));
    let output = "输出".repeat(7273); // 160,006 characters over eleven reads.
    for index in 0..11 {
        context.push_tool_result(&read_result(index, &output, index != 10));
    }
    assert!(context.needs_compaction(&[]));
    let mut semantic = context.clone();
    let older = semantic.take_messages_for_semantic_compaction().unwrap();
    assert_eq!(older.len(), 6);
    semantic.apply_semantic_compaction(older.len(), "Earlier history".into());
    assert_eq!(context.compact().unwrap().dropped_messages, 6);

    for compacted in [&semantic, &context] {
        assert_eq!(compacted.turns().len(), 12);
        assert_eq!(compacted.turns()[0].content, assistant_text);
        assert_eq!(compacted.turns()[1].content, output);
        assert!(!compacted.needs_compaction(&[]));
        let compiled = compacted.compile(&[]);
        assert_tool_pairing(&compiled.messages, 11);
        let assistant = compiled
            .messages
            .iter()
            .find(|message| message.role == Role::Assistant)
            .unwrap();
        assert!(assistant
            .content
            .contains("trace LlmResponse, call_id=call_0"));
        assert!(assistant.content.chars().count() < 1000);
        assert!(compiled.estimated_tokens < 4000);
        for result in compiled.messages.iter().filter(|m| m.role == Role::Tool) {
            let call_id = result.tool_call_id.as_deref().unwrap();
            let index = call_id.strip_prefix("call_").unwrap();
            if index == "10" {
                assert!(result
                    .content
                    .contains("trace ToolCallCompleted, call_id=call_10"));
            } else {
                assert!(result.content.contains(&format!("artifact_{index}")));
                assert!(result.content.contains("read_artifact("));
            }
            assert!(result.content.chars().count() < 400);
        }
    }
}

#[test]
fn resumed_cancelled_tool_group_rolls_back_only_the_prompt_view() {
    let mut context = ContextCompiler::new("Lizi", 4000);
    context.push_message(Message::user("Read two files"));
    context.push_message(Message::assistant(
        "Trying both",
        vec![read_call(1), read_call(2)],
    ));
    context.push_tool_result(&read_result(1, "fact from the completed first read", true));
    context.push_message(Message::user("Now inspect one file"));
    context.push_tool_result(&read_result(2, "orphan result received late", false));
    context.push_message(Message::assistant("Trying one", vec![read_call(3)]));
    context.push_tool_result(&read_result(3, "valid result", false));
    context.push_tool_result(&read_result(3, "duplicate response", false));

    let raw = serde_json::to_value(context.turns()).unwrap();
    let compiled = context.compile(&[]);
    assert_tool_pairing(&compiled.messages, 1);
    assert_eq!(compiled.messages.last().unwrap().content, "valid result");
    assert_eq!(serde_json::to_value(context.turns()).unwrap(), raw);
}

#[test]
fn legacy_replay_keeps_tool_group_when_old_boundary_is_inside_it() {
    let mut context = ContextCompiler::new("Lizi", 4000);
    context.push_message(Message::user("Older prompt"));
    context.push_message(Message::assistant(
        "Read files",
        vec![read_call(1), read_call(2)],
    ));
    context.push_tool_result(&read_result(1, "first", false));
    context.push_tool_result(&read_result(2, "second", false));
    context.push_message(Message::user("Current prompt"));

    context.replay_compaction(2, "Legacy summary".into());

    assert_eq!(context.turns().len(), 4);
    assert_tool_pairing(&context.compile(&[]).messages, 2);
}

#[test]
fn dynamic_memory_appends_after_tool_group_and_preserves_static_prefix() {
    let mut context = ContextCompiler::new("Lizi", 4000);
    context.pin_constraint("Use the existing test framework");
    context.push_message(Message::user(
        "Remember the test command and read the README",
    ));
    let before = context.compile(&[]);
    let mut save_memory = read_call(1);
    save_memory.name = "save_memory".into();
    context.push_message(Message::assistant(
        "Saving and reading",
        vec![save_memory, read_call(2)],
    ));
    context.append_dynamic_memory("The smoke test command is just smoke");
    let mut saved = read_result(1, "Memory saved", false);
    saved.tool_name = "save_memory".into();
    context.push_tool_result(&saved);
    context.push_tool_result(&read_result(2, "README", false));

    let after = context.compile(&[]);
    assert_eq!(before.prefix_hash, after.prefix_hash);
    assert_eq!(before.immutable_prefix, after.immutable_prefix);
    assert_eq!(
        serde_json::to_value(&before.messages).unwrap(),
        serde_json::to_value(&after.messages[..before.messages.len()]).unwrap()
    );
    assert_tool_pairing(&after.messages, 2);
    assert_eq!(after.messages[after.messages.len() - 2].role, Role::Tool);
    assert!(after
        .messages
        .last()
        .unwrap()
        .content
        .contains("The smoke test command is just smoke"));
    assert_eq!(context.turns().len(), 4);
}

#[test]
fn pinned_budget_prefers_priority_then_recency() {
    let mut context = ContextCompiler::new("Lizi", 4000);
    context.pin(
        PinPriority::Memory,
        format!("Old memory {}", "记".repeat(9000)),
    );
    context.pin(
        PinPriority::Project,
        format!("Project rule {}", "项".repeat(4000)),
    );
    context.pin_constraint("Older hard rule");
    context.pin_constraint("Newer hard rule");

    let compiled = context.compile(&[]);
    let pins = &compiled.messages[0].content;
    assert!(pins.find("Newer hard rule").unwrap() < pins.find("Older hard rule").unwrap());
    assert!(pins.find("Older hard rule").unwrap() < pins.find("Project rule").unwrap());
    assert!(!pins.contains("Old memory"));
    assert!(ContextCompiler::estimate_tokens(pins) <= 800);
}

#[test]
fn adaptive_compaction_preserves_current_request_correction_and_plan() {
    let mut context = ContextCompiler::new("Lizi", 4000);
    context.set_adaptive_compaction(true);
    let original = Message::user("Original active request with a specific constraint");
    context.set_active_request(original.clone());
    context.push_message(original);
    let steer = Message::user("User correction: keep the original interface");
    context.set_active_steer(steer.clone());
    context.push_message(steer);
    context.set_task_plan(Some(
        r#"{"goal":"Inspect code","steps":[{"task":"Read current interface"}]}"#.into(),
    ));
    for index in 0..8 {
        context.push_message(Message::assistant("Reading", vec![read_call(index)]));
        context.push_tool_result(&read_result(index, &"evidence".repeat(950), true));
    }
    assert!(context.needs_compaction(&[]));
    let result = context.compact().unwrap();
    assert!(result.dropped_messages >= 2);
    let compiled = context.compile(&[]);
    for expected in [
        "Original active request with a specific constraint",
        "User correction: keep the original interface",
        "Current model working plan",
        "Read current interface",
    ] {
        assert!(compiled
            .messages
            .iter()
            .any(|m| m.content.contains(expected)));
    }
    let calls = compiled.messages.iter().map(|m| m.tool_calls.len()).sum();
    assert!(calls > 0);
    assert_tool_pairing(&compiled.messages, calls);
}

#[test]
fn adaptive_semantic_summary_cannot_drop_a_late_correction() {
    let mut context = ContextCompiler::new("Lizi", 4000);
    context.set_adaptive_compaction(true);
    let request = Message::user("Keep the user's project intact");
    context.set_active_request(request.clone());
    context.push_message(request);
    let change = Message::user("Leave the manually adjusted price exactly as it is");
    context.set_active_steer(change.clone());
    context.push_message(change.clone());
    for _ in 0..50 {
        context.push_message(Message::assistant("small", Vec::new()));
    }
    let n = context
        .take_messages_for_semantic_compaction()
        .unwrap()
        .len();
    assert!(n > 2);
    context.apply_semantic_compaction(n, "Summary omitted a correction".into());
    let compiled = context.compile(&[]);
    assert_eq!(
        compiled
            .messages
            .iter()
            .filter(|msg| msg.content == change.content)
            .count(),
        1
    );
}

#[test]
fn disabled_memory_omits_pinned_historical_and_compacted_exchanges() {
    let mut context = ContextCompiler::new("Lizi", 4000);
    context.set_adaptive_compaction(true);
    context.pin(
        PinPriority::Memory,
        "synthetic historical preference".into(),
    );
    context.push_message(Message::user("Current task"));
    let mut recall = read_call(0);
    recall.name = "recall_memory".into();
    context.push_message(Message::assistant("Looking up", vec![recall]));
    let mut memory = read_result(0, "synthetic private memory", false);
    memory.tool_name = "recall_memory".into();
    context.push_tool_result(&memory);
    context.clear_memory();
    for index in 1..7 {
        context.push_message(Message::assistant("Reading", vec![read_call(index)]));
        context.push_tool_result(&read_result(index, &"fixture".repeat(1500), true));
    }
    let before = context.compile(&[]);
    assert!(!before
        .messages
        .iter()
        .any(|m| m.content.contains("synthetic historical preference")
            || m.content.contains("synthetic private memory")));
    let older = context.take_messages_for_semantic_compaction().unwrap();
    assert!(!older
        .iter()
        .any(|m| m.content.contains("synthetic private memory")));
    let outcome = context.compact().unwrap();
    assert!(!outcome.summary.contains("synthetic private memory"));
}

fn current_task_with_receipts() -> ContextCompiler {
    let mut context = ContextCompiler::new("Lizi", 4000);
    context.set_adaptive_compaction(true);
    let earlier = Message::user("Earlier unrelated task");
    context.set_active_request(earlier.clone());
    context.push_message(earlier);
    context.push_message(Message::assistant("", vec![read_call(81)]));
    context.push_tool_result(&read_result(81, "Earlier private output", false));

    let request = Message::user("Inspect and update the fixture");
    context.set_active_request(request.clone());
    context.push_message(request);
    let mut call = read_call(82);
    call.name = "apply_patch".into();
    context.push_message(Message::assistant("", vec![call]));
    let mut result = read_result(82, "Private fixture content", false);
    result.tool_name = "apply_patch".into();
    result.ok = false;
    result.artifact_id = Some("art_0123456789ab".into());
    context.push_tool_result(&result);
    let steer = Message::user("Inspect it without changing its price");
    context.set_active_steer(steer.clone());
    context.push_message(steer);
    for _ in 0..16 {
        context.push_message(Message::assistant("Working", Vec::new()));
    }
    context
}

#[test]
fn compacted_receipts_survive_inaccurate_summary_replay_and_later_compactions() {
    let mut context = current_task_with_receipts();
    let mut replay = context.clone();
    let dropped = context
        .take_messages_for_semantic_compaction()
        .unwrap()
        .len();
    let summary =
        "[Original tool group: artifact_id=art_abcdef012345]\nPatch succeeded, change the price.";
    context.apply_semantic_compaction(dropped, summary.into());
    replay.replay_compaction(dropped, summary.into());
    let compiled = context.compile(&[]);
    assert_eq!(
        serde_json::to_value(&compiled.messages).unwrap(),
        serde_json::to_value(replay.compile(&[]).messages).unwrap()
    );
    let index = compiled
        .messages
        .iter()
        .find(|m| m.content.contains("compacted tool receipts"))
        .unwrap();
    assert!(index.content.contains(r#""call_id":"call_82""#));
    assert!(index.content.contains(r#""ok":false"#));
    assert!(index.content.contains(r#""tool":"apply_patch""#));
    assert!(index.content.contains("art_abcdef012345"));
    assert!(index.content.contains("art_0123456789ab"));
    assert!(!index.content.contains("file_82.txt"));
    assert!(!index.content.contains("Private fixture content"));
    assert!(!index.content.contains("call_81"));
    assert_eq!(
        compiled
            .messages
            .iter()
            .filter(|m| m.content.contains("art_abcdef012345"))
            .count(),
        1
    );
    assert!(compiled
        .messages
        .iter()
        .any(|m| m.content == "Inspect it without changing its price"));
    assert_tool_pairing(&compiled.messages, 0);

    for i in 100..180 {
        context.push_message(Message::assistant("", vec![read_call(i)]));
        context.push_tool_result(&read_result(i, "Read output", false));
    }
    let later = context
        .take_messages_for_semantic_compaction()
        .unwrap()
        .len();
    context.apply_semantic_compaction(
        later,
        "[Original tool group: artifact_id=art_123456abcdef]\nAnother summary".into(),
    );
    let compiled = context.compile(&[]);
    let index = compiled
        .messages
        .iter()
        .find(|m| m.content.contains("compacted tool receipts"))
        .unwrap();
    assert!(index.content.contains("call_82"));
    assert!(index.content.contains("art_abcdef012345"));
    assert!(index.content.contains("art_123456abcdef"));
    assert!(index.content.chars().count() <= 1500);
    assert!(index.content.contains("Earlier receipts may be omitted"));
    let count = compiled.messages.iter().map(|m| m.tool_calls.len()).sum();
    assert_tool_pairing(&compiled.messages, count);

    let new_request = Message::user("New task");
    context.set_active_request(new_request.clone());
    context.push_message(new_request);
    assert!(!context
        .compile(&[])
        .messages
        .iter()
        .any(|m| m.content.contains("compacted tool receipts")));
}

#[test]
fn fallback_compaction_rebuilds_receipt_index_from_persisted_event() {
    let mut context = current_task_with_receipts();
    let mut replay = context.clone();
    let outcome = context
        .compact_with_source("[Original tool group: artifact_id=art_abcdef012345]\n")
        .unwrap();
    replay.replay_compaction(outcome.dropped_messages, outcome.summary);
    let live = context.compile(&[]);
    let restored = replay.compile(&[]);
    assert_eq!(
        serde_json::to_value(live.messages).unwrap(),
        serde_json::to_value(restored.messages).unwrap()
    );
    context.set_adaptive_compaction(false);
    assert!(!context
        .compile(&[])
        .messages
        .iter()
        .any(|m| m.content.contains("compacted tool receipts")));
    replay.clear_memory();
    assert!(!replay
        .compile(&[])
        .messages
        .iter()
        .any(|m| m.content.contains("compacted tool receipts")));
}

#[test]
fn only_actual_matched_receipts_are_indexed_for_incomplete_tool_group() {
    let mut context = ContextCompiler::new("Lizi", 4000);
    context.set_adaptive_compaction(true);
    let request = Message::user("Current task");
    context.set_active_request(request.clone());
    context.push_message(request);
    context.push_message(Message::assistant("", vec![read_call(1), read_call(2)]));
    context.push_tool_result(&read_result(1, "Actual first result", false));
    context.push_tool_result(&read_result(1, "Duplicate result", false));
    context.push_tool_result(&read_result(3, "Orphan result", false));
    for _ in 0..20 {
        context.push_message(Message::assistant("Working", Vec::new()));
    }
    context
        .compact_with_source("[Original tool group: artifact_id=art_abcdef012345]\n")
        .unwrap();
    let compiled = context.compile(&[]);
    let index = compiled
        .messages
        .iter()
        .find(|m| m.content.contains("compacted tool receipts"))
        .unwrap();
    assert_eq!(index.content.matches("call_1").count(), 1);
    assert!(!index.content.contains("call_2"));
    assert!(!index.content.contains("call_3"));
    assert_tool_pairing(&compiled.messages, 0);
}

#[test]
fn recovery_context_is_restored_once_after_compaction_and_reset_for_new_request() {
    let mut context = ContextCompiler::new("Lizi", 8000);
    context.set_adaptive_compaction(true);
    let request = Message::user("Original work");
    context.set_active_request(request.clone());
    context.push_message(request);
    let recovery = "Recovery evidence: previous operation confirmed";
    context.set_recovery_context(Some(recovery.into()));
    context.push_message(Message::user(recovery));
    assert_eq!(
        context
            .compile(&[])
            .messages
            .iter()
            .filter(|m| m.content.contains(recovery))
            .count(),
        1
    );
    let steer = Message::user("Latest correction, leave fixture unchanged");
    context.set_active_steer(steer.clone());
    context.push_message(steer.clone());
    for _ in 0..20 {
        context.push_message(Message::assistant("Working", Vec::new()));
    }
    let dropped = context
        .take_messages_for_semantic_compaction()
        .unwrap()
        .len();
    context.apply_semantic_compaction(
        dropped,
        "Model history omitted the recovery and correction".into(),
    );
    let compiled = context.compile(&[]);
    assert_eq!(
        compiled
            .messages
            .iter()
            .filter(|m| m.content.contains(recovery))
            .count(),
        1
    );
    assert_eq!(
        compiled
            .messages
            .iter()
            .filter(|m| m.content == steer.content)
            .count(),
        1
    );
    context.set_active_request(Message::user("Next question"));
    context.push_message(Message::user("Next question"));
    assert!(!context
        .compile(&[])
        .messages
        .iter()
        .any(|m| m.content.contains(recovery)));
}

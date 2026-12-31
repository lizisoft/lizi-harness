//! Lossless projections for one revision request. The original event history
//! and document snapshot are never rewritten or shared across sessions.
use lizi_context::{CompiledContext, ContextCompiler};
use lizi_protocol::Role;
use serde_json::{json, Value};
use std::collections::HashMap;

pub(super) fn document_hint(evidence: &Value) -> Option<String> {
    let source = evidence["source"].as_array()?;
    let tables = source
        .iter()
        .filter(|row| row["id"].as_str().is_some_and(|id| id.starts_with('t')))
        .count();
    Some(format!(
        "原稿共 {} 个文本块（其中 {} 个在表格内）。可按编号、原文片段或页偏移定位。",
        source.len(),
        tables
    ))
}

/// Only remove fields whose values are known to be identical to their source
/// row. The source is ordered and complete, and all changed text is present.
pub(super) fn compact_review_evidence(evidence: &Value) -> Value {
    let Some(source) = evidence["source"].as_array() else {
        return evidence.clone();
    };
    let mut originals = HashMap::new();
    for (index, row) in source.iter().enumerate() {
        let (Some(id), Some(text)) = (row["id"].as_str(), row["text"].as_str()) else {
            return evidence.clone();
        };
        if originals.insert(id, (index + 1, text)).is_some() {
            return evidence.clone();
        }
    }
    let mut compact = evidence.clone();
    compact["source"] = compact_source(source);
    for section in ["diff", "guards"] {
        if let Some(rows) = compact[section].as_array_mut() {
            for row in rows {
                let Some(fields) = row.as_object_mut() else {
                    continue;
                };
                let Some(&(position, text)) = fields
                    .get("id")
                    .and_then(Value::as_str)
                    .and_then(|id| originals.get(id))
                else {
                    continue;
                };
                if fields.get("paragraph").and_then(Value::as_u64) == Some(position as u64) {
                    fields.remove("paragraph");
                }
                if section == "diff" && fields.get("before").and_then(Value::as_str) == Some(text) {
                    fields.remove("before");
                }
                if section == "guards"
                    && fields.get("whole") == Some(&Value::Bool(true))
                    && fields.get("quote").and_then(Value::as_str) == Some(text)
                {
                    fields.remove("quote");
                }
            }
        }
    }
    compact
}

/// A canonical positive ordinal has exactly the decimal spelling emitted by
/// the document catalogue. Ambiguous or unfamiliar IDs stay literal.
fn positive_ordinal(text: &str) -> Option<u64> {
    if text.is_empty() || text.starts_with('0') || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// pN or tNrNcNpN. Comparing the complete prefix ending in p ensures a
/// table paragraph run can never cross a cell or table boundary.
fn paragraph_coordinate(id: &str) -> Option<(&str, u64)> {
    let (location, ordinal) = id.rsplit_once('p')?;
    if !location.is_empty() {
        let (table, rest) = location.strip_prefix('t')?.split_once('r')?;
        let (row, column) = rest.split_once('c')?;
        positive_ordinal(table)?;
        positive_ordinal(row)?;
        positive_ordinal(column)?;
    }
    let number = positive_ordinal(ordinal)?;
    Some((&id[..id.len() - ordinal.len()], number))
}

fn plain_source_row(row: &Value) -> Option<(&str, &str)> {
    let fields = row.as_object()?;
    if fields.len() != 2 {
        return None;
    }
    Some((fields.get("id")?.as_str()?, fields.get("text")?.as_str()?))
}

fn literal_source_row(row: &Value) -> Value {
    if let Some((id, text)) = plain_source_row(row) {
        json!([id, text])
    } else {
        row.clone()
    }
}

/// Encode only runs of strictly consecutive IDs, preserving source order and
/// all strings. The number form represents exact empty strings. Text runs
/// are deliberately kept short so every real ID can be located easily.
fn compact_source(source: &[Value]) -> Value {
    const MIN_RUN: usize = 3;
    const MAX_TEXT_RUN: usize = 16;
    let mut result = Vec::new();
    let mut index = 0;
    while index < source.len() {
        let Some((first_id, first_text)) = plain_source_row(&source[index]) else {
            result.push(source[index].clone());
            index += 1;
            continue;
        };
        let Some((prefix, mut ordinal)) = paragraph_coordinate(first_id) else {
            result.push(literal_source_row(&source[index]));
            index += 1;
            continue;
        };
        let empty = first_text.is_empty();
        let mut end = index + 1;
        for row in &source[end..] {
            if !empty && end - index >= MAX_TEXT_RUN {
                break;
            }
            let Some((id, text)) = plain_source_row(row) else {
                break;
            };
            let Some((next_prefix, next_ordinal)) = paragraph_coordinate(id) else {
                break;
            };
            if next_prefix != prefix
                || ordinal.checked_add(1) != Some(next_ordinal)
                || text.is_empty() != empty
            {
                break;
            }
            end += 1;
            ordinal = next_ordinal;
        }
        let run = &source[index..end];
        let literal: Vec<_> = run.iter().map(literal_source_row).collect();
        let packed = if empty {
            json!([first_id, run.len()])
        } else {
            json!([
                first_id,
                run.iter().map(|row| &row["text"]).collect::<Vec<_>>()
            ])
        };
        let literal_bytes = literal
            .iter()
            .map(|row| row.to_string().len())
            .sum::<usize>()
            + run.len().saturating_sub(1);
        if run.len() >= MIN_RUN && packed.to_string().len() < literal_bytes {
            result.push(packed);
        } else {
            result.extend(literal);
        }
        index = end;
    }
    Value::Array(result)
}

fn row_id(row: &Value) -> Option<&str> {
    row.as_object()
        .and_then(|fields| fields.get("id"))
        .or_else(|| row.as_array().and_then(|items| items.first()))
        .and_then(Value::as_str)
}

fn full_read_original(row: &Value) -> Option<&str> {
    let (text, metadata) = if let Some(items) = row.as_array() {
        (items.get(1)?.as_str()?, items.get(2))
    } else {
        (row["text"].as_str()?, Some(row))
    };
    let incomplete = metadata.is_some_and(|fields| {
        fields["text_truncated"] == true
            || fields["text_offset"]
                .as_u64()
                .is_some_and(|offset| offset != 0)
            || fields["text_bytes"]
                .as_u64()
                .is_some_and(|bytes| bytes != text.len() as u64)
    });
    (!incomplete).then_some(text)
}

fn full_diff_before(row: &Value) -> Option<&str> {
    let text = row["before"].as_str()?;
    let incomplete = row["before_truncated"] == true
        || row["before_offset"]
            .as_u64()
            .is_some_and(|offset| offset != 0)
        || row["before_bytes"]
            .as_u64()
            .is_some_and(|bytes| bytes != text.len() as u64);
    (!incomplete).then_some(text)
}

/// Retain tool-call pairing and the first literal copy of each block or
/// receipt. References can point only to complete results in this projection.
/// If the general compiler has removed a group, it cannot create a reference.
pub(crate) fn compact_working_context(compiled: &mut CompiledContext) {
    let mut counts = HashMap::new();
    for message in &compiled.messages {
        if message.role == Role::Tool {
            if let Some(id) = &message.tool_call_id {
                *counts.entry(id.clone()).or_insert(0usize) += 1;
            }
        }
    }
    let mut receipts: HashMap<(String, String), String> = HashMap::new();
    let mut literal_rows: HashMap<(String, String), String> = HashMap::new();
    let mut originals: HashMap<(String, String), String> = HashMap::new();
    for message in &mut compiled.messages {
        let (Some(name), Some(call_id)) = (&message.tool_name, &message.tool_call_id) else {
            continue;
        };
        if message.role != Role::Tool
            || !matches!(name.as_str(), "doc_read" | "doc_diff")
            || counts.get(call_id) != Some(&1)
        {
            continue;
        }
        let Ok(mut receipt) = serde_json::from_str::<Value>(&message.content) else {
            continue;
        };
        if receipt["ok"] != true || (name == "doc_diff" && receipt["checks"]["ok"] != true) {
            // Never substitute a failed result or a failed deterministic check.
            continue;
        }
        let receipt_key = (name.clone(), receipt.to_string());
        if let Some(previous) = receipts.get(&receipt_key) {
            let reference = json!({"same_receipt_as":previous}).to_string();
            if replace_if_shorter(
                &mut message.content,
                reference,
                &mut compiled.estimated_tokens,
            ) {
                continue;
            }
        }
        let section = if name == "doc_read" { "blocks" } else { "diff" };
        let Some(rows) = receipt[section].as_array_mut() else {
            continue;
        };
        let mut row_counts = HashMap::new();
        for row in rows.iter() {
            if let Some(id) = row_id(row) {
                *row_counts.entry(id.to_owned()).or_insert(0usize) += 1;
            }
        }
        let mut changed = false;
        for row in rows.iter_mut() {
            let Some(id) = row_id(row) else {
                continue;
            };
            if row_counts.get(id) != Some(&1) {
                continue;
            }
            let key = (name.clone(), row.to_string());
            if let Some(previous) = literal_rows.get(&key) {
                let reference = json!({"id":id,"same_as":previous});
                if reference.to_string().chars().count() < key.1.chars().count() {
                    *row = reference;
                    changed = true;
                    continue;
                }
            }
            if name == "doc_diff" {
                if let Some(previous) = full_diff_before(row)
                    .and_then(|text| originals.get(&(id.to_owned(), text.to_owned())))
                {
                    let mut reference = row.clone();
                    if let Some(fields) = reference.as_object_mut() {
                        fields.remove("before");
                        fields.insert("before_from".into(), json!(previous));
                        if reference.to_string().chars().count() < key.1.chars().count() {
                            *row = reference;
                            changed = true;
                            continue;
                        }
                    }
                }
            } else if let Some(text) = full_read_original(row) {
                originals
                    .entry((id.to_owned(), text.to_owned()))
                    .or_insert_with(|| call_id.clone());
            }
            literal_rows.entry(key).or_insert_with(|| call_id.clone());
        }
        if !changed {
            receipts
                .entry(receipt_key)
                .or_insert_with(|| call_id.clone());
        } else {
            replace_if_shorter(
                &mut message.content,
                receipt.to_string(),
                &mut compiled.estimated_tokens,
            );
        }
    }
}

fn replace_if_shorter(content: &mut String, replacement: String, estimate: &mut usize) -> bool {
    let old = ContextCompiler::estimate_tokens(content);
    let new = ContextCompiler::estimate_tokens(&replacement);
    if new >= old {
        return false;
    }
    *content = replacement;
    *estimate = estimate.saturating_sub(old - new);
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use lizi_protocol::{Message, ToolCall};

    #[test]
    fn review_retains_source_all_after_text_and_exact_protection() {
        let original = "完整原文，保留此句";
        let evidence = json!({
            "source":[{"id":"p1","text":original},{"id":"t1r1c1p1","text":"表格原文"}],
            "diff":[{"id":"p1","paragraph":1,"before":original,"after":"修改后的全部文字"}],
            "guards":[{"id":"t1r1c1p1","paragraph":2,"quote":"表格原文","whole":true},
                {"id":"p1","paragraph":1,"quote":"保留此句","whole":false}],
            "notice":"通知草稿","version":4
        });
        let compact = compact_review_evidence(&evidence);
        assert_eq!(
            compact["source"],
            json!([["p1", original], ["t1r1c1p1", "表格原文"]])
        );
        assert_eq!(
            compact["diff"],
            json!([{"id":"p1","after":"修改后的全部文字"}])
        );
        assert_eq!(
            compact["guards"],
            json!([
                {"id":"t1r1c1p1","whole":true},{"id":"p1","quote":"保留此句","whole":false}
            ])
        );
        assert_eq!(compact["notice"], evidence["notice"]);
        assert_eq!(compact["version"], evidence["version"]);
        assert!(compact.to_string().len() < evidence.to_string().len());
    }

    #[test]
    fn inconsistent_or_unknown_review_fields_are_preserved() {
        let evidence = json!({
            "source":[{"id":"p1","text":"原稿","extra":true}],
            "diff":[{"id":"p1","paragraph":9,"before":"另一原文","after":"修订"}],
            "guards":[{"id":"p1","paragraph":9,"whole":true,"quote":"其他内容"}],
            "notice":null,"version":1
        });
        assert_eq!(compact_review_evidence(&evidence), evidence);
    }

    // Independent reconstruction of the documented review wire format. No
    // production run detection or ID parsing is reused in these assertions.
    fn expanded_source(encoded: &Value) -> Value {
        let mut decoded = Vec::new();
        for row in encoded.as_array().unwrap() {
            if row.is_object() {
                decoded.push(row.clone());
                continue;
            }
            let items = row.as_array().unwrap();
            assert_eq!(items.len(), 2);
            let first = items[0].as_str().unwrap();
            if let Some(text) = items[1].as_str() {
                decoded.push(json!({"id":first,"text":text}));
                continue;
            }
            let texts: Vec<&str> = if let Some(count) = items[1].as_u64() {
                assert!(count > 0);
                vec![""; usize::try_from(count).unwrap()]
            } else {
                items[1]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|text| text.as_str().unwrap())
                    .collect()
            };
            let suffix = first.rfind('p').unwrap() + 1;
            let number: u64 = first[suffix..].parse().unwrap();
            for (offset, text) in texts.into_iter().enumerate() {
                let id = format!("{}{}", &first[..suffix], number + offset as u64);
                decoded.push(json!({"id":id,"text":text}));
            }
        }
        Value::Array(decoded)
    }

    fn assert_source_round_trip(original: &Value, projected: &Value) {
        let recovered = expanded_source(projected);
        assert_eq!(
            serde_json::to_vec(&recovered).unwrap(),
            serde_json::to_vec(original).unwrap()
        );
        for (expected, actual) in original
            .as_array()
            .unwrap()
            .iter()
            .zip(recovered.as_array().unwrap())
        {
            assert_eq!(
                expected["id"].as_str().unwrap().as_bytes(),
                actual["id"].as_str().unwrap().as_bytes()
            );
            assert_eq!(
                expected["text"].as_str().unwrap().as_bytes(),
                actual["text"].as_str().unwrap().as_bytes()
            );
        }
    }

    #[test]
    fn review_source_ranges_round_trip_exact_text_and_metadata() {
        let source = json!([
            {"id":"p1","text":"原文\n\t\"引号\""},
            {"id":"p2","text":" "},
            {"id":"p3","text":"e\u{0301}\u{1f642}"},
            {"id":"p4","text":""},
            {"id":"p6","text":""},
            {"id":"p7","text":""},
            {"id":"p8","text":""},
            {"id":"p9","text":""},
            {"id":"p10","text":"","style":{"font":"宋体","size":10.5},"editable":false},
            {"id":"p11","text":""},
            {"id":"p12","text":""},
            {"id":"t1r1c1p1","text":""},
            {"id":"t1r1c1p2","text":""},
            {"id":"t1r1c1p3","text":""},
            {"id":"t1r1c2p1","text":""},
            {"id":"t1r1c2p3","text":""},
            {"id":"t2r1c1p4","text":""},
            {"id":"p013","text":""},
            {"id":"p014","text":""},
            {"id":"p015","text":""},
            {"id":"t01r1c1p1","text":""},
            {"id":"t01r1c1p2","text":""},
            {"id":"t01r1c1p3","text":""},
            {"id":"p18446744073709551615","text":""},
            {"id":"p18446744073709551616","text":""}
        ]);
        let evidence = json!({"source":source,"diff":[{"id":"p6","paragraph":5,"before":"","after":"填写"}],
            "guards":[{"id":"t1r1c1p2","paragraph":13,"quote":"","whole":true}],"notice":null,"version":1});
        let projected = compact_review_evidence(&evidence);
        assert_source_round_trip(&source, &projected["source"]);
        let encoded = projected["source"].as_array().unwrap();
        assert_eq!(
            encoded[0],
            json!(["p1", ["原文\n\t\"引号\"", " ", "e\u{0301}\u{1f642}"]])
        );
        assert_eq!(encoded[1], json!(["p4", ""]));
        assert_eq!(encoded[2], json!(["p6", 4]));
        assert_eq!(encoded[3], source[8]);
        assert_eq!(encoded[4], json!(["p11", ""]));
        assert_eq!(encoded[5], json!(["p12", ""]));
        assert_eq!(encoded[6], json!(["t1r1c1p1", 3]));
        assert!(encoded.contains(&json!(["t1r1c2p1", ""])));
        assert!(encoded.contains(&json!(["t1r1c2p3", ""])));
        assert!(encoded.contains(&json!(["t2r1c1p4", ""])));
        assert!(encoded.contains(&json!(["p013", ""])));
        assert!(encoded.contains(&json!(["t01r1c1p2", ""])));
        assert!(encoded.contains(&json!(["p18446744073709551616", ""])));
        assert_eq!(projected["diff"], json!([{"id":"p6","after":"填写"}]));
        assert_eq!(projected["guards"], json!([{"id":"t1r1c1p2","whole":true}]));
    }

    #[test]
    fn sparse_long_table_keeps_all_cell_and_paragraph_ids() {
        let mut source = Vec::new();
        for index in 1..=240 {
            let text = if index % 24 == 0 { "普通段落" } else { "" };
            source.push(json!({"id":format!("p{index}"),"text":text}));
        }
        for cell in 1..=160 {
            for ordinal in [1, 2, 3, 4, 5, 7] {
                let text = if ordinal == 7 {
                    "稀疏单元格内容"
                } else {
                    ""
                };
                source.push(json!({"id":format!("t1r{cell}c1p{ordinal}"),"text":text}));
            }
        }
        let source = Value::Array(source);
        let encoded = compact_source(source.as_array().unwrap());
        assert_source_round_trip(&source, &encoded);
        let literal = Value::Array(
            source
                .as_array()
                .unwrap()
                .iter()
                .map(literal_source_row)
                .collect(),
        );
        assert!(encoded.to_string().len() < literal.to_string().len() / 2);
        let rows = encoded.as_array().unwrap();
        assert!(rows.contains(&json!(["t1r1c1p1", 5])));
        assert!(rows.contains(&json!(["t1r160c1p1", 5])));
        assert!(rows.contains(&json!(["t1r160c1p7", "稀疏单元格内容"])));
    }

    #[test]
    fn duplicate_source_ids_preserve_original_evidence() {
        let evidence = json!({"source":[{"id":"p1","text":""},{"id":"p1","text":"不同原文"}],
            "diff":[{"id":"p1","before":"","after":"填写"}],"guards":[]});
        assert_eq!(compact_review_evidence(&evidence), evidence);
    }

    fn exchange(id: &str, name: &str, args: Value, receipt: Value) -> [Message; 2] {
        [
            Message::assistant(
                "",
                vec![ToolCall {
                    id: id.into(),
                    name: name.into(),
                    arguments: args,
                }],
            ),
            Message::tool(id, name, receipt.to_string()),
        ]
    }

    #[test]
    fn diff_references_only_complete_matching_originals() {
        let original = "一段完整原文".repeat(40);
        let read = json!({"ok":true,"version":0,"blocks":[
            ["p1",original],["p2",original,{"text_truncated":true}],["p3","原文"]]});
        let diff = json!({"ok":true,"version":1,"checks":{"ok":true},"diff":[
            {"id":"p1","before":original,"after":"新文本"},
            {"id":"p2","before":original,"after":"新文本"},
            {"id":"p3","before":"原文","after":"新文本"}]});
        let mut compiler = ContextCompiler::new("rules", 10000);
        compiler.push_message(Message::user("修改"));
        for message in exchange("read-1", "doc_read", json!({}), read) {
            compiler.push_message(message);
        }
        for message in exchange("diff-1", "doc_diff", json!({}), diff.clone()) {
            compiler.push_message(message);
        }
        let mut compiled = compiler.compile(&[]);
        compact_working_context(&mut compiled);
        let projected = serde_json::from_str::<Value>(&compiled.messages[4].content).unwrap();
        assert_eq!(
            projected["diff"][0],
            json!({"id":"p1","before_from":"read-1","after":"新文本"})
        );
        assert_eq!(projected["diff"][1], diff["diff"][1]);
        assert_eq!(projected["diff"][2], diff["diff"][2]);
    }

    #[test]
    fn references_only_preserved_literal_rows_and_successful_receipts() {
        let row = json!(["p1", "原稿文字".repeat(40)]);
        let page = json!({"ok":true,"version":0,"blocks":[row],"total":1});
        let changed = json!({"ok":true,"version":1,"blocks":[row],"total":2});
        let failure = json!({"ok":false,"code":"read_error","detail":"需要修复"});
        let mut compiler = ContextCompiler::new("rules", 10000);
        compiler.push_message(Message::user("按要求修改"));
        for (id, receipt) in [
            ("a", page.clone()),
            ("b", page.clone()),
            ("c", changed),
            ("d", failure.clone()),
            ("e", failure.clone()),
        ] {
            for message in exchange(id, "doc_read", json!({}), receipt) {
                compiler.push_message(message);
            }
        }
        let mut compiled = compiler.compile(&[]);
        let prefix = compiled.prefix_hash.clone();
        let initial_tokens = compiled.estimated_tokens;
        compact_working_context(&mut compiled);
        assert_eq!(compiled.prefix_hash, prefix);
        assert_eq!(compiled.messages.len(), 11);
        assert_eq!(compiled.messages[2].content, page.to_string());
        assert_eq!(
            compiled.messages[4].content,
            json!({"same_receipt_as":"a"}).to_string()
        );
        assert_eq!(
            serde_json::from_str::<Value>(&compiled.messages[6].content).unwrap()["blocks"],
            json!([{"id":"p1","same_as":"a"}])
        );
        assert_eq!(compiled.messages[8].content, failure.to_string());
        assert_eq!(compiled.messages[10].content, failure.to_string());
        assert_eq!(compiled.messages[6].tool_call_id.as_deref(), Some("c"));
        assert!(compiled.estimated_tokens < initial_tokens);
    }
}

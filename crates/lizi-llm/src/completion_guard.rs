use anyhow::{anyhow, bail, Result};
use lizi_protocol::{new_id, ToolCall};
use serde_json::Value;
use std::collections::HashSet;

/// Older gateways omit the reason; that is not itself an SSE completion marker.
pub(super) fn stop_reason(value: &Value, anthropic: bool) -> Result<bool> {
    if value.is_null() {
        return Ok(false);
    }
    match (anthropic, value.as_str()) {
        (false, Some("stop" | "tool_calls"))
        | (true, Some("end_turn" | "tool_use" | "stop_sequence")) => Ok(true),
        (_, Some("length" | "max_tokens" | "model_context_window_exceeded")) => {
            bail!("模型输出达到长度限制，回复被截断，未执行本批工具。")
        }
        (_, Some("content_filter" | "refusal")) => bail!("模型拒绝或过滤了本次回复。"),
        _ => bail!("模型未正常结束输出，未执行本批工具。"),
    }
}

pub(super) fn chat_calls(message: &Value) -> Result<Option<&Vec<Value>>> {
    match &message["tool_calls"] {
        Value::Null => Ok(None),
        Value::Array(calls) => Ok(Some(calls)),
        _ => bail!("tool_calls 必须是数组。"),
    }
}

pub(super) fn stream_index(call: &Value, count: usize) -> Result<usize> {
    // A few single-call gateways omit the index. Never alias malformed indices to 0.
    if !call.is_object() {
        bail!("工具调用增量必须是对象。")
    }
    match call.get("index") {
        None if count == 1 => Ok(0),
        index => index
            .and_then(Value::as_u64)
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| anyhow!("工具调用索引无效，已停止整批调用。")),
    }
}

pub(super) fn tool_arguments(raw: &str) -> Result<Value> {
    serde_json::from_str(raw).map_err(|_| anyhow!("工具参数不是有效 JSON，已停止整批调用。"))
}

pub(super) fn checked_calls(
    calls: impl Iterator<Item = Result<(String, String, Value)>>,
) -> Result<Vec<ToolCall>> {
    let mut ids = HashSet::new();
    calls.map(|call| {
        let (id, name, arguments) = call?;
        let id = if id.is_empty() { new_id("call") } else { id };
        if id.trim().is_empty() || name.trim().is_empty() || !arguments.is_object() || !ids.insert(id.clone()) {
            bail!("工具名、参数对象或调用 ID 无效，已停止整批调用。")
        }
        Ok(ToolCall { id, name, arguments })
    }).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stream_indices_do_not_silently_merge_calls() {
        assert_eq!(stream_index(&json!({}), 1).unwrap(), 0);
        assert_eq!(stream_index(&json!({"index":2}), 3).unwrap(), 2);
        assert!(stream_index(&json!({}), 2).is_err());
        for value in [json!(null), json!(-1), json!("0"), json!(1.5)] {
            assert!(stream_index(&json!({"index":value}), 1).is_err());
        }
    }

    #[test]
    fn completion_markers_are_protocol_specific() {
        assert!(!stop_reason(&Value::Null, false).unwrap());
        for (anthropic, ok, bad) in [
            (false, "tool_calls", "length"),
            (true, "tool_use", "max_tokens"),
            (true, "end_turn", "pause_turn"),
            (false, "stop", "content_filter"),
        ] {
            assert!(stop_reason(&json!(ok), anthropic).unwrap());
            assert!(stop_reason(&json!(bad), anthropic).is_err());
            assert!(stop_reason(&json!(ok), !anthropic).is_err());
        }
    }

    #[test]
    fn one_invalid_call_rejects_the_batch() {
        let batch = |id: &str, name: &str, raw: &str| {
            checked_calls([
                Ok(("a".into(), "read_file".into(), json!({"path":"file"}))),
                tool_arguments(raw).map(|v| (id.into(), name.into(), v)),
            ].into_iter())
        };
        for bad in ["", "{", "not-json", "null", "[]", "true"] {
            assert!(batch("b", "tool", bad).is_err());
        }
        assert!(batch("a", "tool", "{}").is_err());
        assert!(batch("b", " ", "{}").is_err());
        assert_eq!(batch("b", "tool", "{}").unwrap().len(), 2);
    }
}

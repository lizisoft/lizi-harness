//! Tools for one isolated, in-memory document revision. The caller decides whether
//! to deliver the checked candidate; tool calls never publish or write a document.
use super::revision_state::RevisionState;
use crate::{Tool, ToolContext, ToolRegistry};
use anyhow::{anyhow, Result};
use async_trait::async_trait;
use lizi_protocol::{ExecutionMode, ToolSpec};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex};

const TOOL_NAMES: [&str; 8] = [
    "doc_read",
    "doc_guard",
    "doc_expect",
    "doc_edit",
    "doc_diff",
    "doc_undo",
    "doc_notice",
    "doc_question",
];

#[derive(Clone)]
pub struct RevisionSession {
    inner: Arc<Mutex<SessionState>>,
}

struct SessionState {
    revision: RevisionState,
    notice: Option<String>,
    stale_notice: bool,
    failed_actions: std::collections::BTreeSet<&'static str>,
    question: Option<String>,
    events: Vec<Value>,
}

impl RevisionSession {
    pub fn new(source: Vec<u8>) -> Result<Self> {
        Ok(Self {
            inner: Arc::new(Mutex::new(SessionState {
                revision: RevisionState::new(source)?,
                notice: None,
                stale_notice: false,
                failed_actions: Default::default(),
                question: None,
                events: Vec::new(),
            })),
        })
    }

    pub fn registry(&self) -> ToolRegistry {
        let mut registry = ToolRegistry::new();
        for name in TOOL_NAMES {
            registry.register(Arc::new(RevisionTool {
                name,
                session: self.clone(),
            }));
        }
        registry
    }

    pub fn validate(&self) -> Value {
        self.inner.lock().unwrap().validate()
    }

    pub fn candidate(&self) -> Option<Vec<u8>> {
        let state = self.inner.lock().unwrap();
        if state.validate()["ok"] != true {
            return None;
        }
        state.revision.candidate().map(|bytes| bytes.to_vec())
    }

    pub fn diff(&self) -> Value {
        self.inner.lock().unwrap().revision.diff()
    }

    pub fn guards(&self) -> Value {
        self.inner.lock().unwrap().revision.guards()
    }

    pub fn notice(&self) -> Option<String> {
        self.inner.lock().unwrap().notice.clone()
    }

    pub fn question(&self) -> Option<String> {
        self.inner.lock().unwrap().question.clone()
    }

    /// A single version-bound snapshot for isolated review. Never included
    /// in the public trace; no prior assistant text is part of this evidence.
    pub fn evidence(&self) -> Value {
        let state = self.inner.lock().unwrap();
        json!({
            "source":state.revision.source_evidence(),
            "diff":state.revision.diff(),
            "guards":state.revision.guards(),
            "notice":state.notice.as_deref(),
            "version":state.revision.version()
        })
    }

    pub fn events(&self) -> Vec<Value> {
        self.inner.lock().unwrap().events.clone()
    }
}

fn failure(version: u64, code: &str, detail: &str) -> Value {
    json!({"ok": false, "code": code, "detail": detail, "version": version})
}

impl SessionState {
    fn validate(&self) -> Value {
        let version = self.revision.version();
        if self.question.is_some() {
            return failure(
                version,
                "clarification_required",
                "A clarification question is pending.",
            );
        }
        if let Some(action) = self.failed_actions.first() {
            return failure(
                version,
                "unresolved_action",
                &format!("The last {action} request was invalid. Correct it before delivery."),
            );
        }
        if self.stale_notice {
            return failure(
                version,
                "stale_notice",
                "The candidate changed since the notice. Rewrite the draft with doc_notice.",
            );
        }
        let mut result = self.revision.validate();
        result["version"] = json!(version);
        result
    }

    fn invoke(&mut self, name: &str, args: &Value, spec: &ToolSpec, mode: ExecutionMode) -> Value {
        let version = self.revision.version();
        if mode != ExecutionMode::Auto {
            return failure(
                version,
                "internal_auto_required",
                "Document revision tools require an isolated Auto context.",
            );
        }
        if let Some(detail) = check_arguments(&spec.input_schema, args) {
            if matches!(name, "doc_edit" | "doc_guard" | "doc_expect") {
                return self.revision.reject_arguments(name, args, &detail);
            }
            if let Some(action) = ["doc_notice", "doc_question", "doc_undo"]
                .into_iter()
                .find(|a| *a == name)
            {
                self.failed_actions.insert(action);
            }
            return failure(version, "invalid_arguments", &detail);
        }
        if self.question.is_some() && !matches!(name, "doc_read" | "doc_diff" | "doc_question") {
            return failure(
                version,
                "clarification_required",
                "A clarification question is pending.",
            );
        }
        match name {
            "doc_notice" | "doc_question" => {
                let text = args["text"].as_str().unwrap();
                if text.trim().is_empty() || text.len() > 16 * 1024 {
                    self.failed_actions.insert(if name == "doc_notice" {
                        "doc_notice"
                    } else {
                        "doc_question"
                    });
                    return failure(
                        version,
                        "invalid_arguments",
                        "Provide non-empty text up to 16 KiB.",
                    );
                }
                self.failed_actions.remove(name);
                if name == "doc_question" {
                    self.question = Some(text.to_owned());
                    self.notice = None;
                    self.stale_notice = false;
                } else {
                    self.notice = Some(text.to_owned());
                    self.stale_notice = false;
                }
                json!({"ok": true, "version": version})
            }
            _ => {
                let result = self.revision.invoke(name, args);
                if name == "doc_undo" && result["ok"] == true {
                    self.failed_actions.remove(name);
                }
                if self.revision.version() != version && self.notice.take().is_some() {
                    self.stale_notice = true;
                }
                result
            }
        }
    }

    fn record(&mut self, name: &str, result: &Value) {
        // Only an explicit diff contains an intermediate verification. A read
        // before any edits is successful, not a failed delivery attempt.
        let checks = &result["checks"];
        self.events.push(json!({
            "tool_name": name,
            "ok": result["ok"] == true,
            "code": result["code"].as_str(),
            "version": self.revision.version(),
            "check_failed": checks["ok"] == false,
            "check_code": checks["code"].as_str(),
            "check_issue_count": checks["issue_count"].as_u64().unwrap_or_else(|| checks["issues"].as_array().map_or(0, Vec::len) as u64),
        }));
    }
}

struct RevisionTool {
    name: &'static str,
    session: RevisionSession,
}

#[async_trait]
impl Tool for RevisionTool {
    fn spec(&self) -> ToolSpec {
        tool_spec(self.name)
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<String> {
        let mut state = self.session.inner.lock().unwrap();
        let mut result = compact_model_result(
            self.name,
            state.invoke(self.name, &args, &self.spec(), ctx.execution_mode),
        );
        let mut output = result.to_string();
        // ACI must not offload document data into the caller's artifact store.
        // Read/diff can be retried with a narrow page; mutations may already have succeeded.
        if output.len().saturating_add(12) > ctx.max_inline_bytes {
            let version = state.revision.version();
            result = if result["ok"] == true && !matches!(self.name, "doc_read" | "doc_diff") {
                json!({"ok": true, "version": version, "detail": "Applied. Inspect with a paged doc_read or doc_diff."})
            } else if result["ok"] == true {
                failure(
                    version,
                    "output_too_large",
                    "Use a smaller limit or narrower query/IDs.",
                )
            } else {
                failure(
                    version,
                    result["code"].as_str().unwrap_or("tool_error"),
                    "Tool failed. Output exceeded the inline budget.",
                )
            };
            output = result.to_string();
        }
        state.record(self.name, &result);
        if result["ok"] == true {
            Ok(output)
        } else {
            Err(anyhow!(output))
        }
    }
}

/// The model-facing projection keeps ordered source IDs and text while the
/// revision state retains its complete evidence and delivery report.
fn compact_model_result(name: &str, mut result: Value) -> Value {
    if result["ok"] != true {
        return result;
    }
    match name {
        "doc_read" => {
            if let Some(rows) = result["blocks"].as_array_mut() {
                for row in rows {
                    let Some(metadata) = row.as_object_mut() else {
                        continue;
                    };
                    let id = metadata.remove("id").unwrap();
                    let text = metadata.remove("text").unwrap();
                    metadata.remove("original");
                    if metadata.get("current") == Some(&text) {
                        metadata.remove("current");
                    }
                    // A shared excerpt and identical byte ranges need only
                    // one text and one set of cursor information.
                    if metadata.get("current_truncated") == metadata.get("text_truncated")
                        && metadata.get("current_bytes") == metadata.get("text_bytes")
                        && metadata.get("current_offset") == metadata.get("text_offset")
                    {
                        for key in ["current_truncated", "current_bytes", "current_offset"] {
                            metadata.remove(key);
                        }
                    }
                    if metadata.get("editable").is_some_and(|value| value == true) {
                        metadata.remove("editable");
                    }
                    if metadata.get("span").and_then(Value::as_u64) == Some(1) {
                        metadata.remove("span");
                    }
                    // The stable ID encodes the paragraph or table coordinates.
                    for key in ["paragraph", "table", "row", "column", "cell_paragraph"] {
                        metadata.remove(key);
                    }
                    let mut compact = vec![id, text];
                    if !metadata.is_empty() {
                        compact.push(Value::Object(std::mem::take(metadata)));
                    }
                    *row = Value::Array(compact);
                }
            }
        }
        "doc_edit" => {
            if let Some(receipt) = result.as_object_mut() {
                // The version and ID locate the verified edit. Full before/after
                // evidence remains available through doc_read and doc_diff.
                receipt.remove("before");
                receipt.remove("after");
            }
        }
        "doc_guard" | "doc_expect" => {
            if let Some(receipt) = result.as_object_mut() {
                receipt.remove("whole");
                if receipt.get("problem").is_some_and(Value::is_null) {
                    receipt.remove("problem");
                }
            }
        }
        "doc_diff" => {
            for section in ["diff", "guards", "expectations"] {
                if let Some(rows) = result[section].as_array_mut() {
                    for row in rows.iter_mut().filter_map(Value::as_object_mut) {
                        row.remove("paragraph");
                        if row.get("truncated").is_some_and(|value| value == false) {
                            row.remove("truncated");
                        }
                        for key in ["contains", "absent"] {
                            if row.get(key).is_some_and(Value::is_null) {
                                row.remove(key);
                            }
                        }
                    }
                }
            }
        }
        _ => {}
    }
    result
}

fn tool_spec(name: &str) -> ToolSpec {
    let (description, properties, required) = match name {
        "doc_read" => (
            "Read by IDs, literal query or page (offset 0). Ordered blocks: [id, original text, optional metadata]. pN=paragraph, t1r2c3p1=table/row/column/cell paragraph. current omitted for identical excerpt, current_* defaults to text_*. editable=true and column span=1 by default. Page with next_offset. Continue long block with ids:[id],start_byte:next_start_byte.",
            json!({"ids": {"type": "array", "items": {"type": "string"}}, "query": {"type": "string"}, "start_byte":{"type":"integer","minimum":0}, "offset": {"type": "integer", "minimum": 0}, "limit": {"type": "integer", "minimum": 1}}),
            json!([]),
        ),
        "doc_guard" => (
            "Protect unique original quote in the block, or whole block if omitted. satisfied=false reports a conflict.",
            json!({"id": {"type": "string"}, "quote": {"type": "string"}}),
            json!(["id"]),
        ),
        "doc_expect" => (
            "Require contains and/or absent text in final block. Omit both to require change. satisfied=false means pending.",
            json!({"id": {"type": "string"}, "contains": {"type": "string"}, "absent": {"type": "string"}}),
            json!(["id"]),
        ),
        "doc_edit" => (
            "Replace exact original old with new. Omit old for whole block or fill empty block (all=false). Reuse id + old to correct prior edit. all=true replaces all matches in this block. Read/diff shows verified changes.",
            json!({"id": {"type": "string"}, "old": {"type": "string"}, "new": {"type": "string"}, "all": {"type": "boolean"}}),
            json!(["id", "new"]),
        ),
        "doc_diff" => (
            "Inspect actual before/after, checks, guards and expectations. Page changes with offset and limit. Use doc_read for long previews.",
            json!({"offset": {"type": "integer", "minimum": 0}, "limit": {"type": "integer", "minimum": 1}}),
            json!([]),
        ),
        "doc_undo" => (
            "Undo last edit or discard latest rejected attempt.",
            json!({}),
            json!([]),
        ),
        "doc_notice" => (
            "Save a draft notice for review. Candidate changes invalidate it.",
            json!({"text": {"type": "string"}}),
            json!(["text"]),
        ),
        "doc_question" => (
            "Ask the user to resolve ambiguity. A pending question prevents delivery.",
            json!({"text": {"type": "string"}}),
            json!(["text"]),
        ),
        _ => unreachable!("unknown revision tool"),
    };
    ToolSpec {
        name: name.to_owned(),
        description: description.into(),
        input_schema: json!({"type": "object", "properties": properties, "required": required, "additionalProperties": false}),
    }
}

fn check_arguments(schema: &Value, args: &Value) -> Option<String> {
    let Some(arguments) = args.as_object() else {
        return Some("Arguments must be an object.".into());
    };
    for name in schema["required"].as_array().unwrap() {
        let name = name.as_str().unwrap();
        if !arguments.contains_key(name) {
            return Some(format!("Missing required argument '{name}'."));
        }
    }
    let properties = schema["properties"].as_object().unwrap();
    for (name, value) in arguments {
        let Some(property) = properties.get(name) else {
            return Some("Unexpected argument. Use the documented tool parameters.".into());
        };
        let expected = property["type"].as_str().unwrap();
        let valid = match expected {
            "string" => value.is_string(),
            "boolean" => value.is_boolean(),
            "integer" => value
                .as_u64()
                .is_some_and(|number| number >= property["minimum"].as_u64().unwrap_or(0)),
            "array" => value
                .as_array()
                .is_some_and(|items| items.iter().all(Value::is_string)),
            _ => unreachable!("unknown revision parameter type"),
        };
        if !valid {
            return Some(format!("Invalid value for '{name}': expected {expected}."));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session() -> RevisionSession {
        let source =
            super::super::word::create(&json!({"blocks": ["Original content.", "Keep this."]}))
                .unwrap()
                .finish()
                .unwrap();
        RevisionSession::new(source).unwrap()
    }

    fn invoke(session: &RevisionSession, name: &str, args: Value) -> Value {
        let mut state = session.inner.lock().unwrap();
        let result = state.invoke(name, &args, &tool_spec(name), ExecutionMode::Auto);
        state.record(name, &result);
        result
    }

    #[test]
    fn registry_only_contains_revision_tools() {
        let registry = session().registry();
        let actual = registry
            .specs()
            .into_iter()
            .map(|spec| spec.name)
            .collect::<Vec<_>>();
        let mut expected = TOOL_NAMES.to_vec();
        expected.sort_unstable();
        assert_eq!(actual, expected);
    }

    #[test]
    fn model_read_keeps_ordered_ids_empty_cells_and_edits() -> Result<()> {
        let source = super::super::word::create(&json!({"blocks":[
            "Before",
            {"type":"table","rows":[["", "Other"]]},
            "After"
        ]}))?
        .finish()?;
        let s = RevisionSession::new(source)?;
        let page = compact_model_result("doc_read", invoke(&s, "doc_read", json!({"limit":2})));
        assert_eq!(page["blocks"], json!([["p1", "Before"], ["t1r1c1p1", ""]]));
        assert_eq!(page["next_offset"], 2);
        assert_eq!(page["total"], 4);
        let result = invoke(&s, "doc_edit", json!({"id":"t1r1c1p1", "new":"Filled"}));
        assert_eq!(result["ok"], true, "{result}");
        let read = compact_model_result(
            "doc_read",
            invoke(&s, "doc_read", json!({"ids":["t1r1c1p1"]})),
        );
        assert_eq!(
            read["blocks"],
            json!([["t1r1c1p1", "", {"current":"Filled"}]])
        );
        Ok(())
    }

    #[test]
    fn compact_read_preserves_noneditable_layout_and_distinct_ranges() {
        let result = compact_model_result(
            "doc_read",
            json!({
                "ok":true,"version":1,"blocks":[{
                    "id":"t1r1c1p1","paragraph":4,"table":1,"row":1,"column":1,"span":2,
                    "cell_paragraph":1,"text":"original","original":"original","current":"candidate",
                    "editable":false,"reason":"Merged cell","fixed_row_height":true,
                    "text_truncated":true,"text_offset":6,"text_bytes":30,
                    "current_truncated":true,"current_offset":7,"current_bytes":31,"next_start_byte":14
                }]
            }),
        );
        let row = &result["blocks"][0];
        assert_eq!(row[0], "t1r1c1p1");
        assert_eq!(row[1], "original");
        assert_eq!(
            row[2],
            json!({
                "span":2,"editable":false,"reason":"Merged cell","fixed_row_height":true,
                "current":"candidate","text_truncated":true,"text_offset":6,"text_bytes":30,
                "current_truncated":true,"current_offset":7,"current_bytes":31,"next_start_byte":14
            })
        );
    }

    #[test]
    fn model_read_can_continue_long_original_and_candidate() -> Result<()> {
        let text = format!("{}end", "\u{8d44}\u{6599}".repeat(1550));
        let source = super::super::word::create(&json!({"blocks":[text]}))?.finish()?;
        let s = RevisionSession::new(source)?;
        assert_eq!(
            invoke(&s, "doc_edit", json!({"id":"p1","old":"end","new":"fin"}))["ok"],
            true
        );
        let mut cursor = 0;
        let mut original = String::new();
        let mut candidate = String::new();
        loop {
            let page = compact_model_result(
                "doc_read",
                invoke(&s, "doc_read", json!({"ids":["p1"], "start_byte":cursor})),
            );
            let row = &page["blocks"][0];
            let excerpt = row[1].as_str().unwrap();
            original.push_str(excerpt);
            candidate.push_str(row[2]["current"].as_str().unwrap_or(excerpt));
            assert_eq!(row[2]["text_offset"], cursor);
            assert_eq!(row[2]["text_bytes"], text.len());
            assert!(row[2].get("current_offset").is_none());
            let Some(next) = row[2]["next_start_byte"].as_u64() else {
                break;
            };
            assert!(next > cursor);
            cursor = next;
        }
        assert_eq!(original, text);
        assert_eq!(candidate, text.replace("end", "fin"));
        Ok(())
    }

    #[test]
    fn compact_mutation_receipts_keep_failures_and_full_diff_evidence() {
        let s = session();
        let guard = compact_model_result("doc_guard", invoke(&s, "doc_guard", json!({"id":"p2"})));
        assert_eq!(
            guard,
            json!({"ok":true,"version":0,"id":"p2","satisfied":true})
        );
        let expect = compact_model_result(
            "doc_expect",
            invoke(&s, "doc_expect", json!({"id":"p1","contains":"Revised"})),
        );
        assert_eq!(expect["satisfied"], false);
        assert_eq!(expect["problem"]["actual"], "Original content.");
        let args = json!({"id":"p1","old":"Original","new":"Revised"});
        let edit = compact_model_result("doc_edit", invoke(&s, "doc_edit", args.clone()));
        assert_eq!(edit, json!({"ok":true,"version":1,"id":"p1"}));
        let repeated = compact_model_result("doc_edit", invoke(&s, "doc_edit", args));
        assert_eq!(repeated["unchanged"], true);
        let diff = compact_model_result("doc_diff", invoke(&s, "doc_diff", json!({})));
        assert_eq!(diff["checks"]["ok"], true);
        assert_eq!(
            diff["diff"],
            json!([{"id":"p1","before":"Original content.","after":"Revised content."}])
        );
        assert_eq!(
            diff["guards"],
            json!([{"id":"p2","whole":true,"quote":"Keep this."}])
        );
        assert_eq!(
            diff["expectations"],
            json!([{"id":"p1","contains":"Revised"}])
        );
        assert_eq!(s.diff()[0]["paragraph"], 1);
        assert_eq!(s.guards()[0]["paragraph"], 2);
        let failure = invoke(
            &s,
            "doc_edit",
            json!({"id":"p2","old":"Keep","new":"Change"}),
        );
        assert_eq!(failure["code"], "guard_conflict");
        assert_eq!(compact_model_result("doc_edit", failure.clone()), failure);
    }

    #[test]
    fn candidate_changes_invalidate_notice_and_clones_share_state() {
        let session = session();
        let shared = session.clone();
        assert_eq!(
            invoke(&shared, "doc_notice", json!({"text": "Draft notice"}))["ok"],
            true
        );
        assert_eq!(session.notice().as_deref(), Some("Draft notice"));
        assert_eq!(
            invoke(
                &session,
                "doc_edit",
                json!({"id": "p1", "old": "Original", "new": "Revised"})
            )["ok"],
            true
        );
        assert_eq!(shared.validate()["code"], "stale_notice");
        assert!(shared.notice().is_none());
        assert!(shared.candidate().is_none());
        assert_eq!(
            invoke(&session, "doc_notice", json!({"text": "Revised draft"}))["ok"],
            true
        );
        assert_eq!(shared.notice().as_deref(), Some("Revised draft"));
        assert_eq!(shared.validate()["ok"], true);
        assert!(shared.candidate().is_some());
        let events = shared
            .events()
            .into_iter()
            .map(|event| event.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!events.contains("Original"));
        assert!(!events.contains("Revised"));
        assert!(!events.contains("Draft notice"));
    }

    #[test]
    fn clarification_prevents_delivery_and_notice() {
        let session = session();
        assert_eq!(
            invoke(
                &session,
                "doc_edit",
                json!({"id": "p1", "old": "Original", "new": "Revised"})
            )["ok"],
            true
        );
        assert_eq!(
            invoke(&session, "doc_notice", json!({"text": "Draft notice"}))["ok"],
            true
        );
        assert_eq!(
            invoke(
                &session,
                "doc_question",
                json!({"text": "Which document is intended?"})
            )["ok"],
            true
        );
        assert!(session.notice().is_none());
        assert!(session.candidate().is_none());
        assert_eq!(
            session.question().as_deref(),
            Some("Which document is intended?")
        );
        assert_eq!(session.validate()["code"], "clarification_required");
        assert_eq!(
            invoke(&session, "doc_notice", json!({"text": "New draft"}))["ok"],
            false
        );
        assert!(session.notice().is_none());
        assert!(!session
            .events()
            .iter()
            .any(|event| event.to_string().contains("Which document")));
    }

    #[test]
    fn invalid_second_write_cannot_release_a_partial_revision() {
        let s = session();
        assert_eq!(
            invoke(&s, "doc_edit", json!({"id":"p1","new":"Revised."}))["ok"],
            true
        );
        assert_eq!(
            invoke(&s, "doc_edit", json!({"id":"p2","new":5}))["ok"],
            false
        );
        assert!(s.candidate().is_none());
        assert_eq!(
            invoke(&s, "doc_edit", json!({"id":"p2","new":"Corrected."}))["ok"],
            true
        );
        assert!(s.candidate().is_some(), "{}", s.validate());
        let snapshot = s.evidence();
        assert_eq!(snapshot["diff"].as_array().unwrap().len(), 2);
        assert_eq!(snapshot["source"][1]["text"], "Keep this.");
        assert_eq!(invoke(&s, "doc_notice", json!({"text":""}))["ok"], false);
        assert!(s.candidate().is_none());
        assert_eq!(
            invoke(&s, "doc_notice", json!({"text":"Revision draft"}))["ok"],
            true
        );
        assert!(s.candidate().is_some());
    }

    #[test]
    fn malformed_arguments_and_non_auto_calls_do_not_mutate() {
        let session = session();
        assert_eq!(
            invoke(&session, "doc_edit", json!({"id": "p1", "new": true}))["code"],
            "invalid_arguments"
        );
        let args = json!({"id": "p1", "new": "Revised"});
        let mut state = session.inner.lock().unwrap();
        let result = state.invoke(
            "doc_edit",
            &args,
            &tool_spec("doc_edit"),
            ExecutionMode::Plan,
        );
        assert_eq!(result["code"], "internal_auto_required");
        assert!(state.revision.candidate().is_none());
    }
}

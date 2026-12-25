use crate::groups::matched_group;
use lizi_protocol::Message;
use std::cmp::Reverse;
use std::collections::HashMap;

#[derive(Debug, Clone)]
pub(super) struct ReceiptInfo {
    pub ok: bool,
    pub artifact_id: Option<String>,
}

#[derive(Debug, Clone)]
struct Receipt {
    position: usize,
    call_id: String,
    tool_name: String,
    info: ReceiptInfo,
    /// The archive contains the original invocation and inline receipt together.
    group_artifact: Option<String>,
}

impl Receipt {
    fn priority(&self) -> bool {
        !self.info.ok
            || !matches!(
                self.tool_name.as_str(),
                "read_file"
                    | "read_artifact"
                    | "search_files"
                    | "git_status_diff"
                    | "web_search"
                    | "web_fetch"
                    | "bg_logs"
                    | "project_index"
                    | "symbol_search"
                    | "symbol_definition"
                    | "symbol_references"
                    | "symbol_calls"
                    | "symbol_impact"
                    | "office_read"
                    | "office_search"
                    | "extension_catalog"
                    | "extension_use"
            )
    }

    fn source(&self) -> Option<&str> {
        self.group_artifact
            .as_deref()
            .or(self.info.artifact_id.as_deref())
    }
}

/// A bounded, turn-local index of real receipts that have left the rolling
/// prompt. It deliberately holds no commands, paths, arguments or result bodies.
#[derive(Debug, Clone, Default)]
pub(super) struct ReceiptLedger {
    receipts: Vec<Receipt>,
    total: usize,
}

impl ReceiptLedger {
    pub fn record_group(
        &mut self,
        group: &[Message],
        position: usize,
        metadata: &HashMap<usize, ReceiptInfo>,
        group_artifact: Option<&str>,
    ) {
        if group[0].tool_calls.is_empty() {
            return;
        }
        let Some((matched, _)) = matched_group(group) else {
            return;
        };
        for (index, result) in matched.into_iter().skip(1) {
            let absolute = position + index;
            let (Some(info), Some(call_id), Some(tool_name)) = (
                metadata.get(&absolute),
                result.tool_call_id.as_deref(),
                result.tool_name.as_deref(),
            ) else {
                continue;
            };
            // Task plans already have their own current-state representation.
            // Keep identifiers bounded without manufacturing shortened references.
            if tool_name == "update_task_plan" || call_id.len() > 128 || tool_name.len() > 128 {
                continue;
            }
            let info = ReceiptInfo {
                ok: info.ok,
                artifact_id: info.artifact_id.clone().filter(|id| valid_artifact(id)),
            };
            self.receipts.push(Receipt {
                position: absolute,
                call_id: call_id.into(),
                tool_name: tool_name.into(),
                info,
                group_artifact: group_artifact.map(str::to_owned),
            });
            self.total = self.total.saturating_add(1);
        }

        // Preserve earlier consequential operations even following a long run of
        // successful reads. Among equally important results prefer recent ones.
        self.receipts
            .sort_by_key(|receipt| (Reverse(receipt.priority()), Reverse(receipt.position)));
        self.receipts.truncate(64);
    }

    pub fn render(&self, max_context_tokens: usize) -> Option<String> {
        const OPEN: &str = "<lizi_working_set>\n## Current task: compacted tool receipts\nHistorical ToolCallCompleted records (higher position is newer). An ok receipt confirms tool success only. Use current user instructions and later evidence; inspect original operations with read_artifact(artifact_id=...) when needed.\n";
        const CLOSE: &str =
            "Earlier receipts may be omitted from this bounded index.\n</lizi_working_set>";
        let limit = (max_context_tokens / 8).saturating_mul(3).min(4200);
        let mut remaining = limit.saturating_sub(OPEN.chars().count() + CLOSE.chars().count());
        let mut groups: Vec<(Option<&str>, String)> = Vec::new();
        let mut selected = 0;
        for receipt in &self.receipts {
            let source = receipt.source();
            let existing_group = groups.iter().position(|(id, _)| *id == source);
            let mut data = serde_json::json!({
                "call_id": receipt.call_id,
                "tool": receipt.tool_name,
                "ok": receipt.info.ok,
                "position": receipt.position,
            });
            if receipt.info.artifact_id.as_deref() != source {
                if let Some(id) = &receipt.info.artifact_id {
                    data["output_artifact_id"] = serde_json::json!(id);
                }
            }
            let encoded = data
                .to_string()
                .replace('<', "\\u003c")
                .replace('>', "\\u003e");
            let line = format!("{encoded}\n");
            let heading = match source {
                Some(id) => format!("Source artifact_id={id}\n"),
                None => "Source trace (call_id)\n".to_string(),
            };
            let needed = line.chars().count()
                + if existing_group.is_none() {
                    heading.chars().count()
                } else {
                    0
                };
            if needed > remaining {
                continue;
            }
            remaining -= needed;
            selected += 1;
            if let Some(index) = existing_group {
                groups[index].1.push_str(&line);
            } else {
                groups.push((source, format!("{heading}{line}")));
            }
        }
        if selected == 0 {
            return None;
        }
        let mut text = OPEN.to_string();
        for (_, group) in groups {
            text.push_str(&group);
        }
        if selected < self.total {
            text.push_str(CLOSE);
        } else {
            text.push_str("</lizi_working_set>");
        }
        Some(text)
    }
}

fn valid_artifact(id: &str) -> bool {
    id.strip_prefix("art_")
        .is_some_and(|tail| tail.len() == 12 && tail.bytes().all(|b| b.is_ascii_hexdigit()))
}

/// This exact first line is emitted by the runtime and persisted with the
/// compaction event. Do not extract arbitrary references from model prose.
pub(super) fn compaction_artifact(summary: &str) -> Option<&str> {
    let id = summary
        .lines()
        .next()?
        .strip_prefix("[Original tool group: artifact_id=")?
        .strip_suffix(']')?;
    valid_artifact(id).then_some(id)
}

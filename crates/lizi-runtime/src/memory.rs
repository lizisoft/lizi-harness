use super::*;

impl LiziRuntime {
    /// Built-in virtual tool `save_memory`: persist to EventStore, append a dynamic reminder,
    /// and emit `EventKind::MemorySaved`.
    pub(super) fn execute_save_memory(&mut self, call: &ToolCall) -> Result<ToolResult> {
        let start = Instant::now();
        let content = call.arguments["content"]
            .as_str()
            .unwrap_or("")
            .trim()
            .to_string();
        if content.is_empty() {
            let msg = "Tool error: missing non-empty 'content' string for save_memory.".to_string();
            return Ok(ToolResult {
                call_id: call.id.clone(),
                tool_name: call.name.clone(),
                ok: false,
                total_bytes: msg.len(),
                content: msg,
                truncated: false,
                artifact_id: None,
                duration_ms: start.elapsed().as_millis() as u64,
            });
        }

        let scope = match call.arguments["scope"].as_str().map(str::trim) {
            Some("global") => "global",
            _ => "project",
        };
        let category = call.arguments["category"]
            .as_str()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("fact");
        let tags: Vec<String> = call.arguments["tags"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(|s| s.trim().to_string()))
                    .filter(|s| !s.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        match self.store.add_memory(scope, category, &content, tags) {
            Ok(entry) => {
                self.context.append_dynamic_memory(&format!(
                    "[{}/{}] {}",
                    entry.scope, entry.category, entry.content
                ));
                self.emit(EventKind::MemorySaved {
                    entry_id: entry.id.clone(),
                    scope: entry.scope.clone(),
                    content: entry.content.clone(),
                })?;
                let confirmation = format!(
                    "Saved memory '{}' ([{}/{}]): {}",
                    entry.id, entry.scope, entry.category, entry.content
                );
                Ok(ToolResult {
                    call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    ok: true,
                    total_bytes: confirmation.len(),
                    content: confirmation,
                    truncated: false,
                    artifact_id: None,
                    duration_ms: start.elapsed().as_millis() as u64,
                })
            }
            Err(e) => {
                let msg = format!("Failed to save memory: {}", e);
                Ok(ToolResult {
                    call_id: call.id.clone(),
                    tool_name: call.name.clone(),
                    ok: false,
                    total_bytes: msg.len(),
                    content: msg,
                    truncated: false,
                    artifact_id: None,
                    duration_ms: start.elapsed().as_millis() as u64,
                })
            }
        }
    }

    /// Built-in virtual tool `recall_memory`: search EventStore persistent memories.
    pub(super) fn execute_recall_memory(&self, call: &ToolCall) -> ToolResult {
        let start = Instant::now();
        let query = call.arguments["query"].as_str().unwrap_or("");
        let matches = self.store.search_memories(query);
        let content = if matches.is_empty() {
            format!("No matching memories found for query '{}'.", query)
        } else {
            let lines: Vec<String> = matches
                .iter()
                .map(|m| {
                    let tags_suffix = if m.tags.is_empty() {
                        String::new()
                    } else {
                        format!(" (tags: {})", m.tags.join(", "))
                    };
                    format!(
                        "- [{}] [{}/{}] {}{}",
                        m.id, m.scope, m.category, m.content, tags_suffix
                    )
                })
                .collect();
            format!(
                "Found {} matching memor{}:\n{}",
                matches.len(),
                if matches.len() == 1 { "y" } else { "ies" },
                lines.join("\n")
            )
        };
        ToolResult {
            call_id: call.id.clone(),
            tool_name: call.name.clone(),
            ok: true,
            total_bytes: content.len(),
            content,
            truncated: false,
            artifact_id: None,
            duration_ms: start.elapsed().as_millis() as u64,
        }
    }
}

use super::*;
use lizi_protocol::MemoryEntry;
use lizi_store::{memory_is_usable, rank_memories};

/// Legacy control for paired comparisons. Adaptive mode allocates a fraction of
/// remaining prompt space, independent of the number of stored records.
const BASIC_RECALL_LIMIT: usize = 12;
fn select_in_budget(entries: &mut Vec<MemoryEntry>, window: usize, query: &str, adaptive: bool) {
    if !adaptive {
        entries.truncate(BASIC_RECALL_LIMIT);
        return;
    }
    let remaining = window.saturating_sub(lizi_context::ContextCompiler::estimate_tokens(query));
    let mut room = (remaining / 20).clamp(96, 24_000);
    entries.retain(|entry| {
        let excerpt = entry.content.chars().take(1100).collect::<String>();
        let cost = 48
            + lizi_context::ContextCompiler::estimate_tokens(&excerpt)
            + entry.tags.iter().map(|s| s.len()).sum::<usize>();
        if cost > room {
            return false;
        }
        room -= cost;
        true
    });
}
const SEARCH_LIMIT: usize = 24;

#[cfg(test)]
#[test]
fn adaptive_recall_accounts_for_window_and_existing_prompt() {
    let record: MemoryEntry = serde_json::from_value(json!({
        "id":"seen","category":"fact","scope":"project","content":"sample observation",
        "created_at":"2026-01-01T00:00:00Z","updated_at":"2026-01-01T00:00:00Z"
    }))
    .unwrap();
    let mut large = vec![record; 48];
    let mut crowded = large.clone();
    let mut basic = large.clone();
    select_in_budget(&mut large, 128_000, "sample", true);
    select_in_budget(&mut crowded, 4_000, &"big".repeat(3000), true);
    select_in_budget(&mut basic, 128_000, "sample", false);
    assert_eq!(basic.len(), 12);
    assert!(large.len() > basic.len() && crowded.len() < basic.len());
}

impl LiziRuntime {
    /// Web sessions receive the personal store separately from the current
    /// workspace. Project memories never need to cross workspace boundaries.
    pub fn set_personal_store(&mut self, store: EventStore) {
        self.personal_store = Some(store);
    }

    pub fn set_general_memory_mode(&mut self) {
        self.general_memory_mode = true;
    }

    fn visible_memories(&self) -> Vec<MemoryEntry> {
        if !self.memory_enabled {
            return Vec::new();
        }
        let mut entries = self.store.load_memories();
        if !self.general_memory_mode && !self.isolated_worker {
            if let Ok(skills) = self.store.active_evolved_skills() {
                entries.extend(skills);
            }
        }
        if let Some(personal) = &self.personal_store {
            entries.extend(
                personal
                    .load_memories()
                    .into_iter()
                    .filter(|entry| entry.scope == "global"),
            );
        }
        let mut ids = HashSet::new();
        entries.retain(|entry| ids.insert(entry.id.clone()));
        entries
    }

    /// Search the complete store for the current prompt. Stable personal
    /// response preferences are additionally carried across turns.
    pub(super) fn refresh_knowledge(&mut self, prompt: &str) {
        self.recalled_evolution_ids.clear();
        if self.isolated_worker || !self.memory_enabled {
            self.context.set_recalled_memories(&[]);
            return;
        }
        let entries = self.visible_memories();
        let mut selected = if self.autonomy.adaptive() && !self.general_memory_mode {
            self.store
                .rank_memories_with_skill_evidence(&entries, prompt)
        } else {
            rank_memories(&entries, prompt)
        };
        select_in_budget(
            &mut selected,
            self.budget.max_context_tokens,
            prompt,
            self.autonomy.adaptive(),
        );
        let mut applied = selected
            .iter()
            .map(|entry| entry.id.clone())
            .collect::<HashSet<_>>();
        let mut preferences = entries
            .into_iter()
            .filter(|entry| entry.category == "preference" && memory_is_usable(entry))
            .collect::<Vec<_>>();
        preferences.sort_by_key(|entry| std::cmp::Reverse(entry.updated_at));
        selected.extend(
            preferences
                .into_iter()
                .filter(|entry| applied.insert(entry.id.clone()))
                .take(5),
        );
        self.recalled_evolution_ids = selected
            .iter()
            .filter(|entry| entry.source == "reviewed_skill_revision")
            .map(|entry| entry.id.clone())
            .collect();
        self.context.set_recalled_memories(&selected);
    }

    /// The immutable trace supplies the source, outcome and verification.
    /// Auto-derived drafts never become active until reviewed in settings.
    pub(super) fn record_experience_draft(&self) {
        if self.depth > 0 || self.isolated_worker || !self.memory_enabled {
            return;
        }
        let scope = if self.general_memory_mode {
            "global"
        } else {
            "project"
        };
        let _ = self
            .store
            .derive_knowledge(&self.session_id, None, "experience", scope);
        if !self.general_memory_mode {
            let _ = self
                .store
                .record_skill_evolution(&self.session_id, &self.recalled_evolution_ids);
        }
    }

    fn latest_memory_source(&self) -> Option<(TraceEvent, bool)> {
        let events = self.store.load_events(&self.session_id).ok()?;
        let mut used_external_source = false;
        for event in events.into_iter().rev() {
            match &event.kind {
                EventKind::UserMessage { .. } | EventKind::UserSteered { .. } => {
                    return Some((event, used_external_source));
                }
                EventKind::ToolCallCompleted { result } => {
                    if !matches!(
                        result.tool_name.as_str(),
                        "save_memory" | "recall_memory" | "update_task_plan"
                    ) {
                        used_external_source = true;
                    }
                }
                EventKind::TurnCompleted { .. } => break,
                _ => {}
            }
        }
        None
    }

    /// Direct user memory requests preserve the existing workflow. Proposals
    /// originating from tools or model inference require review in settings.
    pub(super) fn execute_save_memory(&mut self, call: &ToolCall) -> Result<ToolResult> {
        let start = Instant::now();
        let response = |ok: bool, content: String| ToolResult {
            call_id: call.id.clone(),
            tool_name: call.name.clone(),
            ok,
            total_bytes: content.len(),
            content,
            truncated: false,
            artifact_id: None,
            duration_ms: start.elapsed().as_millis() as u64,
        };
        if self.depth > 0 || self.isolated_worker || !self.memory_enabled {
            return Ok(response(
                false,
                "Only the main user session can propose memories.".into(),
            ));
        }
        let content = call.arguments["content"].as_str().unwrap_or("").trim();
        if content.is_empty() {
            return Ok(response(
                false,
                "Tool error: missing non-empty 'content' string for save_memory.".into(),
            ));
        }
        let scope =
            if self.general_memory_mode || call.arguments["scope"].as_str() == Some("global") {
                "global"
            } else {
                "project"
            };
        let category = call.arguments["category"]
            .as_str()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .unwrap_or("fact");
        let tags = call.arguments["tags"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|value| value.as_str().map(str::to_owned))
                    .collect()
            })
            .unwrap_or_default();
        let source = self.latest_memory_source();
        let user_requested = source.as_ref().is_some_and(|(event, external)| {
            let text = match &event.kind {
                EventKind::UserMessage {
                    content,
                    attachments,
                } if attachments.is_empty() => content,
                EventKind::UserSteered { content } => content,
                _ => return false,
            };
            // The web upload pipeline appends file text to the user message.
            // Uploaded content may inform a draft, but cannot authorize activation.
            !external && !text.contains("[用户上传的附件]") && explicit_memory_request(text)
        });
        let draft = !user_requested || matches!(category, "experience" | "skill");
        let origin = if draft {
            "assistant_proposal"
        } else {
            "user_chat"
        };
        let store = if scope == "global" {
            self.personal_store.as_ref().unwrap_or(&self.store)
        } else {
            &self.store
        };
        let entry = store.add_memory_record(
            scope,
            category,
            content,
            tags,
            origin,
            Some(&self.session_id),
            source.as_ref().map(|(event, _)| event.event_id.as_str()),
            source.as_ref().map(|(event, _)| event.timestamp),
            draft,
        );
        match entry {
            Ok(entry) if memory_is_usable(&entry) => {
                self.context.append_dynamic_memory(&format!(
                    "[{}/{}] {}", entry.scope, entry.category, entry.content
                ));
                self.emit(EventKind::MemorySaved {
                    entry_id: entry.id.clone(),
                    scope: entry.scope.clone(),
                    content: entry.content.clone(),
                })?;
                Ok(response(true, format!(
                    "Saved memory '{}' ([{}/{}]): {}",
                    entry.id, entry.scope, entry.category, entry.content
                )))
            }
            Ok(entry) => Ok(response(true, format!(
                "Draft or inactive memory '{}' saved. Review and enable it in Memory settings before it will be recalled.",
                entry.id
            ))),
            Err(error) => Ok(response(false, format!("Failed to save memory: {error}"))),
        }
    }

    /// Explicit search uses ranked, scoped, active records. Results are
    /// bounded before reaching the model, with provenance and time retained.
    pub(super) fn execute_recall_memory(&self, call: &ToolCall) -> ToolResult {
        let start = Instant::now();
        let query = call.arguments["query"].as_str().unwrap_or("");
        let matches = if self.isolated_worker || !self.memory_enabled {
            Vec::new()
        } else {
            rank_memories(&self.visible_memories(), query)
        };
        let limit = if self.autonomy.adaptive() {
            (self.budget.max_context_tokens / 2400).clamp(4, 128)
        } else {
            SEARCH_LIMIT
        };
        let content = if matches.is_empty() {
            "No matching active memories.".into()
        } else {
            let lines: Vec<String> = matches
                .iter()
                .take(limit)
                .map(|entry| {
                    let source = if entry.source.is_empty() {
                        "legacy"
                    } else {
                        &entry.source
                    };
                    format!(
                        "- [{}] [{}/{}] source={} time={} {} (tags: {})",
                        entry.id,
                        entry.scope,
                        entry.category,
                        source,
                        entry.source_at.unwrap_or(entry.updated_at),
                        truncate_chars(&entry.content, 650),
                        entry.tags.join(", ")
                    )
                })
                .collect();
            format!(
                "Found {} active memories; showing {}. These are historical references. Apply only relevant, current, authorized knowledge.\n{}",
                matches.len(), lines.len(), lines.join("\n")
            )
        };
        ToolResult {
            call_id: call.id.clone(),
            tool_name: call.name.clone(),
            ok: true,
            total_bytes: content.len(),
            content,
            truncated: matches.len() > limit,
            artifact_id: None,
            duration_ms: start.elapsed().as_millis() as u64,
        }
    }
}

fn explicit_memory_request(text: &str) -> bool {
    let text = text.trim().to_lowercase();
    let negative = [
        "do not remember",
        "don't remember",
        "do not save",
        "don't save",
        "forget",
        "不要记",
        "别记",
        "不用记",
        "忘掉",
        "删除记忆",
    ];
    let positive = [
        "remember",
        "please remember",
        "can you remember",
        "i want you to remember",
        "memorize",
        "save this preference",
        "keep this in mind",
        "from now on",
        "记住",
        "请记住",
        "帮我记住",
        "记下来",
        "请记下来",
        "保存偏好",
        "保存记忆",
        "请保存",
        "帮我保存",
        "以后",
        "今后",
        "从现在起",
    ];
    !negative.iter().any(|phrase| text.contains(phrase))
        && positive.iter().any(|phrase| text.starts_with(phrase))
}

mod groups;
mod repo_map;

pub use repo_map::{RepoMap, MAX_REPO_MAP_TOKENS};

use groups::{boundary_at_or_before, completed_group, turn_groups};
use lizi_protocol::{Message, Role, ToolResult, ToolSpec};
use std::cmp::Reverse;
use std::collections::{hash_map::DefaultHasher, HashMap};
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::Path;

/// Compiled prompt structure explicitly separated to maximize KV Prompt Cache hits.
#[derive(Debug, Clone)]
pub struct CompiledContext {
    /// Layer 0: Byte-stable system prompt prefix (cached across turns).
    pub immutable_prefix: String,
    /// Stable hash of Layer 0 + sorted tool schemas for cache-hit auditing.
    pub prefix_hash: String,
    /// Layer 1 + Layer 2: Pinned working set + rolling turn stream.
    pub messages: Vec<Message>,
    /// Conservative token count estimate for budget & compaction triggers.
    pub estimated_tokens: usize,
}

#[derive(Debug, Clone)]
pub struct CompactionOutcome {
    pub dropped_messages: usize,
    pub summary: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum PinPriority {
    Memory,
    Skills,
    Project,
    Constraint,
}

#[derive(Debug, Clone)]
struct Pin {
    priority: PinPriority,
    content: String,
}

#[derive(Debug, Clone)]
struct DynamicMemory {
    after: usize,
    content: String,
}

/// Cache-First Context Compiler:
/// - Layer 0 (Immutable Prefix): system instructions + tool schema hash
/// - Layer 1 (Pinned Working Set): hard constraints & active skills (survive compaction)
/// - Layer 2 (Rolling Turn Stream): recent messages + structured compaction summary
#[derive(Debug, Clone)]
pub struct ContextCompiler {
    system_prompt: String,
    pins: Vec<Pin>,
    repo_map: Option<RepoMap>,
    compaction_summary: Option<String>,
    turns: Vec<Message>,
    turn_offset: usize,
    tool_artifacts: HashMap<usize, String>,
    dynamic_memories: Vec<DynamicMemory>,
    max_context_tokens: usize,
    keep_recent_messages: usize,
}

impl ContextCompiler {
    pub fn new(system_prompt: impl Into<String>, max_context_tokens: usize) -> Self {
        Self {
            system_prompt: system_prompt.into(),
            pins: Vec::new(),
            repo_map: None,
            compaction_summary: None,
            turns: Vec::new(),
            turn_offset: 0,
            tool_artifacts: HashMap::new(),
            dynamic_memories: Vec::new(),
            max_context_tokens: max_context_tokens.max(4000),
            keep_recent_messages: 10,
        }
    }

    /// Separate from the immutable prefix and the budget for pinned constraints.
    pub fn repo_map_budget(&self) -> usize {
        (self.max_context_tokens / 5).min(MAX_REPO_MAP_TOKENS)
    }

    pub fn set_repo_map(&mut self, map: Option<RepoMap>) {
        self.repo_map = map.filter(|map| map.token_upper_bound() <= self.repo_map_budget());
    }
    pub fn pin_constraint(&mut self, constraint: impl Into<String>) {
        self.pin(PinPriority::Constraint, constraint.into());
    }

    fn pin(&mut self, priority: PinPriority, content: String) {
        if content.trim().is_empty() {
            return;
        }
        if let Some(index) = self
            .pins
            .iter()
            .position(|pin| pin.priority == priority && pin.content == content)
        {
            self.pins.remove(index);
        }
        self.pins.push(Pin { priority, content });
    }

    /// Load project-level persistent memory from `LIZI.md` or `AGENTS.md` (up to 8KB)
    /// and pin it into Layer 1 (`PinnedWorkingSet`) so architecture rules survive compaction.
    pub fn load_project_memory(&mut self, workspace: &Path) {
        const MAX_MEMORY_BYTES: usize = 8 * 1024;
        for filename in ["LIZI.md", "AGENTS.md"] {
            let path = workspace.join(filename);
            if !path.is_file() {
                continue;
            }
            if let Ok(raw) = fs::read_to_string(&path) {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let content = if trimmed.len() > MAX_MEMORY_BYTES {
                    let mut end = MAX_MEMORY_BYTES;
                    while end > 0 && !trimmed.is_char_boundary(end) {
                        end -= 1;
                    }
                    format!("{}\n... [truncated to 8KB]", &trimmed[..end])
                } else {
                    trimmed.to_string()
                };
                self.pin(
                    PinPriority::Project,
                    format!("Project Memory ({filename}):\n{content}"),
                );
                break;
            }
        }
    }

    /// Load up to the most recent 20 cross-session persistent memories and pin them into
    /// Layer 1 (`PinnedWorkingSet`) so long-term knowledge survives compaction.
    pub fn load_long_term_memories(&mut self, memories: &[lizi_protocol::MemoryEntry]) {
        if memories.is_empty() {
            return;
        }
        let mut ordered: Vec<&lizi_protocol::MemoryEntry> = memories.iter().collect();
        ordered.sort_by_key(|m| m.updated_at);
        let start = ordered.len().saturating_sub(20);
        for memory in &ordered[start..] {
            let content = memory.content.trim();
            if content.is_empty() {
                continue;
            }
            let scope = match memory.scope.trim() {
                "" => "project",
                scope => scope,
            };
            let category = match memory.category.trim() {
                "" => "fact",
                category => category,
            };
            self.pin(PinPriority::Memory, format!("[{scope}/{category}] {content}"));
        }
    }

    /// Progressive skill disclosure: scan `.lizi/skills/*.md` and expose lightweight index.
    pub fn load_workspace_skills(&mut self, workspace: &Path) {
        let skills_dir = workspace.join(".lizi").join("skills");
        if !skills_dir.exists() {
            return;
        }
        let mut names = Vec::new();
        if let Ok(entries) = fs::read_dir(&skills_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("md") {
                    if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                        names.push(format!("- {}: .lizi/skills/{}.md", stem, stem));
                    }
                }
            }
        }
        names.sort();
        if !names.is_empty() {
            self.pin(
                PinPriority::Skills,
                format!(
                    "Available Workspace Skills (use read_file on demand):\n{}",
                    names.join("\n")
                ),
            );
        }
    }

    pub fn push_message(&mut self, msg: Message) {
        self.turns.push(msg);
    }

    /// Add a result with its persisted artifact reference without altering Message.
    pub fn push_tool_result(&mut self, result: &ToolResult) {
        if let Some(artifact_id) = &result.artifact_id {
            self.tool_artifacts
                .insert(self.turn_offset + self.turns.len(), artifact_id.clone());
        }
        self.push_message(Message::tool(&result.call_id, &result.tool_name, &result.content));
    }

    /// Inform the model of a saved memory after the surrounding tool group.
    /// The note is kept separately from raw turns so replayed drop counts stay valid.
    pub fn append_dynamic_memory(&mut self, content: &str) {
        let content = content.trim();
        if !content.is_empty() {
            self.dynamic_memories.push(DynamicMemory {
                after: self.turn_offset + self.turns.len(),
                content: bounded_chars(content, 600, "…"),
            });
        }
    }

    pub fn turns(&self) -> &[Message] {
        &self.turns
    }

    pub fn compaction_summary(&self) -> Option<&str> {
        self.compaction_summary.as_deref()
    }

    fn compaction_boundary(&self, requested: usize) -> usize {
        let max_droppable = self.turns.len().saturating_sub(self.keep_recent_messages);
        boundary_at_or_before(&self.turns, requested.min(max_droppable))
    }

    fn drop_prefix(&mut self, count: usize) {
        self.turn_offset += count;
        self.tool_artifacts
            .retain(|position, _| *position >= self.turn_offset);
        self.dynamic_memories
            .retain(|memory| memory.after > self.turn_offset);
        drop(self.turns.drain(..count));
    }

    /// Return an older prefix eligible for semantic compaction without mutating history.
    /// The length is the number of raw messages to record if the compaction is committed.
    pub fn take_messages_for_semantic_compaction(&mut self) -> Option<Vec<Message>> {
        let split_at = self.compaction_boundary(self.turns.len());
        (split_at > 0).then(|| self.turns[..split_at].to_vec())
    }

    /// Commit a semantic summary without splitting tool exchanges.
    pub fn apply_semantic_compaction(&mut self, dropped: usize, summary: String) {
        let to_drop = self.compaction_boundary(dropped);
        if to_drop > 0 {
            self.drop_prefix(to_drop);
        }
        self.set_compaction_summary(summary);
    }

    /// Legacy drop counts may end mid-group. Retain the whole group in that case.
    pub fn replay_compaction(&mut self, dropped: usize, summary: String) {
        let to_drop = boundary_at_or_before(&self.turns, dropped);
        if to_drop > 0 {
            self.drop_prefix(to_drop);
        }
        self.set_compaction_summary(summary);
    }

    fn set_compaction_summary(&mut self, summary: String) {
        let cleaned = summary.trim();
        if !cleaned.is_empty() {
            self.compaction_summary = Some(cleaned.to_string());
        }
    }

    pub fn estimate_tokens(text: &str) -> usize {
        // Conservative heuristic handling both ASCII and CJK (~3 chars/token avg)
        (text.chars().count() / 3).max(1)
    }

    fn compute_prefix_hash(prefix: &str, tools: &[ToolSpec]) -> String {
        let mut hasher = DefaultHasher::new();
        prefix.hash(&mut hasher);
        for t in tools {
            t.name.hash(&mut hasher);
            t.description.hash(&mut hasher);
            t.input_schema.to_string().hash(&mut hasher);
        }
        format!("{:016x}", hasher.finish())
    }

    fn pinned_working_set(&self) -> Option<Message> {
        const OPEN: &str = "<lizi_working_set>\n## Pinned Constraints & Workspace Facts\n";
        const CLOSE: &str = "</lizi_working_set>";
        const LONG_TERM: &str = "Long-Term Persistent Memories:\n";
        let max_chars = (self.max_context_tokens / 5) * 3;
        let mut remaining = max_chars.saturating_sub(OPEN.chars().count() + CLOSE.chars().count());
        let mut ordered: Vec<_> = self.pins.iter().enumerate().collect();
        ordered.sort_by_key(|(index, pin)| (Reverse(pin.priority), Reverse(*index)));

        let mut text = OPEN.to_string();
        let mut long_term_started = false;
        for (_, pin) in ordered {
            let heading = if pin.priority == PinPriority::Memory && !long_term_started {
                LONG_TERM
            } else {
                ""
            };
            let overhead = heading.len() + 3; // "- " and newline
            if remaining <= overhead {
                break;
            }

            let line = bounded_chars(&pin.content, remaining - overhead, "… [pinned budget]");
            text.push_str(heading);
            text.push_str("- ");
            text.push_str(&line);
            text.push('\n');
            remaining -= overhead + line.chars().count();
            long_term_started |= pin.priority == PinPriority::Memory;
        }

        if text.len() == OPEN.len() {
            return None;
        }
        text.push_str(CLOSE);
        Some(Message::user(text))
    }

    fn artifact_at(&self, index: usize) -> Option<&str> {
        self.tool_artifacts
            .get(&(self.turn_offset + index))
            .map(String::as_str)
    }

    fn compile_group(&self, start: usize, group: &[Message], messages: &mut Vec<Message>) {
        let Some(paired) = completed_group(group) else {
            return;
        };
        let group_tokens: usize = paired.iter().map(|(_, message)| message_tokens(message)).sum();
        let group_budget = self.max_context_tokens / 3;
        if paired.len() == 1 || group_tokens <= group_budget {
            messages.extend(paired.into_iter().map(|(_, message)| message.clone()));
            return;
        }

        let mut assistant = paired[0].1.clone();
        let assistant_text_tokens = Self::estimate_tokens(&assistant.content);
        let assistant_overhead = message_tokens(&assistant).saturating_sub(assistant_text_tokens);
        let assistant_text_budget = group_budget.saturating_sub(assistant_overhead) / 4;
        if assistant_text_tokens > assistant_text_budget {
            let call_id = &assistant.tool_calls[0].id;
            let marker = format!("[Assistant text shortened; trace LlmResponse, call_id={call_id}]");
            let summary = shorten_with_reference(&assistant.content, &marker, assistant_text_budget);
            if summary.len() < assistant.content.len() {
                assistant.content = summary;
            }
        }
        let result_budget = group_budget.saturating_sub(message_tokens(&assistant)) / (paired.len() - 1);
        messages.push(assistant);
        for (index, result) in paired.into_iter().skip(1) {
            let mut shortened = result.clone();
            if message_tokens(result) > result_budget {
                let artifact_id = self.artifact_at(start + index);
                let summary = summarize_tool_output(result, artifact_id, result_budget);
                if summary.len() < result.content.len() {
                    shortened.content = summary;
                }
            }
            messages.push(shortened);
        }
    }

    /// Compile static instructions and a paired view of recent messages without changing raw turns.
    pub fn compile(&self, tools: &[ToolSpec]) -> CompiledContext {
        let mut messages = Vec::new();
        if let Some(pins) = self.pinned_working_set() {
            messages.push(pins);
        }
        let repo_map_tokens = if let Some(repo_map) = &self.repo_map {
            let message = Message::user(repo_map.as_str());
            let adjustment = repo_map
                .token_upper_bound()
                .saturating_sub(message_tokens(&message));
            messages.push(message);
            adjustment
        } else {
            0
        };
        if let Some(summary) = &self.compaction_summary {
            let summary = bounded_chars(summary, (self.max_context_tokens / 5) * 3, "…");
            messages.push(Message::user(format!(
                "<lizi_working_set>\n## Compacted Earlier History\n{summary}\n</lizi_working_set>"
            )));
        }

        let mut notes = self.dynamic_memories.iter().peekable();
        append_notes_until(&mut messages, &mut notes, self.turn_offset);
        for (start, group) in turn_groups(&self.turns) {
            self.compile_group(start, group, &mut messages);
            append_notes_until(&mut messages, &mut notes, self.turn_offset + start + group.len());
        }

        let estimated_tokens = Self::estimate_tokens(&self.system_prompt)
            + messages.iter().map(message_tokens).sum::<usize>()
            + repo_map_tokens;
        CompiledContext {
            immutable_prefix: self.system_prompt.clone(),
            prefix_hash: Self::compute_prefix_hash(&self.system_prompt, tools),
            messages,
            estimated_tokens,
        }
    }

    pub fn needs_compaction(&self, tools: &[ToolSpec]) -> bool {
        if self.compaction_boundary(self.turns.len()) == 0 {
            return false;
        }
        let threshold = self.max_context_tokens - self.max_context_tokens / 5;
        let raw_tokens = turn_groups(&self.turns)
            .filter_map(|(_, group)| completed_group(group))
            .flatten()
            .map(|(_, message)| message_tokens(message))
            .sum::<usize>();
        raw_tokens > threshold || self.compile(tools).estimated_tokens > threshold
    }

    /// Compact older complete groups while keeping at least the configured recent messages.
    pub fn compact(&mut self) -> Option<CompactionOutcome> {
        let dropped = self.compaction_boundary(self.turns.len());
        if dropped == 0 {
            return None;
        }
        let mut digest_lines = Vec::new();
        if let Some(prev) = self.compaction_summary.take() {
            digest_lines.push(prev);
        }
        for (index, m) in self.turns[..dropped].iter().enumerate() {
            let role_tag = match m.role {
                Role::User => "USER",
                Role::Assistant => "ASSISTANT",
                Role::Tool => m.tool_name.as_deref().unwrap_or("TOOL"),
                Role::System => "SYS",
            };
            let snippet: String = m.content.chars().take(180).collect();
            let clean = snippet.replace('\n', " ");
            if !clean.trim().is_empty() {
                let reference = self
                    .artifact_at(index)
                    .map(|id| format!(r#" [read_artifact(artifact_id="{id}")]"#))
                    .unwrap_or_default();
                digest_lines.push(format!("[{role_tag}] {clean}{reference}"));
            } else if !m.tool_calls.is_empty() {
                let names: Vec<&str> = m.tool_calls.iter().map(|t| t.name.as_str()).collect();
                digest_lines.push(format!("[ASSISTANT] called tools: {}", names.join(", ")));
            }
        }

        // Keep summary bounded
        if digest_lines.len() > 24 {
            let keep_from = digest_lines.len() - 24;
            digest_lines = digest_lines.split_off(keep_from);
        }
        let summary = digest_lines.join("\n");
        self.drop_prefix(dropped);
        self.compaction_summary = Some(summary.clone());

        Some(CompactionOutcome {
            dropped_messages: dropped,
            summary,
        })
    }
}

fn append_notes_until<'a>(
    messages: &mut Vec<Message>,
    notes: &mut std::iter::Peekable<impl Iterator<Item = &'a DynamicMemory>>,
    boundary: usize,
) {
    while let Some(note) = notes.next_if(|note| note.after <= boundary) {
        messages.push(Message::user(format!(
            "<lizi_working_set>\n## Memory Saved in This Run\n{}\n</lizi_working_set>",
            note.content
        )));
    }
}

fn bounded_chars(text: &str, limit: usize, suffix: &str) -> String {
    if text.chars().count() <= limit {
        return text.to_string();
    }
    let end = limit.saturating_sub(suffix.chars().count());
    text.chars().take(end).chain(suffix.chars().take(limit)).collect()
}

fn message_tokens(message: &Message) -> usize {
    ContextCompiler::estimate_tokens(&message.content)
        + message
            .tool_calls
            .iter()
            .map(|call| {
                ContextCompiler::estimate_tokens(&call.arguments.to_string())
                    + ContextCompiler::estimate_tokens(&call.name)
                    + ContextCompiler::estimate_tokens(&call.id)
            })
            .sum::<usize>()
        + 4 // framing and role metadata
}

fn summarize_tool_output(result: &Message, artifact_id: Option<&str>, budget: usize) -> String {
    let call_id = result.tool_call_id.as_deref().unwrap_or_default();
    let source = match artifact_id {
        Some(id) => format!(r#"read_artifact(artifact_id="{id}")"#),
        None => format!("trace ToolCallCompleted, call_id={call_id}"),
    };
    let marker = format!("[Tool output shortened; full result: {source}]");
    shorten_with_reference(&result.content, &marker, budget.saturating_sub(4))
}

fn shorten_with_reference(content: &str, marker: &str, budget: usize) -> String {
    let preview_size = (budget * 3).saturating_sub(marker.chars().count() + 1);
    let preview = bounded_chars(content, preview_size, "…");
    if preview.is_empty() {
        marker.to_string()
    } else {
        format!("{marker}\n{preview}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lizi_protocol::new_id;
    use std::env;

    #[test]
    fn compaction_preserves_pinned_constraints() {
        let mut cc = ContextCompiler::new("You are Lizi.", 8000);
        cc.pin_constraint("Never delete production data");
        for i in 0..16 {
            cc.push_message(Message::user(format!("turn message {}", i)));
        }
        let res = cc.compact().expect("should compact");
        assert_eq!(res.dropped_messages, 6);
        let compiled = cc.compile(&[]);
        assert!(compiled.messages[0]
            .content
            .contains("Never delete production data"));
        assert!(compiled.messages[1].content.contains("Compacted Earlier History"));
    }

    #[test]
    fn load_project_memory_pins_lizi_or_agents_md_and_truncates_to_8kb() {
        let tmp = env::temp_dir().join(format!("lizi_ctx_mem_{}", new_id("t")));
        fs::create_dir_all(&tmp).unwrap();

        // Fallback to AGENTS.md when LIZI.md is absent
        fs::write(tmp.join("AGENTS.md"), "Rule A: Always run cargo test.").unwrap();
        let mut cc_agents = ContextCompiler::new("You are Lizi.", 8000);
        cc_agents.load_project_memory(&tmp);
        let compiled_agents = cc_agents.compile(&[]);
        assert!(compiled_agents.messages[0]
            .content
            .contains("Project Memory (AGENTS.md)"));
        assert!(compiled_agents.messages[0]
            .content
            .contains("Rule A: Always run cargo test."));

        // Prefer LIZI.md when present and enforce 8KB cap cleanly
        let big = format!("ARCH_RULE_HEAD\n{}", "x".repeat(10 * 1024));
        fs::write(tmp.join("LIZI.md"), &big).unwrap();
        let mut cc_lizi = ContextCompiler::new("You are Lizi.", 16_000);
        cc_lizi.load_project_memory(&tmp);
        for i in 0..14 {
            cc_lizi.push_message(Message::user(format!("msg {}", i)));
        }
        let _ = cc_lizi.compact();
        let compiled_lizi = cc_lizi.compile(&[]);
        assert!(compiled_lizi.messages[0]
            .content
            .contains("Project Memory (LIZI.md)"));
        assert!(compiled_lizi.messages[0].content.contains("ARCH_RULE_HEAD"));
        assert!(compiled_lizi.messages[0].content.contains("[truncated to 8KB]"));
        assert!(compiled_lizi.messages[0].content.len() < 9 * 1024);

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn apply_semantic_compaction_keeps_recent_messages_intact() {
        let mut cc = ContextCompiler::new("You are Lizi.", 8000);
        cc.pin_constraint("Keep API backwards-compatible");
        for i in 0..16 {
            cc.push_message(Message::user(format!("turn {}", i)));
        }

        let older = cc
            .take_messages_for_semantic_compaction()
            .expect("should yield older turns");
        assert_eq!(older.len(), 6);
        // Taking messages for semantic compaction must not mutate turns before commit
        assert_eq!(cc.turns().len(), 16);

        let summary = "- **Goal**: Refactor runtime\n- **Files Changed**: lib.rs".to_string();
        cc.apply_semantic_compaction(older.len(), summary.clone());

        assert_eq!(cc.turns().len(), 10);
        assert_eq!(cc.turns()[0].content, "turn 6");
        assert_eq!(cc.turns()[9].content, "turn 15");

        let compiled = cc.compile(&[]);
        assert!(compiled.messages[0]
            .content
            .contains("Keep API backwards-compatible"));
        assert!(compiled.messages[1].content.contains("Refactor runtime"));
        assert_eq!(compiled.messages.len(), 12); // pins, summary, and 10 recent turns
    }

    #[test]
    fn load_long_term_memories_pins_entries_into_working_set() {
        let mut memories = Vec::new();
        for i in 0..25 {
            let entry: lizi_protocol::MemoryEntry = serde_json::from_value(serde_json::json!({
                "id": format!("mem_{:02}", i),
                "scope": if i % 2 == 0 { "project" } else { "global" },
                "category": "fact",
                "content": format!("Persistent knowledge #{}", i),
                "tags": ["test"],
                "created_at": format!("2026-01-01T00:00:{:02}Z", i),
                "updated_at": format!("2026-01-01T00:00:{:02}Z", i)
            }))
            .unwrap();
            memories.push(entry);
        }

        let mut cc = ContextCompiler::new("You are Lizi.", 8000);
        cc.load_long_term_memories(&memories);

        for i in 0..14 {
            cc.push_message(Message::user(format!("turn {}", i)));
        }
        let _ = cc.compact();

        let compiled = cc.compile(&[]);
        let working_set = &compiled.messages[0].content;
        assert!(working_set.contains("Long-Term Persistent Memories:"));
        // The twenty most recent memories are selected before applying the pinned budget.
        assert!(!working_set.contains("Persistent knowledge #0\n"));
        assert!(!working_set.contains("Persistent knowledge #4"));
        assert!(working_set.contains("[global/fact] Persistent knowledge #5"));
        assert!(working_set.contains("[project/fact] Persistent knowledge #24"));
    }
}

#[cfg(test)]
mod compaction_tests;

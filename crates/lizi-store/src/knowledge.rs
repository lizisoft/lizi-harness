use super::EventStore;
use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Utc};
use lizi_protocol::{new_id, EventKind, MemoryEntry, SessionKind, TurnStatus};
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};

mod documents;
mod evolution;
pub use documents::*;
pub use evolution::*;

const MAX_CONTENT: usize = 6000;
const MAX_TAGS: usize = 24;

/// A saved entry is only used when it has been reviewed (if necessary), enabled,
/// has not expired, and does not appear to contain a credential.
pub fn memory_is_usable(entry: &MemoryEntry) -> bool {
    entry.enabled
        && !entry.draft
        && entry.expires_at.is_none_or(|date| date > Utc::now())
        && !contains_credential(&entry.content)
        && !contains_credential(&entry.category)
        && !contains_credential(&entry.source)
        && entry.tags.iter().all(|tag| !contains_credential(tag))
}

/// A conservative guard for common key formats and credential assignments.
/// Neither validation errors nor derived drafts copy the suspected value.
fn contains_credential(value: &str) -> bool {
    let lower = value.to_lowercase();
    let prefixes = [
        "-----begin private key",
        "-----begin rsa private key",
        "-----begin openssh private key",
        "authorization:",
        "authorization=",
        "bearer ",
        "access_token=",
        "refresh_token=",
        "password is ",
        "secret is ",
        "api key is ",
        "密码是",
        "密钥是",
        "口令是",
        "令牌是",
    ];
    if prefixes.iter().any(|prefix| lower.contains(prefix)) {
        return true;
    }
    let key_prefixes = [
        "sk-",
        "sk_",
        "ghp_",
        "gho_",
        "github_pat_",
        "xoxb-",
        "xoxp-",
        "akia",
        "eyjhb",
    ];
    if lower
        .split(|ch: char| !ch.is_ascii_alphanumeric() && !"_-/+".contains(ch))
        .any(|word| key_prefixes.iter().any(|prefix| word.starts_with(prefix)))
    {
        return true;
    }
    let credential_names = [
        "password",
        "passwd",
        "api_key",
        "api-key",
        "apikey",
        "api key",
        "secret",
        "access_token",
        "refresh_token",
        "token",
        "credential",
        "密码",
        "口令",
        "密钥",
        "令牌",
        "凭据",
    ];
    for line in lower.lines() {
        for separator in ['=', ':', '：'] {
            if let Some((key, assigned)) = line.split_once(separator) {
                let key = key.trim_matches(|ch: char| ch.is_whitespace() || "\"'".contains(ch));
                if credential_names.iter().any(|name| key.ends_with(name))
                    && !assigned.trim().is_empty()
                {
                    return true;
                }
            }
        }
    }
    // Avoid persisting opaque, high-entropy strings without needing to inspect
    // the user's actual model configuration or credentials.
    value
        .split(|ch: char| !ch.is_ascii_alphanumeric() && !"_-/+".contains(ch))
        .any(|word| {
            word.len() >= 24
                && word.chars().any(|ch| ch.is_ascii_uppercase())
                && word.chars().any(|ch| ch.is_ascii_lowercase())
                && word.chars().any(|ch| ch.is_ascii_digit())
        })
}

fn validated_fields(category: &str, content: &str, tags: &[String]) -> Result<()> {
    if content.trim().is_empty() || content.chars().count() > MAX_CONTENT {
        bail!("记忆内容须为 1 至 {MAX_CONTENT} 个字符");
    }
    if category.trim().is_empty() || category.chars().count() > 40 {
        bail!("记忆类型无效");
    }
    if tags.len() > MAX_TAGS || tags.iter().any(|tag| tag.chars().count() > 80) {
        bail!("标签数量或长度超出限制");
    }
    if contains_credential(category)
        || contains_credential(content)
        || tags.iter().any(|tag| contains_credential(tag))
    {
        bail!("内容可能含有凭据，请移除敏感值后再保存");
    }
    Ok(())
}

#[derive(Debug, Default, Deserialize)]
pub struct MemoryUpdate {
    pub content: Option<String>,
    pub category: Option<String>,
    pub tags: Option<Vec<String>>,
    pub enabled: Option<bool>,
    /// Explicit confirmation clears the review requirement.
    #[serde(default)]
    pub confirm: bool,
    pub expires_at: Option<DateTime<Utc>>,
    #[serde(default)]
    pub clear_expiry: bool,
    /// Protect edits made in another tab/session.
    pub expected_updated_at: Option<DateTime<Utc>>,
}

impl EventStore {
    /// Mutations are serialized independently of the runtime's workspace writer,
    /// which may already be held by an active turn.
    fn memory_writer(&self) -> Result<File> {
        let handle = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.root_dir.join("knowledge.lock"))?;
        handle.lock()?;
        Ok(handle)
    }

    pub fn read_memories(&self) -> Result<Vec<MemoryEntry>> {
        match fs::read(self.memories_path()) {
            Ok(bytes) => serde_json::from_slice(&bytes).context("长期记忆文件无法解析"),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(Vec::new()),
            Err(error) => Err(error.into()),
        }
    }

    fn write_memories_locked(&self, memories: &[MemoryEntry]) -> Result<()> {
        let path = self.memories_path();
        let tmp = self.root_dir.join(format!("{}.tmp", new_id("knowledge")));
        let result: Result<()> = (|| {
            let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
            file.write_all(&serde_json::to_vec_pretty(memories)?)?;
            file.sync_all()?;
            drop(file);
            fs::rename(&tmp, &path)?;
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }

    pub fn save_memories(&self, memories: &[MemoryEntry]) -> Result<()> {
        let _lease = self.memory_writer()?;
        self.write_memories_locked(memories)
    }

    pub fn add_memory(
        &self,
        scope: impl Into<String>,
        category: impl Into<String>,
        content: impl Into<String>,
        tags: Vec<String>,
    ) -> Result<MemoryEntry> {
        self.add_memory_record(
            &scope.into(),
            &category.into(),
            &content.into(),
            tags,
            "manual",
            None,
            None,
            None,
            false,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_memory_record(
        &self,
        scope: &str,
        category: &str,
        content: &str,
        tags: Vec<String>,
        source: &str,
        session_id: Option<&str>,
        event_id: Option<&str>,
        source_at: Option<DateTime<Utc>>,
        draft: bool,
    ) -> Result<MemoryEntry> {
        if !matches!(scope, "project" | "global") {
            bail!("未知记忆范围");
        }
        let content = content.trim();
        let category = category.trim();
        let tags = tags
            .into_iter()
            .map(|tag| tag.trim().to_owned())
            .filter(|tag| !tag.is_empty())
            .collect::<Vec<_>>();
        validated_fields(category, content, &tags)?;
        let _lease = self.memory_writer()?;
        let mut memories = self.read_memories()?;
        // Retries of one derivation must return the original draft, including
        // corrections or confirmation the user has already made.
        if let Some(existing) = memories.iter().find(|entry| {
            entry.scope == scope
                && entry.category == category
                && ((source == "verified_turn"
                    && event_id.is_some()
                    && entry.source == source
                    && entry.source_event_id.as_deref() == event_id
                    && entry.source_session_id.as_deref() == session_id)
                    || (source != "verified_turn"
                        && entry.content == content
                        && entry.tags == tags
                        && entry.draft == draft
                        && (entry.draft || entry.enabled)))
        }) {
            return Ok(existing.clone());
        }
        let now = Utc::now();
        let entry = MemoryEntry {
            id: new_id("mem"),
            scope: scope.into(),
            category: category.into(),
            content: content.into(),
            tags,
            created_at: now,
            updated_at: now,
            enabled: !draft,
            draft,
            source: source.into(),
            source_session_id: session_id.map(str::to_owned),
            source_event_id: event_id.map(str::to_owned),
            source_at,
            expires_at: None,
        };
        memories.push(entry.clone());
        self.write_memories_locked(&memories)?;
        Ok(entry)
    }

    pub fn update_memory(&self, id: &str, edit: MemoryUpdate) -> Result<Option<MemoryEntry>> {
        let _lease = self.memory_writer()?;
        let mut memories = self.read_memories()?;
        let Some(entry) = memories.iter_mut().find(|entry| entry.id == id) else {
            return Ok(None);
        };
        if edit
            .expected_updated_at
            .is_some_and(|expected| expected != entry.updated_at)
        {
            bail!("记忆已经更新，请刷新后重新编辑");
        }
        if let Some(content) = edit.content {
            entry.content = content.trim().into();
        }
        if let Some(category) = edit.category {
            entry.category = category.trim().into();
        }
        if let Some(tags) = edit.tags {
            entry.tags = tags
                .into_iter()
                .map(|tag| tag.trim().to_owned())
                .filter(|tag| !tag.is_empty())
                .collect();
        }
        validated_fields(&entry.category, &entry.content, &entry.tags)?;
        if edit.confirm {
            entry.draft = false;
            entry.enabled = true;
        }
        if let Some(enabled) = edit.enabled {
            if enabled && entry.draft {
                bail!("必须先确认待审阅草稿");
            }
            entry.enabled = enabled;
        }
        if edit.clear_expiry {
            entry.expires_at = None;
        } else if let Some(date) = edit.expires_at {
            entry.expires_at = Some(date);
        }
        entry.updated_at = Utc::now();
        let result = entry.clone();
        self.write_memories_locked(&memories)?;
        Ok(Some(result))
    }

    pub fn delete_memory(&self, id: &str) -> Result<bool> {
        let _lease = self.memory_writer()?;
        let mut memories = self.read_memories()?;
        let before = memories.len();
        memories.retain(|entry| entry.id != id);
        if memories.len() == before {
            return Ok(false);
        }
        self.write_memories_locked(&memories)?;
        Ok(true)
    }

    pub fn search_memories(&self, query: &str) -> Vec<MemoryEntry> {
        rank_memories(&self.load_memories(), query)
    }

    /// Derive a reviewable draft from a terminal trace, not from a model's
    /// assertions of success. No command arguments, tool output or verifier
    /// output are copied, even if a successful check emitted them.
    pub fn derive_knowledge(
        &self,
        session_id: &str,
        turn_event_id: Option<&str>,
        category: &str,
        scope: &str,
    ) -> Result<MemoryEntry> {
        if !matches!(category, "experience" | "skill") {
            bail!("只能提炼经验或技能草稿");
        }
        if self
            .load_meta(session_id)
            .is_some_and(|meta| meta.kind != SessionKind::Chat)
        {
            bail!("仅支持用户会话");
        }
        let events = self.load_events(session_id)?;
        let completed = events
            .iter()
            .rposition(|event| {
                matches!(&event.kind, EventKind::TurnCompleted { .. })
                    && turn_event_id.is_none_or(|id| id == event.event_id)
            })
            .ok_or_else(|| anyhow!("尚无已完成的任务记录"))?;
        // The automatic path must never fall back to an older successful turn
        // after a failure, abort or budget stop.
        let event = &events[completed];
        if !matches!(
            event.kind,
            EventKind::TurnCompleted {
                status: TurnStatus::Verified,
                ..
            }
        ) {
            bail!("该任务尚无通过验证的完成记录");
        }
        let start = events[..completed]
            .iter()
            .rposition(|event| matches!(event.kind, EventKind::UserMessage { .. }))
            .ok_or_else(|| anyhow!("任务来源缺失"))?;
        let EventKind::UserMessage { content: goal, .. } = &events[start].kind else {
            unreachable!();
        };
        let boundary = events[start..completed]
            .iter()
            .rposition(|event| matches!(event.kind, EventKind::TurnCompleted { .. }))
            .map_or(start, |index| start + index + 1);
        let checks = events[boundary..completed]
            .iter()
            .filter_map(|event| match &event.kind {
                EventKind::VerifierCompleted { passed, .. } => Some(*passed),
                _ => None,
            })
            .collect::<Vec<_>>();
        if checks.last() != Some(&true) {
            bail!("缺少当前任务最终通过的验证记录");
        }
        let mut operations = Vec::new();
        let mut failures = 0usize;
        for event in &events[boundary..completed] {
            if let EventKind::ToolCallCompleted { result } = &event.kind {
                // Remote or unrecognized tool names are not promoted into
                // reusable instructions.
                if let Some(label) = operation_label(&result.tool_name) {
                    if result.ok && !operations.contains(&label) {
                        operations.push(label);
                    }
                    if !result.ok {
                        failures += 1;
                    }
                }
            }
        }
        // The web attachment pipeline appends raw file content after this
        // marker. Only the actual task description can be used for derivation.
        let goal = goal
            .split("[用户上传的附件]")
            .next()
            .unwrap_or_default()
            .trim();
        if goal.is_empty() || contains_credential(goal) {
            bail!("任务可能含有凭据，不能自动提炼");
        }
        let goal: String = goal.chars().take(420).collect();
        let actions = if operations.is_empty() {
            "无需从原始工具输出推断操作".to_owned()
        } else {
            operations.join(" → ")
        };
        let retries = checks.iter().filter(|passed| !**passed).count();
        let task_label = if category == "skill" {
            "适用任务"
        } else {
            "已完成任务"
        };
        let action_label = if category == "skill" {
            "可参考的操作顺序"
        } else {
            "实际完成的操作"
        };
        // Reuse only observed step types and counts, never raw tool arguments,
        // model-generated commands, selectors, form inputs or output.
        let mut lessons = Vec::new();
        if retries > 0 {
            lessons.push("上次首次检查未通过。先保留失败条件，修正后用同一条件复测。");
        }
        if operations.contains(&"修改文件") {
            lessons.push("写入前对照最新原文并保留手工改动，写入后核对差异。");
        }
        if operations.contains(&"协作检查") {
            lessons.push("分工时指定互不重叠的可写路径，合并前逐项复核。");
        }
        let browser_steps: Vec<_> = events[boundary..completed]
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::BrowserChecked { report, .. }
                    if report["ok"].as_bool() == Some(true) =>
                {
                    report["steps"].as_array()
                }
                _ => None,
            })
            .flatten()
            .filter(|step| step["ok"].as_bool() == Some(true))
            .collect();
        let assertions = browser_steps
            .iter()
            .filter(|step| {
                matches!(
                    step["action"].as_str(),
                    Some("assert_visible" | "assert_text")
                )
            })
            .count();
        if assertions > 0 {
            if !operations.contains(&"页面验收") {
                operations.push("页面验收");
            }
            lessons.push("按用户实际操作重走页面流程，核对目标元素或文字，保留截图。");
        }
        if operations.contains(&"运行检查或命令") {
            lessons.push("核对当前项目的命令环境和退出状态，再检查生成文件。");
        }
        if lessons.is_empty() {
            lessons.push("查看当前项目约束，重新确定验收条件并实际验证。");
        }
        let mut content = format!(
            "{task_label}  {goal}\n{action_label}  {actions}\n最终检查通过。共检查 {} 次，未通过 {} 次，工具失败 {} 次。",
            checks.len(), retries, failures
        );
        if assertions > 0 {
            content.push_str(&format!("通过的页面检查中有 {assertions} 项断言。"));
        }
        content.push_str("\n复用建议  ");
        content.push_str(&lessons.join(" "));
        let tags = operations.into_iter().map(str::to_owned).collect();
        self.add_memory_record(
            scope,
            category,
            &content,
            tags,
            "verified_turn",
            Some(session_id),
            Some(&event.event_id),
            Some(event.timestamp),
            true,
        )
    }
}

fn operation_label(name: &str) -> Option<&'static str> {
    match name {
        "list_files" | "list_dir" => Some("浏览文件"),
        "read_file" | "read_artifact" => Some("阅读资料"),
        "search_files" => Some("检索项目"),
        "apply_patch" | "write_file" => Some("修改文件"),
        "exec_cmd" | "bg_exec" => Some("运行检查或命令"),
        "git_diff" | "git_status" | "git_status_diff" => Some("检查代码差异"),
        "browser_run" => Some("操作浏览器"),
        "spawn_subagent" => Some("协作检查"),
        _ => None,
    }
}

fn is_cjk(ch: char) -> bool {
    matches!(ch, '\u{3400}'..='\u{9fff}' | '\u{20000}'..='\u{2ffff}')
}

fn terms(text: &str) -> HashSet<String> {
    let mut tokens = HashSet::new();
    let mut word = String::new();
    let mut previous = None;
    let stop = [
        "的", "了", "和", "请", "需要", "如何", "什么", "这个", "进行", "the", "a", "an", "to",
        "for", "and", "with", "please", "how", "what",
    ];
    let flush = |word: &mut String, tokens: &mut HashSet<String>| {
        if word.chars().count() > 1 && !stop.contains(&word.as_str()) {
            tokens.insert(word.clone());
        }
        word.clear();
    };
    for ch in text.to_lowercase().chars() {
        if is_cjk(ch) {
            flush(&mut word, &mut tokens);
            if let Some(prev) = previous {
                let pair = format!("{prev}{ch}");
                if !stop.contains(&pair.as_str()) {
                    tokens.insert(pair);
                }
            }
            // Single-character Chinese queries should still work.
            tokens.insert(ch.to_string());
            previous = Some(ch);
        } else {
            previous = None;
            if ch.is_alphanumeric() {
                word.push(ch);
            } else {
                flush(&mut word, &mut tokens);
            }
        }
    }
    flush(&mut word, &mut tokens);
    tokens
}

/// Search all active entries, rank lexical phrase/tag and word/bigram matches
/// in English and Chinese, then use update time as a tie-breaker.
pub fn rank_memories(memories: &[MemoryEntry], query: &str) -> Vec<MemoryEntry> {
    let phrase = query.trim().to_lowercase();
    let query_terms = terms(&phrase);
    let mut scored = Vec::new();
    for entry in memories.iter().filter(|entry| memory_is_usable(entry)) {
        let content = entry.content.to_lowercase();
        let labels = format!("{} {}", entry.category, entry.tags.join(" ")).to_lowercase();
        let mut weights: HashMap<String, usize> = HashMap::new();
        for term in terms(&content) {
            weights.insert(term, 1);
        }
        for term in terms(&labels) {
            weights.insert(term, 3);
        }
        let score = query_terms
            .iter()
            .map(|term| {
                // A single Han-character coincidence is weak; prioritize bigrams.
                let weight = weights.get(term).copied().unwrap_or(0);
                if term.chars().count() == 1 && phrase.chars().count() > 1 {
                    0
                } else {
                    weight
                }
            })
            .sum::<usize>()
            + 20 * usize::from(!phrase.is_empty() && content.contains(&phrase))
            + 30 * usize::from(!phrase.is_empty() && labels.contains(&phrase));
        if score > 0 || phrase.is_empty() {
            scored.push((score, entry));
        }
    }
    scored.sort_by(|(left_score, left), (right_score, right)| {
        right_score
            .cmp(left_score)
            .then(right.updated_at.cmp(&left.updated_at))
    });
    scored.into_iter().map(|(_, entry)| entry.clone()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use lizi_protocol::{TraceEvent, Usage};

    #[test]
    fn recall_and_lifecycle_include_old_bilingual_memories() {
        let temp = std::env::temp_dir().join(new_id("lizi_knowledge_test"));
        let store = EventStore::new(&temp).unwrap();
        let memory = store
            .add_memory(
                "project",
                "pitfall",
                "订单汇总必须排除退款。",
                vec!["订单".into()],
            )
            .unwrap();
        let english = store
            .add_memory(
                "global",
                "preference",
                "Use structured markdown tables.",
                vec!["format".into()],
            )
            .unwrap();
        for index in 0..30 {
            store
                .add_memory("project", "fact", format!("Unrelated note {index}"), vec![])
                .unwrap();
        }
        assert_eq!(store.search_memories("请帮我生成订单汇总")[0].id, memory.id);
        assert_eq!(
            store.search_memories("Can you format this as markdown?")[0].id,
            english.id
        );
        store
            .update_memory(
                &memory.id,
                MemoryUpdate {
                    content: Some("订单汇总应包含退款".into()),
                    enabled: Some(false),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(store.search_memories("订单汇总").is_empty());
        store
            .update_memory(
                &memory.id,
                MemoryUpdate {
                    enabled: Some(true),
                    expires_at: Some(Utc::now() - Duration::days(1)),
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(store.search_memories("订单汇总").is_empty());
        store
            .update_memory(
                &memory.id,
                MemoryUpdate {
                    clear_expiry: true,
                    ..Default::default()
                },
            )
            .unwrap();
        assert!(store.search_memories("订单汇总")[0]
            .content
            .contains("包含退款"));
        assert!(store
            .add_memory("global", "fact", "api_key=synthetic-secret-value", vec![])
            .is_err());
        assert!(store.delete_memory(&memory.id).unwrap());
        assert!(store.search_memories("订单汇总").is_empty());
        let _ = fs::remove_dir_all(temp);
    }

    #[test]
    fn derive_verified_trace_requires_review_and_drops_tool_outputs() {
        let temp = std::env::temp_dir().join(new_id("lizi_knowledge_test"));
        let store = EventStore::new(&temp).unwrap();
        let session = new_id("ses");
        let user = TraceEvent::new(
            &session,
            None,
            EventKind::UserMessage {
                content: "Export an inventory summary".into(),
                attachments: vec![],
            },
        );
        store.append(&user).unwrap();
        let check = TraceEvent::new(
            &session,
            Some(user.event_id),
            EventKind::VerifierCompleted {
                command: "api_key=never-copy-this".into(),
                passed: true,
                output: "password=never-copy-this".into(),
                attempt: 1,
            },
        );
        store.append(&check).unwrap();
        let done = TraceEvent::new(
            &session,
            Some(check.event_id),
            EventKind::TurnCompleted {
                status: TurnStatus::Verified,
                verification_failure: None,
                steps: 1,
                final_answer: "secret=never-copy-this".into(),
                total_usage: Usage::default(),
            },
        );
        store.append(&done).unwrap();
        let draft = store
            .derive_knowledge(&session, None, "skill", "project")
            .unwrap();
        assert!(draft.draft && !draft.enabled);
        assert!(!draft.content.contains("never-copy-this"));
        assert_eq!(
            draft.source_event_id.as_deref(),
            Some(done.event_id.as_str())
        );
        assert!(store.search_memories("inventory").is_empty());
        assert!(store
            .update_memory(
                &draft.id,
                MemoryUpdate {
                    enabled: Some(true),
                    ..Default::default()
                }
            )
            .is_err());
        let accepted = store
            .update_memory(
                &draft.id,
                MemoryUpdate {
                    confirm: true,
                    content: Some("Inventory process: reconcile totals.".into()),
                    ..Default::default()
                },
            )
            .unwrap()
            .unwrap();
        assert!(!accepted.draft && accepted.enabled);
        assert_eq!(store.search_memories("inventory")[0].id, accepted.id);
        let retry = store
            .derive_knowledge(&session, None, "skill", "project")
            .unwrap();
        assert_eq!(retry.id, accepted.id);
        let error = TraceEvent::new(
            &session,
            Some(done.event_id),
            EventKind::TurnCompleted {
                status: TurnStatus::VerificationFailed,
                verification_failure: Some("failed".into()),
                steps: 1,
                final_answer: "failed".into(),
                total_usage: Usage::default(),
            },
        );
        store.append(&error).unwrap();
        assert!(store
            .derive_knowledge(&session, None, "experience", "project")
            .is_err());
        let _ = fs::remove_dir_all(temp);
    }
}

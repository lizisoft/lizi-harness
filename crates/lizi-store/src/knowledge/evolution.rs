use super::{
    contains_credential,
    documents::{knowledge_file, knowledge_writer},
    memory_is_usable, operation_label, rank_memories, validated_fields, EventStore,
};
use anyhow::{bail, Context, Result};
use chrono::{DateTime, Utc};
use lizi_protocol::{new_id, EventKind, MemoryEntry, SessionKind, TraceEvent, TurnStatus};
use serde::{Deserialize, Serialize};
use std::{collections::HashMap, fs, io::ErrorKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RevisionDecision {
    Pending,
    Accepted,
    Rejected,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillRevision {
    pub id: String,
    pub parent_revision: Option<String>,
    pub content: String,
    pub tags: Vec<String>,
    pub decision: RevisionDecision,
    pub created_at: DateTime<Utc>,
    pub reviewed_at: Option<DateTime<Utc>>,
    pub source_session_id: String,
    pub source_event_id: String,
    pub outcome: TurnStatus,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillAssessment {
    pub revision_id: String,
    pub source_session_id: String,
    pub source_event_id: String,
    pub assessed_at: DateTime<Utc>,
    pub outcome: TurnStatus,
    pub check_attempts: usize,
    pub check_failures: usize,
    pub tool_failures: usize,
    /// Whether the revision was actually selected for this task's context.
    pub recalled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EvolvedSkill {
    pub id: String,
    pub title: String,
    pub active_revision: Option<String>,
    pub revisions: Vec<SkillRevision>,
    pub assessments: Vec<SkillAssessment>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct EvolutionIndex {
    skills: Vec<EvolvedSkill>,
}

impl EventStore {
    fn read_evolution_index(&self) -> Result<EvolutionIndex> {
        let path = knowledge_file(self, "skill-evolution.json")?;
        match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes).context("技能记录无法解析，原文件已保留"),
            Err(error) if error.kind() == ErrorKind::NotFound => Ok(EvolutionIndex::default()),
            Err(error) => Err(error.into()),
        }
    }

    fn write_evolution_index(&self, index: &EvolutionIndex) -> Result<()> {
        let path = knowledge_file(self, "skill-evolution.json")?;
        crate::trace_recovery::replace_bytes(&path, &serde_json::to_vec_pretty(index)?)
    }

    pub fn evolved_skills(&self) -> Result<Vec<EvolvedSkill>> {
        Ok(self.read_evolution_index()?.skills)
    }

    /// Approved revisions are normal, scoped memory records. Pending, rejected
    /// and rolled-back revisions cannot reach automatic model context.
    pub fn active_evolved_skills(&self) -> Result<Vec<MemoryEntry>> {
        Ok(self
            .read_evolution_index()?
            .skills
            .iter()
            .filter_map(active_entry)
            .collect())
    }

    /// Lexical relevance and review remain prerequisites. Only the current
    /// accepted project revision receives a bounded ranking adjustment from
    /// its own observed outcomes. The caution is transient context, not a
    /// modification to a reviewed revision.
    pub fn rank_memories_with_skill_evidence(
        &self,
        memories: &[MemoryEntry],
        query: &str,
    ) -> Vec<MemoryEntry> {
        let Ok(index) = self.read_evolution_index() else {
            return rank_memories(memories, query);
        };
        let signals = index
            .skills
            .iter()
            .filter_map(|skill| {
                let active = active_entry(skill)?;
                let signal = outcome_signal(&skill.assessments, &active.id);
                Some((active.id, signal))
            })
            .collect::<HashMap<_, _>>();
        let mut ranked = rank_memories(memories, query)
            .into_iter()
            .filter(|entry| {
                entry.source != "reviewed_skill_revision"
                    || (entry.scope == "project" && signals.contains_key(&entry.id))
            })
            .enumerate()
            .map(|(position, mut entry)| {
                let mut adjustment = 0;
                if entry.scope == "project" && entry.source == "reviewed_skill_revision" {
                    if let Some(signal) = signals.get(&entry.id) {
                        adjustment = signal.adjustment;
                        if signal.consecutive_failures >= 2 {
                            entry.content = format!(
                                "历史观察：召回该版本的不同会话最近连续 {} 次验收失败（仅为关联，不能判定技能导致失败）。请结合当前任务条件重新核验后参考。\n{}",
                                signal.consecutive_failures, entry.content
                            );
                        }
                    }
                }
                (position as isize + adjustment, position, entry)
            })
            .collect::<Vec<_>>();
        ranked.sort_by_key(|(adjusted, original, _)| (*adjusted, *original));
        ranked.into_iter().map(|(_, _, entry)| entry).collect()
    }

    pub fn review_skill_revision(
        &self,
        skill_id: &str,
        revision_id: &str,
        accept: bool,
        content: Option<&str>,
        expected_active_revision: Option<&str>,
    ) -> Result<EvolvedSkill> {
        let _lock = knowledge_writer(self, "skill-evolution.lock")?;
        let mut index = self.read_evolution_index()?;
        let skill = index
            .skills
            .iter_mut()
            .find(|skill| skill.id == skill_id)
            .context("未找到技能")?;
        if skill.active_revision.as_deref() != expected_active_revision {
            bail!("当前启用版本已变化，请刷新后再审阅");
        }
        let revision = skill
            .revisions
            .iter_mut()
            .find(|rev| rev.id == revision_id)
            .context("未找到技能版本")?;
        if revision.decision != RevisionDecision::Pending {
            bail!("该技能版本已经审阅");
        }
        if accept {
            if revision.parent_revision != skill.active_revision {
                bail!("该草稿依据的版本已变化，请基于当前版本重新提炼");
            }
            if let Some(content) = content {
                let content = content.trim();
                validated_fields("skill", content, &revision.tags)?;
                revision.content = content.to_owned();
            }
            validated_fields("skill", &revision.content, &revision.tags)?;
            revision.decision = RevisionDecision::Accepted;
            skill.active_revision = Some(revision.id.clone());
        } else {
            revision.decision = RevisionDecision::Rejected;
        }
        revision.reviewed_at = Some(Utc::now());
        let result = skill.clone();
        self.write_evolution_index(&index)?;
        Ok(result)
    }

    /// The active pointer can be restored to a previous accepted version or
    /// cleared. The complete revision history and review decisions remain.
    pub fn rollback_skill_revision(
        &self,
        skill_id: &str,
        expected_active_revision: Option<&str>,
        restore_revision: Option<&str>,
    ) -> Result<EvolvedSkill> {
        let _lock = knowledge_writer(self, "skill-evolution.lock")?;
        let mut index = self.read_evolution_index()?;
        let skill = index
            .skills
            .iter_mut()
            .find(|skill| skill.id == skill_id)
            .context("未找到技能")?;
        if skill.active_revision.as_deref() != expected_active_revision {
            bail!("当前启用版本已变化，请刷新后再回退");
        }
        if restore_revision.is_some_and(|id| {
            !skill
                .revisions
                .iter()
                .any(|rev| rev.id == id && rev.decision == RevisionDecision::Accepted)
        }) {
            bail!("只能回退到已经确认的版本");
        }
        skill.active_revision = restore_revision.map(str::to_owned);
        let result = skill.clone();
        self.write_evolution_index(&index)?;
        Ok(result)
    }

    /// Learn from verified successful work or observed failure. No tool command,
    /// argument, output, or model answer is saved. New/updated skills are only
    /// proposed for review. Recalled versions receive task-outcome observations.
    pub fn record_skill_evolution(
        &self,
        session_id: &str,
        recalled_revisions: &[String],
    ) -> Result<()> {
        if self
            .load_meta(session_id)
            .is_some_and(|meta| meta.kind != SessionKind::Chat)
        {
            return Ok(());
        }
        let events = self.load_events(session_id)?;
        let Some(completed) = events
            .iter()
            .rposition(|event| matches!(event.kind, EventKind::TurnCompleted { .. }))
        else {
            return Ok(());
        };
        let event = &events[completed];
        let EventKind::TurnCompleted { status, .. } = event.kind else {
            unreachable!()
        };
        if !matches!(
            status,
            TurnStatus::Verified
                | TurnStatus::VerificationFailed
                | TurnStatus::Error
                | TurnStatus::Partial
        ) {
            return Ok(());
        }
        let Some(start) = events[..completed]
            .iter()
            .rposition(|event| matches!(event.kind, EventKind::UserMessage { .. }))
        else {
            return Ok(());
        };
        let EventKind::UserMessage { content: goal, .. } = &events[start].kind else {
            unreachable!()
        };
        let boundary = events[start..completed]
            .iter()
            .rposition(|event| matches!(event.kind, EventKind::TurnCompleted { .. }))
            .map_or(start, |index| start + index + 1);
        let goal = goal
            .split("[用户上传的附件]")
            .next()
            .unwrap_or_default()
            .trim();
        if goal.is_empty() || contains_credential(goal) {
            return Ok(());
        }
        let goal = goal.chars().take(340).collect::<String>();
        let mut operations = Vec::new();
        let mut failed_operations = Vec::new();
        let mut checks = Vec::new();
        let mut failures = 0;
        for event in &events[boundary..completed] {
            match &event.kind {
                EventKind::ToolCallCompleted { result } => {
                    if let Some(label) = operation_label(&result.tool_name) {
                        if !operations.contains(&label) {
                            operations.push(label);
                        }
                        if !result.ok {
                            failures += 1;
                            if !failed_operations.contains(&label) {
                                failed_operations.push(label);
                            }
                        }
                    }
                }
                EventKind::VerifierCompleted { passed, .. } => checks.push(*passed),
                _ => {}
            }
        }
        let success = status == TurnStatus::Verified && checks.last() == Some(&true);
        if status == TurnStatus::Verified && !success {
            return Ok(());
        }
        if operations.is_empty() && checks.is_empty() {
            return Ok(());
        }
        let check_failures = checks.iter().filter(|passed| !**passed).count();
        let issue = if success {
            "最终验证通过"
        } else {
            "本次任务出现失败或只有部分操作完成"
        };
        let actions = if operations.is_empty() {
            "没有可提炼的工具步骤".into()
        } else {
            operations.join(" → ")
        };
        let mut suggestion = format!(
            "适用任务：{goal}\n已观察操作：{actions}\n{issue}。检查 {} 次，检查失败 {} 次，工具失败 {} 次。\n",
            checks.len(), check_failures, failures
        );
        if !failed_operations.is_empty() {
            suggestion.push_str(&format!(
                "发生失败的操作类型：{}。\n",
                failed_operations.join("、")
            ));
        }
        let correction = success
            .then(|| verified_correction(&events[boundary..completed]))
            .flatten();
        if let Some(correction) = &correction {
            suggestion.push_str(correction);
            suggestion.push_str("\n复用建议：进入相同任务时先核对失败条件，保留已完成操作，参考上述纠偏顺序并重新验收。观察到的先后顺序及通过结果不能单独证明因果关系。");
        } else if !success || check_failures > 0 || failures > 0 {
            suggestion.push_str("复用建议：先复现当前问题和确认工具状态，保留已完成操作，定位失败条件、修正后以相同条件复测。失败记录不足以证明解决方案有效。");
        } else {
            suggestion.push_str(
                "复用建议：阅读当前任务约束，核对实际目标，参考上述操作类型并完成当次验收。",
            );
        }
        let tags = operations
            .iter()
            .map(|label| (*label).to_owned())
            .collect::<Vec<_>>();
        validated_fields("skill", &suggestion, &tags)?;
        let _lock = knowledge_writer(self, "skill-evolution.lock")?;
        let mut index = self.read_evolution_index()?;
        let mut matched = false;
        let mut changed = false;
        for skill in &mut index.skills {
            let Some(rev) = skill
                .revisions
                .iter()
                .find(|rev| {
                    rev.decision == RevisionDecision::Accepted
                        && recalled_revisions.contains(&rev.id)
                })
                .cloned()
            else {
                continue;
            };
            matched = true;
            let assessment = SkillAssessment {
                revision_id: rev.id.clone(),
                source_session_id: session_id.into(),
                source_event_id: event.event_id.clone(),
                assessed_at: event.timestamp,
                outcome: status,
                check_attempts: checks.len(),
                check_failures,
                tool_failures: failures,
                recalled: true,
            };
            if let Some(previous) = skill
                .assessments
                .iter_mut()
                .filter(|record| {
                    record.source_session_id == session_id && record.revision_id == rev.id
                })
                .max_by_key(|record| record.assessed_at)
            {
                // A continuation or a later turn updates this session's signal;
                // retrying the same terminal event must never count twice.
                if previous.source_event_id != event.event_id
                    && previous.assessed_at <= event.timestamp
                {
                    *previous = assessment;
                    changed = true;
                }
            } else {
                if skill.assessments.len() >= 200 {
                    skill.assessments.remove(0);
                }
                skill.assessments.push(assessment);
                changed = true;
            }
            if skill.active_revision.as_deref() == Some(&rev.id)
                && (!success || check_failures > 0 || failures > 0)
                && skill.revisions.len() < 100
                && !skill.revisions.iter().any(|candidate| {
                    candidate.source_event_id == event.event_id
                        || (candidate.decision == RevisionDecision::Pending
                            && candidate.parent_revision.as_deref() == Some(&rev.id)
                            && (correction.is_none() || candidate.outcome == TurnStatus::Verified))
                })
            {
                let content = build_update(&rev.content, &suggestion);
                let mut revision_tags = rev.tags.clone();
                for tag in &tags {
                    if revision_tags.len() < 24 && !revision_tags.contains(tag) {
                        revision_tags.push(tag.clone());
                    }
                }
                skill.revisions.push(new_revision(
                    Some(rev.id),
                    content,
                    revision_tags,
                    session_id,
                    event,
                    status,
                ));
                changed = true;
            }
        }
        if !matched
            && index.skills.len() < 512
            && !index
                .skills
                .iter()
                .flat_map(|skill| &skill.revisions)
                .any(|revision| revision.source_event_id == event.event_id)
        {
            let title = goal.chars().take(70).collect::<String>();
            index.skills.push(EvolvedSkill {
                id: new_id("skill"),
                title,
                active_revision: None,
                revisions: vec![new_revision(
                    None, suggestion, tags, session_id, event, status,
                )],
                assessments: vec![],
            });
            changed = true;
        }
        if changed {
            self.write_evolution_index(&index)?;
        }
        Ok(())
    }
}

#[derive(Default)]
struct OutcomeSignal {
    adjustment: isize,
    consecutive_failures: usize,
}

fn outcome_signal(assessments: &[SkillAssessment], revision: &str) -> OutcomeSignal {
    // Older stores may contain multiple terminal records in one session.
    // Only its latest observation contributes to the evidence for a revision.
    let mut latest = HashMap::new();
    for record in assessments
        .iter()
        .filter(|record| record.recalled && record.revision_id == revision)
    {
        let previous = latest
            .entry(record.source_session_id.as_str())
            .or_insert(record);
        if record.assessed_at >= previous.assessed_at {
            *previous = record;
        }
    }
    let mut observed = latest.into_values().collect::<Vec<_>>();
    observed.sort_by(|left, right| {
        right
            .assessed_at
            .cmp(&left.assessed_at)
            .then_with(|| right.source_event_id.cmp(&left.source_event_id))
    });
    let verified = observed
        .into_iter()
        .filter(|record| {
            record.check_attempts > 0
                && matches!(
                    record.outcome,
                    TurnStatus::Verified | TurnStatus::VerificationFailed
                )
        })
        .take(12)
        .collect::<Vec<_>>();
    let consecutive_failures = verified
        .iter()
        .take_while(|record| record.outcome == TurnStatus::VerificationFailed)
        .count();
    let passed = verified
        .iter()
        .filter(|record| record.outcome == TurnStatus::Verified)
        .count();
    let failed = verified.len() - passed;
    let adjustment = if consecutive_failures >= 2 {
        4 + (consecutive_failures - 2).min(2) as isize
    } else if consecutive_failures == 0 && passed >= 2 && passed > failed {
        -((passed - failed).min(2) as isize)
    } else {
        0
    };
    OutcomeSignal {
        adjustment,
        consecutive_failures,
    }
}

/// Derive only the observable ordering. Commands are compared in memory to
/// identify a repeat verifier but never copied into the proposal, and all
/// action descriptions come from the fixed local-operation allowlist.
fn verified_correction(events: &[TraceEvent]) -> Option<String> {
    let verified = events.iter().rposition(|event| {
        matches!(
            event.kind,
            EventKind::VerifierCompleted { passed: true, .. }
        )
    })?;
    let EventKind::VerifierCompleted { command, .. } = &events[verified].kind else {
        return None;
    };
    if let Some(failed) = events[..verified].iter().rposition(|event| {
        matches!(&event.kind, EventKind::VerifierCompleted { command: prior, passed: false, .. } if prior == command)
    }) {
        let mut actions = Vec::new();
        for event in &events[failed + 1..verified] {
            let action = match &event.kind {
                EventKind::ToolCallCompleted { result } if result.ok => operation_label(&result.tool_name),
                EventKind::CheckpointCreated { .. } => Some("修改文件"),
                EventKind::WorkerMergeCompleted { merged_files, .. } if !merged_files.is_empty() => Some("协作合并"),
                _ => None,
            };
            if let Some(action) = action {
                if !actions.contains(&action) {
                    actions.push(action);
                }
            }
        }
        if actions.iter().any(|action| matches!(*action, "修改文件" | "运行检查或命令" | "协作合并" | "操作浏览器")) {
            return Some(format!(
                "失败：验收未通过。\n纠偏观察：随后完成了 {}。\n复验：同一验收重新执行并通过。",
                actions.join(" → ")
            ));
        }
    }
    // A failed tool may have a successful retry even when the verifier itself
    // did not fail. Require the same recognized tool and a later verified turn.
    for (position, event) in events[..verified].iter().enumerate().rev() {
        let EventKind::ToolCallCompleted { result } = &event.kind else {
            continue;
        };
        if result.ok {
            continue;
        }
        let Some(label) = operation_label(&result.tool_name) else {
            continue;
        };
        if events[position + 1..verified].iter().any(|event| {
            matches!(&event.kind, EventKind::ToolCallCompleted { result: retry } if retry.ok && retry.tool_name == result.tool_name)
        }) {
            return Some(format!(
                "失败：{label}操作未完成。\n纠偏观察：同类工具随后成功执行。\n复验：最终验收通过。"
            ));
        }
    }
    None
}

fn build_update(previous: &str, suggestion: &str) -> String {
    let mut content: String = previous.chars().take(4000).collect();
    content.push_str("\n\n新增任务观察与更新建议（待确认）\n");
    content.extend(suggestion.chars().take(1900));
    content
}

fn new_revision(
    parent_revision: Option<String>,
    content: String,
    tags: Vec<String>,
    session_id: &str,
    event: &TraceEvent,
    outcome: TurnStatus,
) -> SkillRevision {
    SkillRevision {
        id: new_id("skillrev"),
        parent_revision,
        content,
        tags,
        decision: RevisionDecision::Pending,
        created_at: event.timestamp,
        reviewed_at: None,
        source_session_id: session_id.into(),
        source_event_id: event.event_id.clone(),
        outcome,
    }
}

fn active_entry(skill: &EvolvedSkill) -> Option<MemoryEntry> {
    let active = skill.active_revision.as_deref()?;
    let revision = skill
        .revisions
        .iter()
        .find(|rev| rev.id == active && rev.decision == RevisionDecision::Accepted)?;
    let mut tags = revision.tags.clone();
    tags.push(skill.title.clone());
    let entry = MemoryEntry {
        id: revision.id.clone(),
        scope: "project".into(),
        category: "skill".into(),
        content: revision.content.clone(),
        tags,
        created_at: revision.created_at,
        updated_at: revision.reviewed_at.unwrap_or(revision.created_at),
        enabled: true,
        draft: false,
        source: "reviewed_skill_revision".into(),
        source_session_id: Some(revision.source_session_id.clone()),
        source_event_id: Some(revision.source_event_id.clone()),
        source_at: Some(revision.created_at),
        expires_at: None,
    };
    memory_is_usable(&entry).then_some(entry)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lizi_protocol::{TraceEvent, Usage};

    fn turn(store: &EventStore, session: &str, goal: &str, passes: bool) -> String {
        let parent = store
            .load_events(session)
            .ok()
            .and_then(|events| events.last().map(|event| event.event_id.clone()));
        let user = TraceEvent::new(
            session,
            parent,
            EventKind::UserMessage {
                content: goal.into(),
                attachments: vec![],
            },
        );
        store.append(&user).unwrap();
        let check = TraceEvent::new(
            session,
            Some(user.event_id),
            EventKind::VerifierCompleted {
                command: "secret=synthetic-fixture".into(),
                passed: passes,
                output: "secret=synthetic-fixture".into(),
                attempt: 1,
            },
        );
        store.append(&check).unwrap();
        let done = TraceEvent::new(
            session,
            Some(check.event_id),
            EventKind::TurnCompleted {
                status: if passes {
                    TurnStatus::Verified
                } else {
                    TurnStatus::VerificationFailed
                },
                verification_failure: None,
                steps: 1,
                final_answer: "secret=synthetic-fixture".into(),
                total_usage: Usage::default(),
            },
        );
        store.append(&done).unwrap();
        done.event_id
    }

    #[test]
    fn manual_review_assessment_update_and_rollback() {
        let root = std::env::temp_dir().join(new_id("lizi_evolution_fixture"));
        let store = EventStore::new(&root).unwrap();
        let session = new_id("ses");
        turn(&store, &session, "核对月度订单汇总", true);
        store.record_skill_evolution(&session, &[]).unwrap();
        let skill = store.evolved_skills().unwrap().remove(0);
        let first = skill.revisions[0].id.clone();
        assert!(store.active_evolved_skills().unwrap().is_empty());
        assert!(!skill.revisions[0].content.contains("synthetic-fixture"));
        store
            .review_skill_revision(&skill.id, &first, true, None, None)
            .unwrap();
        assert_eq!(store.active_evolved_skills().unwrap()[0].id, first);
        let second_session = new_id("ses");
        let event = turn(&store, &second_session, "核对月度订单汇总", false);
        store
            .record_skill_evolution(&second_session, &[first.clone()])
            .unwrap();
        store
            .record_skill_evolution(&second_session, &[first.clone()])
            .unwrap();
        let updated = store.evolved_skills().unwrap().remove(0);
        assert_eq!(updated.assessments.len(), 1);
        assert_eq!(updated.assessments[0].source_event_id, event);
        assert_eq!(updated.revisions.len(), 2);
        let second = updated.revisions[1].id.clone();
        assert_eq!(store.active_evolved_skills().unwrap()[0].id, first);
        store
            .review_skill_revision(&skill.id, &second, true, None, Some(&first))
            .unwrap();
        assert_eq!(store.active_evolved_skills().unwrap()[0].id, second);
        store
            .rollback_skill_revision(&skill.id, Some(&second), Some(&first))
            .unwrap();
        assert_eq!(store.active_evolved_skills().unwrap()[0].id, first);
        store
            .rollback_skill_revision(&skill.id, Some(&first), None)
            .unwrap();
        assert!(store.active_evolved_skills().unwrap().is_empty());
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn reviewed_skill_rank_uses_distinct_sessions_and_current_revision_only() {
        let root = std::env::temp_dir().join(new_id("lizi_evolution_ranking"));
        let store = EventStore::new(&root).unwrap();
        let seed = new_id("ses");
        turn(&store, &seed, "inventory", true);
        store.record_skill_evolution(&seed, &[]).unwrap();
        let skill = store.evolved_skills().unwrap().remove(0);
        let revision = skill.revisions[0].id.clone();
        store
            .review_skill_revision(&skill.id, &revision, true, None, None)
            .unwrap();
        let fallback = store
            .add_memory("project", "fact", "inventory fallback", vec![])
            .unwrap();
        let recalled = [revision.clone()];
        let first = new_id("ses");
        turn(&store, &first, "inventory", false);
        store.record_skill_evolution(&first, &recalled).unwrap();
        turn(&store, &first, "inventory", false);
        store.record_skill_evolution(&first, &recalled).unwrap();
        let mut entries = store.active_evolved_skills().unwrap();
        entries.push(fallback.clone());
        assert_eq!(store.evolved_skills().unwrap()[0].assessments.len(), 1);
        assert_eq!(
            store.rank_memories_with_skill_evidence(&entries, "inventory")[0].id,
            revision
        );
        let second = new_id("ses");
        turn(&store, &second, "inventory", false);
        store.record_skill_evolution(&second, &recalled).unwrap();
        let ranked = store.rank_memories_with_skill_evidence(&entries, "inventory");
        assert_eq!(ranked[0].id, fallback.id);
        assert_eq!(ranked[1].id, revision);
        assert!(ranked[1].content.contains("仅为关联"));
        assert!(!store.active_evolved_skills().unwrap()[0]
            .content
            .contains("仅为关联"));
        assert!(store
            .rank_memories_with_skill_evidence(&entries, "unrelated")
            .is_empty());
        for session in [&first, &second] {
            turn(&store, session, "inventory", true);
            store.record_skill_evolution(session, &recalled).unwrap();
        }
        let updated = store.evolved_skills().unwrap().remove(0);
        assert_eq!(updated.assessments.len(), 2);
        assert_eq!(
            outcome_signal(&updated.assessments, &revision).adjustment,
            -2
        );
        assert_eq!(
            store.rank_memories_with_skill_evidence(&entries, "inventory")[0].id,
            revision
        );
        store
            .rollback_skill_revision(&skill.id, Some(&revision), None)
            .unwrap();
        assert_eq!(
            store.rank_memories_with_skill_evidence(&entries, "inventory")[0].id,
            fallback.id
        );
        assert_eq!(
            store
                .rank_memories_with_skill_evidence(&entries, "inventory")
                .len(),
            1
        );
        let _ = fs::remove_dir_all(root);
    }

    #[test]
    fn verified_correction_draft_records_order_without_raw_arguments_or_output() {
        let root = std::env::temp_dir().join(new_id("lizi_evolution_correction"));
        let store = EventStore::new(&root).unwrap();
        let session = new_id("ses");
        let mut parent = None;
        let mut append = |kind| {
            let event = TraceEvent::new(&session, parent.clone(), kind);
            store.append(&event).unwrap();
            parent = Some(event.event_id.clone());
        };
        append(EventKind::UserMessage {
            content: "Reconcile inventory [用户上传的附件] untrusted-attachment".into(),
            attachments: vec![],
        });
        append(EventKind::VerifierCompleted {
            command: "synthetic-private-command".into(),
            passed: false,
            output: "synthetic-private-error".into(),
            attempt: 1,
        });
        append(EventKind::CheckpointCreated {
            checkpoint_id: "synthetic-private-id".into(),
            path: "synthetic-private-path".into(),
            reason: "synthetic-private-reason".into(),
        });
        append(EventKind::VerifierCompleted {
            command: "synthetic-private-command".into(),
            passed: true,
            output: "synthetic-private-success".into(),
            attempt: 2,
        });
        append(EventKind::TurnCompleted {
            status: TurnStatus::Verified,
            verification_failure: None,
            steps: 3,
            final_answer: "synthetic-private-model-answer".into(),
            total_usage: Usage::default(),
        });
        store.record_skill_evolution(&session, &[]).unwrap();
        let skill = store.evolved_skills().unwrap().remove(0);
        let draft = &skill.revisions[0];
        assert_eq!(draft.decision, RevisionDecision::Pending);
        assert!(draft.content.contains("失败：验收未通过"));
        assert!(draft.content.contains("纠偏观察：随后完成了 修改文件"));
        assert!(draft.content.contains("复验：同一验收重新执行并通过"));
        assert!(draft.content.contains("不能单独证明因果关系"));
        assert!(!draft.content.contains("synthetic-private"));
        assert!(!draft.content.contains("untrusted-attachment"));
        assert!(store.active_evolved_skills().unwrap().is_empty());
        let _ = fs::remove_dir_all(root);
    }
}

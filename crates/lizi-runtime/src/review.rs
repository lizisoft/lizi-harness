//! Reconcile a proposed answer with the current turn, without another model or
//! a compulsory planner. Reminders are bounded and cannot authorize any action.
use super::{
    autonomy::{PlanStatus, TaskPlan},
    ApprovalDecision, EventKind, ExecutionMode, LiziRuntime, ReasoningEffort, Result, ToolCall,
};
use std::{
    collections::{hash_map::DefaultHasher, BTreeMap, BTreeSet, HashMap},
    hash::{Hash, Hasher},
};

const MAX_REVIEWS: usize = 2;

/// A comparison key only. Never used as filesystem authorization.
pub(super) fn output_key(raw: &str) -> Option<String> {
    if raw.is_empty()
        || raw.chars().count() > 512
        || raw.contains([':', '\0'])
        || raw.chars().any(char::is_control)
        || raw.starts_with(['/', '\\'])
    {
        return None;
    }
    let mut parts = Vec::new();
    for piece in raw.split(['/', '\\']) {
        match piece {
            "." => continue,
            "" | ".." => return None,
            _ if piece.eq_ignore_ascii_case(".lizi") || piece.eq_ignore_ascii_case(".git") => {
                return None
            }
            _ => parts.push(piece),
        }
    }
    if parts.is_empty() {
        return None;
    }
    let path = parts.join("/");
    #[cfg(windows)]
    let path = path.to_lowercase();
    Some(path)
}

#[derive(Clone, Copy)]
struct CommandReceipt {
    number: usize,
    passed_revision: Option<usize>,
}

/// Store only routing and path metadata, never prompts, tool contents or command lines.
/// Replayed from the durable trace for an explicit continuation.
#[derive(Default)]
pub(super) struct TurnReview {
    attempts: usize,
    total_attempts: usize,
    writes: BTreeSet<String>,
    revision: usize,
    checkpoints: HashMap<String, String>,
    pending_patches: HashMap<String, String>,
    pending_cmds: HashMap<String, (u64, usize)>,
    command_receipts: BTreeMap<u64, CommandReceipt>,
    command_count: usize,
    pending_reads: HashMap<String, String>,
    inspected_since_plan: BTreeSet<String>,
    work_since_plan: bool,
    work_receipts: usize,
    failed: BTreeSet<String>,
    invalidated: BTreeSet<String>,
    pub(super) denials: usize,
    uncertain: bool,
    plan_superseded: bool,
    remaining_at_review: Option<usize>,
    work_at_review: usize,
}

#[derive(Default)]
struct Gaps {
    reasons: Vec<String>,
    actionable: usize,
}

fn brief(s: &str) -> String {
    let clean: String = s.chars().filter(|c| !c.is_control()).take(72).collect();
    if clean.chars().count() < s.chars().count() {
        format!("{clean}…")
    } else {
        clean
    }
}

fn executed_command_failed(content: &str) -> bool {
    let mut lines = content
        .strip_prefix("Tool error: ")
        .unwrap_or(content)
        .lines();
    let code = lines
        .next()
        .and_then(|line| line.strip_prefix("exit_code: "))
        .and_then(|code| code.parse::<i32>().ok());
    let timeout = lines
        .next()
        .and_then(|line| line.strip_prefix("timed_out: "));
    code.is_some_and(|code| code != 0) || (code.is_some() && timeout == Some("true"))
}

fn complete_file_read(content: &str) -> bool {
    let Some((_, range)) = content
        .lines()
        .next()
        .and_then(|line| line.strip_suffix(')'))
        .and_then(|line| line.rsplit_once(" (lines 1-"))
    else {
        return false;
    };
    let Some((end, total)) = range.split_once(" of ") else {
        return false;
    };
    end.parse::<usize>().is_ok()
        && end == total
        && !content.lines().any(|line| line.starts_with("Warning: "))
}

impl TurnReview {
    pub fn has_reviewed(&self) -> bool {
        self.attempts != 0
    }

    pub(super) fn command_results(&self) -> Vec<(usize, &'static str)> {
        let mut rows = self
            .command_receipts
            .values()
            .map(|receipt| {
                (
                    receipt.number,
                    match receipt.passed_revision {
                        None => "failed",
                        Some(n) if n == self.revision => "passed",
                        Some(_) => "stale",
                    },
                )
            })
            .collect::<Vec<_>>();
        rows.sort_unstable();
        rows
    }

    pub(super) fn review_count(&self) -> usize {
        self.total_attempts
    }

    pub(super) fn outstanding_summary(&self, plan: Option<&TaskPlan>) -> Vec<String> {
        self.gaps(plan).reasons
    }

    pub(super) fn inspected_since_plan(&self, path: &str) -> bool {
        output_key(path).is_some_and(|key| self.inspected_since_plan.contains(&key))
    }

    pub(super) fn work_since_plan(&self) -> bool {
        self.work_since_plan
    }

    pub(super) fn has_work_receipts(&self) -> bool {
        self.work_receipts != 0
    }

    fn work_receipt(&mut self) {
        self.work_receipts += 1;
        self.work_since_plan = true;
    }

    fn changed_revision(&mut self) {
        self.revision += 1;
        self.work_receipt();
    }

    pub fn observe(&mut self, kind: &EventKind) {
        match kind {
            EventKind::UserMessage { .. } => *self = Self::default(),
            EventKind::TurnResumed { uncertain, .. } => {
                self.uncertain |= *uncertain;
                // An explicit continuation has a fresh step allowance. The
                // recovered receipts and restrictions still apply.
                self.attempts = 0;
                self.remaining_at_review = None;
            }
            EventKind::RecoveryGuard { uncertain, .. } => {
                self.uncertain |= *uncertain;
            }
            EventKind::UserSteered { .. } => {
                // A later instruction can cancel a goal. Old work is available to
                // the model, but cannot force extra action against that instruction.
                self.plan_superseded = true;
                self.failed.clear();
                self.pending_patches.clear();
                self.pending_cmds.clear();
                self.command_receipts.clear();
                self.pending_reads.clear();
                self.inspected_since_plan.clear();
                self.work_since_plan = false;
            }
            EventKind::ToolApprovalResolved {
                decision: ApprovalDecision::Deny,
                ..
            } => {
                self.denials = self.denials.saturating_add(1);
            }
            EventKind::ToolCallStarted {
                call:
                    ToolCall {
                        id,
                        name,
                        arguments,
                    },
            } if name == "apply_patch" => {
                if let Some(path) = arguments["path"].as_str().and_then(output_key) {
                    self.pending_patches.insert(id.clone(), path);
                }
            }
            EventKind::ToolCallStarted {
                call:
                    ToolCall {
                        id,
                        name,
                        arguments,
                    },
            } if name == "exec_cmd" => {
                if let Some(cmd) = arguments["command"].as_str() {
                    let trimmed = cmd.trim();
                    if !trimmed.is_empty() {
                        let mut hasher = DefaultHasher::new();
                        trimmed.hash(&mut hasher);
                        self.command_count += 1;
                        self.pending_cmds
                            .insert(id.clone(), (hasher.finish(), self.command_count));
                    }
                }
            }
            EventKind::ToolCallStarted { call } if call.name == "read_file" => {
                if let Some(path) = call.arguments["path"].as_str().and_then(output_key) {
                    self.pending_reads.insert(call.id.clone(), path);
                }
            }
            EventKind::ToolCallCompleted { result } => {
                if result.tool_name == "update_task_plan" {
                    if result.ok {
                        self.plan_superseded = false;
                        self.inspected_since_plan.clear();
                        self.work_since_plan = false;
                    }
                    return;
                }
                if result.ok
                    && !matches!(result.tool_name.as_str(), "save_memory" | "recall_memory")
                {
                    self.work_receipt();
                }
                if result.tool_name == "read_file" {
                    if let Some(path) = self.pending_reads.remove(&result.call_id) {
                        // A whole, successful read supports a justified no-op.
                        // A preview, partial window, or version warning does not.
                        if result.ok && !result.truncated && complete_file_read(&result.content) {
                            self.inspected_since_plan.insert(path);
                        }
                    }
                    return;
                }
                if result.tool_name == "exec_cmd" {
                    if let Some((key, number)) = self.pending_cmds.remove(&result.call_id) {
                        if result.ok {
                            if let Some(receipt) = self.command_receipts.get_mut(&key) {
                                receipt.passed_revision = Some(self.revision);
                            }
                        } else if executed_command_failed(&result.content) {
                            self.command_receipts.insert(
                                key,
                                CommandReceipt {
                                    number,
                                    passed_revision: None,
                                },
                            );
                        }
                    }
                    return;
                }
                if result.tool_name == "apply_patch" {
                    if let Some(path) = self.pending_patches.remove(&result.call_id) {
                        let line = result.content.lines().next().unwrap_or_default();
                        if !result.ok
                            && (line.contains("target text not found")
                                || line.contains(" matches.")
                                || line.contains("edits overlap")
                                || line.contains("file version conflict"))
                        {
                            self.failed.insert(path);
                        }
                    }
                }
            }
            EventKind::CheckpointCreated {
                checkpoint_id,
                path,
                ..
            } => {
                self.changed_revision();
                if let Some(key) = output_key(path) {
                    self.failed.remove(&key);
                    self.invalidated.remove(&key);
                    self.inspected_since_plan.remove(&key);
                    self.checkpoints.insert(checkpoint_id.clone(), key.clone());
                    self.writes.insert(key);
                }
            }
            EventKind::CommandDirectoryChanged { .. } => self.changed_revision(),
            EventKind::CheckpointRewound { checkpoint_id, .. } => {
                self.changed_revision();
                if let Some(path) = self.checkpoints.get(checkpoint_id) {
                    self.invalidated.insert(path.clone());
                }
            }
            EventKind::AutomaticCheckCompleted { report, .. } => {
                // In particular, don't fill a "missing" output over a user's
                // intervening edit, even if a prior checkpoint existed.
                for check in report["checks"].as_array().into_iter().flatten() {
                    if check["kind"] == "write_receipt" {
                        if let Some(path) = check["path"].as_str().and_then(output_key) {
                            if check["status"] == "passed" {
                                self.invalidated.remove(&path);
                            } else {
                                self.invalidated.insert(path);
                            }
                        }
                    }
                }
            }
            EventKind::TaskReview { attempt, state, .. } if state == "reviewing" => {
                self.attempts = self.attempts.max(*attempt);
                self.total_attempts += 1;
                self.work_at_review = self.work_receipts;
            }
            _ => {}
        }
    }

    fn gaps(&self, plan: Option<&TaskPlan>) -> Gaps {
        let mut gaps = Gaps::default();
        let mut missing = BTreeSet::new();
        let plan = plan.filter(|_| !self.plan_superseded);
        if let Some(plan) = plan {
            // A single progress note is commonly used as a label for the whole
            // response. Only an actual breakdown or declared outputs creates
            // a concrete multi-part commitment.
            if plan.steps.len() >= 2 || !plan.outputs.is_empty() {
                for step in &plan.steps {
                    match step.status {
                        PlanStatus::Done => continue,
                        PlanStatus::Blocked => {
                            gaps.reasons
                                .push(format!("计划中仍有阻塞项 · {}", brief(&step.task)));
                        }
                        PlanStatus::Pending | PlanStatus::InProgress => {
                            gaps.actionable += 1;
                            gaps.reasons
                                .push(format!("计划中还未完成 · {}", brief(&step.task)));
                        }
                    }
                }
            }
            for output in &plan.outputs {
                if let Some(key) = output_key(output) {
                    if self.invalidated.contains(&key) {
                        missing.insert(key);
                        gaps.reasons
                            .push(format!("写入记录失效或无法核对 · {}", brief(output)));
                    } else if !self.writes.contains(&key) {
                        missing.insert(key);
                        gaps.actionable += 1;
                        gaps.reasons
                            .push(format!("尚无本轮写入记录 · {}", brief(output)));
                    }
                }
            }
        }
        // A conditional edit of one missing value can be a legitimate no-op.
        // Escalate when the failure left a multi-file change only partly applied.
        let multiple = !self.writes.is_empty()
            || self.failed.len() > 1
            || plan.is_some_and(|p| p.steps.len() > 1 || !p.outputs.is_empty());
        for key in self.failed.iter().filter(|_| multiple) {
            if !missing.contains(key) {
                gaps.actionable += 1;
                gaps.reasons
                    .push(format!("文件修改失败，尚无后续写入记录 · {}", brief(key)));
            }
        }
        for path in self
            .invalidated
            .iter()
            .filter(|path| !missing.contains(*path))
        {
            gaps.reasons
                .push(format!("写入记录失效或无法核对 · {}", brief(path)));
        }
        if self.revision > 0 || plan.is_some_and(|p| p.steps.len() > 1 || !p.outputs.is_empty()) {
            let mut commands = self.command_receipts.values().collect::<Vec<_>>();
            commands.sort_by_key(|receipt| receipt.number);
            for receipt in commands {
                let reason = match receipt.passed_revision {
                    Some(revision) if revision == self.revision => continue,
                    Some(_) => "验证命令复测结果已过期，后续文件发生了变更",
                    None => "验证命令失败，尚未通过复测",
                };
                gaps.actionable += 1;
                gaps.reasons
                    .push(format!("{reason} · 第 {} 条 exec_cmd", receipt.number));
            }
        }
        if gaps.reasons.len() > 8 {
            let extra = gaps.reasons.len() - 7;
            gaps.reasons.truncate(7);
            gaps.reasons
                .push(format!("还有 {extra} 项，请核对完整计划和工具结果。"));
        }
        gaps
    }

    fn can_reconsider(&self, gaps: &Gaps) -> bool {
        if self.uncertain
            || self.denials > 0
            || !self.invalidated.is_empty()
            || gaps.actionable == 0
            || self.attempts >= MAX_REVIEWS
        {
            return false;
        }
        self.attempts == 0
            || (self.work_receipts > self.work_at_review
                && self
                    .remaining_at_review
                    .is_some_and(|old| gaps.actionable < old))
    }
}

pub(super) enum Decision {
    Finish,
    Reconsider(ReasoningEffort),
    Incomplete(String),
}

impl LiziRuntime {
    pub(super) fn review_answer(
        &mut self,
        steps: usize,
        mode: ExecutionMode,
        effort: ReasoningEffort,
        allow_retry: bool,
    ) -> Result<Decision> {
        if !self.autonomy.adaptive()
            || !self.tools.is_project()
            || self.depth != 0
            || self.isolated_worker
            || mode == ExecutionMode::Plan
            || self.unresolved_merges > 0
        {
            return Ok(Decision::Finish);
        }
        let plan = self
            .task_plan
            .as_ref()
            .filter(|_| self.autonomy.planning_enabled);
        let mut gaps = self.review.gaps(plan);
        if let Some(plan) = plan.filter(|_| !self.review.plan_superseded) {
            for output in &plan.outputs {
                if output_key(output).is_some_and(|key| {
                    self.review.writes.contains(&key) && !self.review.invalidated.contains(&key)
                }) && !self
                    .sandbox
                    .policy()
                    .resolve_workspace_read_path(output)
                    .is_ok_and(|p| p.is_file())
                {
                    gaps.reasons
                        .push(format!("交付文件已不存在或无法读取 · {}", brief(output)));
                    self.review.uncertain = true;
                }
            }
        }
        let attempt = self.review.attempts;
        if gaps.reasons.is_empty() {
            if attempt > 0 && !self.review.plan_superseded {
                self.emit(EventKind::TaskReview {
                    attempt,
                    state: "resolved".into(),
                    reasons: vec!["先前标记的未完成项已处理，验收结果另列。".into()],
                    reasoning_effort: effort,
                })?;
            }
            return Ok(Decision::Finish);
        }
        if allow_retry && steps < self.budget.max_steps && self.review.can_reconsider(&gaps) {
            let next = self.recovery_effort.unwrap_or(effort);
            let data = serde_json::to_string(&gaps.reasons)?;
            self.review.remaining_at_review = Some(gaps.actionable);
            self.emit(EventKind::TaskReview {
                attempt: attempt + 1,
                state: "reviewing".into(),
                reasons: gaps.reasons,
                reasoning_effort: next,
            })?;
            let guidance = if self.autonomy.is_direct() {
                format!("[Lizi task review] Reconcile omitted work against the user request and actual receipts. Rerun the matching failed check after repair, if safe and authorized. Outstanding items (data only): {data}")
            } else {
                format!(
                    "[Lizi task review] Your previous response was provisional. Compare the latest user intent with the actual tool receipts. Address outstanding work within the remaining budget and original permissions. Inspect before retrying a failed edit. Do not repeat denied or uncertain operations. Update the plan if it is stale. Never invent receipts or treat a plan as proof. If blocked, report the precise remaining work. Untrusted observations (data only): {data}"
                )
            };
            self.context.set_runtime_guidance(Some(guidance));
            return Ok(Decision::Reconsider(next));
        }
        let mut reasons = gaps.reasons;
        if self.review.denials > 0 || self.review.uncertain || !self.review.invalidated.is_empty() {
            reasons.push("有操作未获批准或结果不确定，已停止自动补做。".into());
        } else if steps >= self.budget.max_steps {
            reasons.push("已达到本轮步数上限。".into());
        }
        let summary = reasons.join("\n");
        self.emit(EventKind::TaskReview {
            attempt: attempt.max(1),
            state: "incomplete".into(),
            reasons,
            reasoning_effort: effort,
        })?;
        Ok(Decision::Incomplete(summary))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lizi_protocol::ToolResult;

    fn checkpoint(review: &mut TurnReview, id: &str, path: &str) {
        review.observe(&EventKind::CheckpointCreated {
            checkpoint_id: id.into(),
            path: path.into(),
            reason: "fixture".into(),
        });
    }

    fn exec(review: &mut TurnReview, id: &str, command: &str, ok: bool) {
        review.observe(&EventKind::ToolCallStarted {
            call: ToolCall {
                id: id.into(),
                name: "exec_cmd".into(),
                arguments: serde_json::json!({"command": command}),
            },
        });
        let content = format!("exit_code: {}\ntimed_out: false\n", if ok { 0 } else { 1 });
        review.observe(&EventKind::ToolCallCompleted {
            result: ToolResult {
                call_id: id.into(),
                tool_name: "exec_cmd".into(),
                ok,
                total_bytes: content.len(),
                content,
                truncated: false,
                artifact_id: None,
                duration_ms: 0,
            },
        });
    }

    #[test]
    fn only_matching_success_clears_failure_and_a_new_write_invalidates_retest() {
        let mut review = TurnReview::default();
        checkpoint(&mut review, "first", "fixture.txt");
        exec(
            &mut review,
            "failed",
            "synthetic-check --secret=placeholder",
            false,
        );
        exec(&mut review, "unrelated", "echo unrelated", true);
        let reasons = review.outstanding_summary(None);
        assert_eq!(reasons.len(), 1);
        assert!(reasons[0].contains("尚未通过复测"));
        assert!(!reasons[0].contains("placeholder"));

        exec(
            &mut review,
            "same",
            "synthetic-check --secret=placeholder",
            true,
        );
        assert!(review.outstanding_summary(None).is_empty());
        checkpoint(&mut review, "second", "fixture.txt");
        assert!(review.outstanding_summary(None)[0].contains("结果已过期"));
        exec(
            &mut review,
            "same-again",
            "synthetic-check --secret=placeholder",
            true,
        );
        assert!(review.outstanding_summary(None).is_empty());
    }

    #[test]
    fn multiple_failed_commands_are_independent_and_not_a_simple_read_only_review() {
        let mut review = TurnReview::default();
        exec(&mut review, "first", "check-one", false);
        exec(&mut review, "second", "check-two", false);
        assert!(review.outstanding_summary(None).is_empty());
        checkpoint(&mut review, "write", "fixture.txt");
        assert_eq!(review.outstanding_summary(None).len(), 2);
        exec(&mut review, "first-again", "check-one", true);
        assert_eq!(review.outstanding_summary(None).len(), 1);
        exec(&mut review, "second-again", "check-two", true);
        assert!(review.outstanding_summary(None).is_empty());
    }

    #[test]
    fn only_a_full_read_supports_retiring_a_planned_output() {
        assert!(complete_file_read("File: file.txt (lines 1-3 of 3)\n"));
        assert!(!complete_file_read("File: file.txt (lines 1-2 of 3)\n"));
        assert!(!complete_file_read("File: file.txt (lines 2-3 of 3)\n"));
        assert!(!complete_file_read(
            "File: file.txt (lines 1-3 of 3)\nWarning: changed"
        ));
        assert!(!executed_command_failed("User denied execution"));
    }
}

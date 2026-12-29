use super::{
    json, review::TurnReview, EventKind, LiziRuntime, ToolCall, ToolResult, ToolSpec, TraceEvent,
};
use serde::{Deserialize, Serialize};
use std::collections::{hash_map::DefaultHasher, HashMap, HashSet};
use std::hash::{Hash, Hasher};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AutonomyMode {
    Basic,
    #[default]
    Adaptive,
    /// Strong-model mode: minimal runtime guidance and no micro-window pauses,
    /// keeping hard budgets, approvals, isolation, checks, and repeat guards.
    Direct,
}

/// Scheduling preferences. The caller's BudgetConfig remains the hard limit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AutonomyConfig {
    pub mode: AutonomyMode,
    pub initial_steps: usize,
    pub step_extension: usize,
    pub max_repeated_failures: usize,
    pub max_verification_attempts: usize,
    pub max_parallel_workers: usize,
    pub max_subagent_depth: usize,
    pub planning_enabled: bool,
    pub semantic_compaction: bool,
}

impl Default for AutonomyConfig {
    fn default() -> Self {
        Self {
            mode: AutonomyMode::Adaptive,
            initial_steps: 8,
            step_extension: 4,
            max_repeated_failures: 4,
            max_verification_attempts: 5,
            max_parallel_workers: 8,
            max_subagent_depth: 2,
            planning_enabled: true,
            semantic_compaction: true,
        }
    }
}

impl AutonomyConfig {
    pub fn basic() -> Self {
        Self {
            mode: AutonomyMode::Basic,
            ..Default::default()
        }
    }

    pub fn direct() -> Self {
        Self {
            mode: AutonomyMode::Direct,
            ..Default::default()
        }
    }

    pub(super) fn normalized(mut self) -> Self {
        self.initial_steps = self.initial_steps.max(1);
        self.step_extension = self.step_extension.max(1);
        self.max_repeated_failures = self.max_repeated_failures.clamp(2, 8);
        self.max_verification_attempts = self.max_verification_attempts.clamp(1, 10);
        self.max_parallel_workers = self.max_parallel_workers.clamp(1, 8);
        self.max_subagent_depth = self.max_subagent_depth.clamp(1, 3);
        self
    }

    pub(super) fn adaptive(&self) -> bool {
        self.mode != AutonomyMode::Basic
    }

    pub fn is_direct(&self) -> bool {
        self.mode == AutonomyMode::Direct
    }

    pub(super) fn verification_attempts(&self) -> usize {
        if self.adaptive() {
            self.max_verification_attempts
        } else {
            2
        }
    }

    pub(super) fn repeated_failures(&self) -> usize {
        if self.adaptive() {
            self.max_repeated_failures
        } else {
            2
        }
    }

    pub(super) fn worker_limit(&self) -> usize {
        if self.adaptive() {
            self.max_parallel_workers
        } else {
            8
        }
    }

    pub(super) fn depth_limit(&self) -> usize {
        if self.adaptive() {
            self.max_subagent_depth
        } else {
            super::MAX_SUBAGENT_DEPTH
        }
    }
}

/// Observe actual tool receipts, independent of claims in assistant text.
/// A soft allowance grows when the latest window yields novel information.
/// A stale window gets one corrective step before stopping.
#[derive(Default)]
pub(super) struct StepProgress {
    limit: usize,
    hard_limit: usize,
    adaptive: bool,
    direct: bool,
    extension: usize,
    window_progress: bool,
    step_had_progress: bool,
    stale_steps: usize,
    grace_used: bool,
    seen: HashSet<u64>,
    calls: HashMap<String, u64>,
}

pub(super) enum StepDecision {
    Proceed,
    Extended(usize),
    Reconsider,
    Stalled,
}

impl StepProgress {
    pub fn start(&mut self, config: &AutonomyConfig, hard_limit: usize) {
        *self = Self {
            limit: if config.adaptive() && !config.is_direct() {
                hard_limit.min(config.initial_steps)
            } else {
                hard_limit
            },
            hard_limit,
            adaptive: config.adaptive(),
            direct: config.is_direct(),
            extension: config.step_extension,
            step_had_progress: true,
            ..Default::default()
        };
    }

    pub fn begin_calls(&mut self, calls: &[ToolCall]) {
        self.calls.clear();
        if !calls.is_empty() && self.direct {
            if !self.step_had_progress {
                self.stale_steps = self.stale_steps.saturating_add(1);
            }
            self.step_had_progress = false;
        }
        for call in calls.iter().filter(|call| call.name != "update_task_plan") {
            let mut hasher = DefaultHasher::new();
            call.name.hash(&mut hasher);
            call.arguments.to_string().hash(&mut hasher);
            self.calls.insert(call.id.clone(), hasher.finish());
        }
    }

    pub fn observe(&mut self, result: &ToolResult) -> bool {
        let Some(call) = self.calls.remove(&result.call_id) else {
            return false;
        };
        let mut hasher = DefaultHasher::new();
        call.hash(&mut hasher);
        result.ok.hash(&mut hasher);
        // Artifact identifiers and previews of long outputs may change between
        // equivalent reads. Do not mistake a fresh artifact ID for progress.
        let body = result
            .content
            .split("\n[Full output: artifact_id=")
            .next()
            .unwrap_or_default();
        let body = result
            .artifact_id
            .as_ref()
            .map_or_else(|| body.to_owned(), |id| body.replace(id, "[artifact]"));
        let body = if result.call_id.is_empty() {
            body
        } else {
            body.replace(&result.call_id, "[call]")
        };
        body.chars().take(1200).for_each(|c| c.hash(&mut hasher));
        if self.seen.insert(hasher.finish()) {
            self.mark_progress();
            true
        } else {
            false
        }
    }

    pub fn mark_progress(&mut self) {
        self.window_progress = true;
        self.step_had_progress = true;
        self.stale_steps = 0;
        self.grace_used = false;
    }

    pub fn next_step(&mut self, taken: usize) -> StepDecision {
        if self.direct {
            if self.stale_steps >= 4 {
                if !self.grace_used {
                    self.grace_used = true;
                    return StepDecision::Reconsider;
                }
                return StepDecision::Stalled;
            }
            return StepDecision::Proceed;
        }
        if taken < self.limit || !self.adaptive {
            return StepDecision::Proceed;
        }
        if self.window_progress {
            self.window_progress = false;
            self.grace_used = false;
            self.limit = self
                .limit
                .saturating_add(self.extension)
                .min(self.hard_limit);
            StepDecision::Extended(self.limit)
        } else if !self.grace_used {
            self.grace_used = true;
            self.limit = self.limit.saturating_add(1).min(self.hard_limit);
            StepDecision::Reconsider
        } else {
            StepDecision::Stalled
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PlanStatus {
    Pending,
    InProgress,
    Done,
    Blocked,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct PlanStep {
    pub(super) id: String,
    pub(super) task: String,
    pub(super) status: PlanStatus,
    #[serde(default)]
    evidence: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct TaskPlan {
    goal: String,
    pub(super) steps: Vec<PlanStep>,
    /// Optional, explicit commitments. Old plans omit this field.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(super) outputs: Vec<String>,
    #[serde(default)]
    revision_reason: String,
}

fn plan_from_call(call: &ToolCall) -> anyhow::Result<TaskPlan> {
    let plan: TaskPlan = serde_json::from_value(call.arguments.clone())?;
    anyhow::ensure!(
        !plan.goal.trim().is_empty() && plan.goal.chars().count() <= 300
            && plan.steps.len() <= 24 && plan.revision_reason.chars().count() <= 400,
        "Plan requires a nonempty goal (up to 300 characters), up to 24 steps and a short revision reason."
    );
    anyhow::ensure!(
        plan.outputs.len() <= 24,
        "At most 24 committed output paths per plan."
    );
    let mut outputs = HashSet::new();
    for item in &plan.outputs {
        let path = super::review::output_key(item);
        anyhow::ensure!(
            path.is_some() && outputs.insert(path),
            "Output paths must be unique relative project files without parent components."
        );
    }
    let mut ids = HashSet::new();
    for step in &plan.steps {
        anyhow::ensure!(
            !step.id.trim().is_empty() && step.id.chars().count() <= 40
                && ids.insert(&step.id)
                && !step.task.trim().is_empty() && step.task.chars().count() <= 300
                && step.evidence.chars().count() <= 300,
            "Each plan step requires a unique ID, task of up to 300 characters and evidence note of up to 300 characters."
        );
    }
    anyhow::ensure!(
        call.arguments.to_string().len() <= 12_000,
        "Plan exceeds the 12KB limit."
    );
    Ok(plan)
}

pub(super) fn plan_spec() -> ToolSpec {
    ToolSpec {
        name: "update_task_plan".into(),
        description: "Optionally record or revise a working plan for complex work or resumption. Supply the complete current plan after changes. Keep stable IDs for unfinished steps even if the approach changes. Mark actual results with concise evidence. Declare files you actually need to write in outputs. Rewriting the plan does not erase outstanding work or failed receipts. Explain a no-op output revision after directly reading that file. Receipt checks never substitute for testing.".into(),
        input_schema: json!({
            "type":"object",
            "properties":{
                "goal":{"type":"string","maxLength":300},
                "steps":{"type":"array","maxItems":24,"items":{
                    "type":"object","properties":{
                        "id":{"type":"string","maxLength":40},
                        "task":{"type":"string","maxLength":300},
                        "status":{"type":"string","enum":["pending","in_progress","done","blocked"]},
                        "evidence":{"type":"string","maxLength":300,"description":"Optional actual receipt, file, or short reason for state"}
                    },"required":["id","task","status"],"additionalProperties":false
                }},
                "outputs":{"type":"array","maxItems":24,"items":{"type":"string","maxLength":512},"description":"Optional project-relative files that must be written in this turn. Omit reads, no-op checks and deletions. Revise if the goal changes."},
                "revision_reason":{"type":"string","maxLength":400,"description":"Explain a change of approach or a no-op supported by a fresh complete read of the retired output"}
            },"required":["goal","steps"],"additionalProperties":false
        }),
    }
}

/// A revision changes the working approach. It cannot erase a concrete
/// commitment by changing labels or claiming completion without new work.
/// A later user instruction resets the plan; a no-op file revision needs a
/// complete successful read of that file and a reason.
fn reconcile_plan(
    mut next: TaskPlan,
    old: Option<&TaskPlan>,
    evidence: &TurnReview,
) -> anyhow::Result<TaskPlan> {
    if let Some(old) = old {
        let multi_part = old.steps.len() >= 2 || !old.outputs.is_empty();
        let requires_receipt =
            !old.outputs.is_empty() || evidence.has_work_receipts() || evidence.has_reviewed();
        if multi_part {
            for previous in old
                .steps
                .iter()
                .filter(|step| step.status != PlanStatus::Done)
            {
                if let Some(step) = next.steps.iter_mut().find(|step| step.id == previous.id) {
                    if step.status == PlanStatus::Done
                        && requires_receipt
                        && !evidence.work_since_plan()
                    {
                        *step = previous.clone();
                    }
                } else {
                    anyhow::ensure!(
                        next.steps.len() < 24,
                        "Combined plan exceeds 24 steps. Keep stable IDs for unfinished work."
                    );
                    next.steps.push(previous.clone());
                }
            }
        }
        let mut seen = next
            .outputs
            .iter()
            .filter_map(|s| super::review::output_key(s))
            .collect::<HashSet<_>>();
        for path in &old.outputs {
            if !next.revision_reason.trim().is_empty() && evidence.inspected_since_plan(path) {
                continue;
            }
            if let Some(key) = super::review::output_key(path) {
                if seen.insert(key) {
                    anyhow::ensure!(next.outputs.len() < 24,
                        "Combined output list exceeds 24 files. Retain outstanding commitments, or inspect a legitimately unnecessary output before revising.");
                    next.outputs.push(path.clone());
                }
            }
        }
    }
    anyhow::ensure!(
        serde_json::to_vec(&next)?.len() <= 12_000,
        "Reconciled plan exceeds the 12KB limit."
    );
    Ok(next)
}

/// The durable result authenticates the plan call. An uncompleted call never
/// changes the recovered plan. A fresh user message starts a new task.
pub(super) fn recover_plan(events: &[TraceEvent]) -> Option<TaskPlan> {
    let mut plan = None;
    let mut pending = HashMap::new();
    let mut evidence = TurnReview::default();
    for event in events {
        match &event.kind {
            EventKind::UserMessage { .. } | EventKind::UserSteered { .. } => {
                plan = None;
                pending.clear();
            }
            EventKind::ToolCallStarted { call } if call.name == "update_task_plan" => {
                if let Ok(proposed) = plan_from_call(call) {
                    pending.insert(call.id.clone(), proposed);
                }
            }
            EventKind::ToolCallCompleted { result } if result.tool_name == "update_task_plan" => {
                if let Some(proposed) = pending.remove(&result.call_id) {
                    if result.ok {
                        if let Ok(merged) = reconcile_plan(proposed, plan.as_ref(), &evidence) {
                            plan = Some(merged);
                        }
                    }
                }
            }
            _ => {}
        }
        evidence.observe(&event.kind);
    }
    plan
}

/// Return the most recent durably acknowledged working plan for the latest turn.
/// Its step statuses are model-reported, not external verification.
pub fn task_plan_from_history(events: &[TraceEvent]) -> Option<serde_json::Value> {
    recover_plan(events).and_then(|plan| serde_json::to_value(plan).ok())
}

impl LiziRuntime {
    pub(super) fn set_task_plan(&mut self, plan: Option<TaskPlan>) {
        self.context
            .set_task_plan(plan.as_ref().and_then(|p| serde_json::to_string(p).ok()));
        self.task_plan = plan;
    }

    pub(super) fn execute_task_plan(&mut self, call: &ToolCall) -> ToolResult {
        let (ok, content) = if !self.autonomy.adaptive()
            || !self.autonomy.planning_enabled
            || self.isolated_worker
        {
            (
                false,
                "Task plan tool is unavailable in this mode.".to_string(),
            )
        } else {
            match plan_from_call(call)
                .and_then(|plan| reconcile_plan(plan, self.task_plan.as_ref(), &self.review))
            {
                Ok(plan) => {
                    self.set_task_plan(Some(plan));
                    (true, "Working plan recorded. Unfinished commitments are retained until supported by actual receipts or a justified revision. Plan status is model-reported and does not replace verification.".to_string())
                }
                Err(error) => (false, format!("Invalid task plan: {error}")),
            }
        };
        ToolResult {
            call_id: call.id.clone(),
            tool_name: call.name.clone(),
            ok,
            total_bytes: content.len(),
            content,
            truncated: false,
            artifact_id: None,
            duration_ms: 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_work_extends_and_stale_work_stops_below_hard_limit() {
        let config = AutonomyConfig {
            initial_steps: 2,
            step_extension: 3,
            ..Default::default()
        };
        let mut tracker = StepProgress::default();
        tracker.start(&config, 20);
        assert!(matches!(tracker.next_step(1), StepDecision::Proceed));
        tracker.mark_progress();
        assert!(matches!(tracker.next_step(2), StepDecision::Extended(5)));
        assert!(matches!(tracker.next_step(5), StepDecision::Reconsider));
        assert!(matches!(tracker.next_step(6), StepDecision::Stalled));

        tracker.start(&AutonomyConfig::basic(), 20);
        assert!(matches!(tracker.next_step(19), StepDecision::Proceed));
    }

    #[test]
    fn output_commitments_survive_status_only_updates_but_accept_revisions() {
        let mut evidence = TurnReview::default();
        let mut call = ToolCall {
            id: "p".into(),
            name: "update_task_plan".into(),
            arguments: json!({
                "goal":"write files","steps":[],"outputs":["docs/api.md"]
            }),
        };
        let initial = plan_from_call(&call).unwrap();
        call.arguments = json!({"goal":"write files","steps":[]});
        let update =
            reconcile_plan(plan_from_call(&call).unwrap(), Some(&initial), &evidence).unwrap();
        assert_eq!(update.outputs, initial.outputs);
        let mut large = update.clone();
        large.outputs = (0..24).map(|i| format!("new-{i}.txt")).collect();
        assert!(reconcile_plan(large, Some(&initial), &evidence).is_err());
        call.arguments["revision_reason"] = json!("The requested document already matches.");
        assert_eq!(
            reconcile_plan(plan_from_call(&call).unwrap(), Some(&initial), &evidence)
                .unwrap()
                .outputs,
            initial.outputs
        );
        evidence.observe(&EventKind::ToolCallStarted {
            call: ToolCall {
                id: "read".into(),
                name: "read_file".into(),
                arguments: json!({"path":"docs/api.md"}),
            },
        });
        let content = "File: docs/api.md (lines 1-1 of 1)\n    1 | Already matches".to_string();
        evidence.observe(&EventKind::ToolCallCompleted {
            result: ToolResult {
                call_id: "read".into(),
                tool_name: "read_file".into(),
                ok: true,
                total_bytes: content.len(),
                content,
                truncated: false,
                artifact_id: None,
                duration_ms: 0,
            },
        });
        assert!(
            reconcile_plan(plan_from_call(&call).unwrap(), Some(&initial), &evidence)
                .unwrap()
                .outputs
                .is_empty()
        );
        for bad in [
            "../outside",
            "a/../file",
            "C:\\outside",
            ".lizi/config.json",
            "/absolute",
            "dir//file",
        ] {
            call.arguments["outputs"] = json!([bad]);
            assert!(plan_from_call(&call).is_err());
        }
        call.arguments["outputs"] = json!(["./a", "a"]);
        assert!(plan_from_call(&call).is_err());
    }

    #[test]
    fn a_plan_rewrite_cannot_erase_unfinished_steps_or_declare_them_done_without_work() {
        let mut call = ToolCall {
            id: "plan".into(),
            name: "update_task_plan".into(),
            arguments: json!({
                "goal":"Update both records",
                "steps":[
                    {"id":"a","task":"Update A","status":"pending"},
                    {"id":"b","task":"Update B","status":"in_progress"}
                ],
                "outputs":["a.txt","b.txt"]
            }),
        };
        let initial = plan_from_call(&call).unwrap();
        call.arguments = json!({
            "goal":"Update one record",
            "steps":[{"id":"a","task":"Update A","status":"done","evidence":"All done"}],
            "outputs":["a.txt"],
            "revision_reason":"Changed scope"
        });
        let revision = reconcile_plan(
            plan_from_call(&call).unwrap(),
            Some(&initial),
            &TurnReview::default(),
        )
        .unwrap();
        assert_eq!(revision.steps, initial.steps);
        assert_eq!(revision.outputs, initial.outputs);
    }

    #[test]
    fn plan_requires_distinct_ids_and_sane_bounds() {
        let mut call = ToolCall {
            id: "plan".into(),
            name: "update_task_plan".into(),
            arguments: json!({"goal":"Fix demo","steps":[{"id":"a","task":"Read source","status":"pending"}]}),
        };
        assert!(plan_from_call(&call).is_ok());
        call.arguments["steps"] = json!([
            {"id":"a","task":"Read source","status":"done"},
            {"id":"a","task":"Run check","status":"pending"}
        ]);
        assert!(plan_from_call(&call).is_err());
    }
}

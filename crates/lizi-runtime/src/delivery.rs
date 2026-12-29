//! Build a bounded delivery receipt from the durable actions of this turn alone.
//! File bodies, commands, prompts and credential material never enter the report.
use super::{
    automatic_check::{receipt_entry, stable_read, Receipt},
    review::output_key,
    ApprovalDecision, EventKind, ExecutionMode, LiziRuntime, Result, TurnOutcome, TurnStatus,
};
use lizi_sandbox::{file_digest, SandboxPolicy};
use serde_json::{json, Value};
use std::{collections::BTreeMap, io::ErrorKind, path::Path};

const MAX_FILES: usize = 48;
const MAX_CHECKS: usize = 24;
const MAX_ITEM: u64 = 8 * 1024 * 1024;
const MAX_TOTAL: u64 = 32 * 1024 * 1024;

#[derive(Default)]
pub(super) struct Delivery {
    paths: BTreeMap<String, (String, String)>,
    verifier: Option<(usize, bool)>,
    automatic: Option<Vec<Value>>,
    browser: Option<bool>,
    declined: usize,
    rewound: bool,
    conflicts: usize,
    review: bool,
    directories: usize,
    earlier_verification: bool,
}

fn check(label: &str, status: &str, detail: &str) -> Value {
    json!({"label":label,"status":status,"detail":detail})
}

impl Delivery {
    fn invalidate(&mut self) {
        self.earlier_verification |=
            self.verifier.take().is_some() || self.automatic.is_some() || self.browser.is_some();
        self.automatic = None;
        self.browser = None;
    }

    pub(super) fn observe(&mut self, event: &EventKind) {
        match event {
            EventKind::UserMessage { .. } => *self = Self::default(),
            EventKind::CheckpointCreated {
                checkpoint_id,
                path,
                ..
            } => {
                self.invalidate();
                let key = output_key(path).unwrap_or_else(|| path.clone());
                self.paths
                    .insert(key, (path.clone(), checkpoint_id.clone()));
            }
            EventKind::CommandDirectoryChanged { .. } => {
                self.invalidate();
                self.directories += 1;
            }
            EventKind::CheckpointRewound { .. } => {
                self.invalidate();
                self.rewound = true;
            }
            EventKind::TurnResumed { .. } => self.invalidate(),
            EventKind::WorkerMergeCompleted { conflicts, .. } => self.conflicts += conflicts.len(),
            EventKind::ToolApprovalResolved {
                decision: ApprovalDecision::Deny,
                ..
            } => self.declined += 1,
            EventKind::VerifierCompleted {
                attempt, passed, ..
            } => self.verifier = Some((*attempt, *passed)),
            EventKind::TaskReview { .. } => self.review = true,
            EventKind::BrowserChecked { report, .. } => self.browser = report["ok"].as_bool(),
            EventKind::AutomaticCheckCompleted { report, .. } => {
                let mut groups = BTreeMap::new();
                for item in report["checks"].as_array().into_iter().flatten() {
                    let label = match item["kind"].as_str().unwrap_or_default() {
                        "write_receipt" | "directory_receipt" => "写入与删除核对",
                        "json" | "json_lines" | "toml" | "xml" | "csv" | "html" | "syntax" => {
                            "格式与语法"
                        }
                        "office" => "文档回读",
                        "coverage" | "limit" => "检查范围",
                        _ => "项目结构与关联检查",
                    };
                    let status = match item["status"].as_str() {
                        Some("passed") => "passed",
                        Some("failed") => "failed",
                        Some("stale") => "stale",
                        _ => "incomplete",
                    };
                    *groups.entry((label, status)).or_insert(0usize) += 1;
                }
                self.automatic = Some(
                    groups
                        .into_iter()
                        .map(|((label, state), count)| {
                            check(label, state, &format!("{count} 项 · 详见本轮文件检查"))
                        })
                        .collect(),
                );
            }
            _ => {}
        }
    }
    fn meaningful(&self) -> bool {
        !self.paths.is_empty()
            || self.directories > 0
            || self.verifier.is_some()
            || self.declined > 0
            || self.conflicts > 0
            || self.review
            || self.automatic.is_some()
    }
}

fn confirm_file(
    policy: &SandboxPolicy,
    root: &Path,
    path: &str,
    id: &str,
    remaining: &mut u64,
) -> (&'static str, &'static str) {
    let Ok(entry) = receipt_entry(
        root,
        &Receipt {
            id: id.to_string(),
            label: path.to_string(),
        },
    ) else {
        return ("change", "unknown");
    };
    let operation = if entry.written_missing {
        "delete"
    } else {
        "write"
    };
    let Ok(resolved) = policy.resolve_workspace_path(path) else {
        return (operation, "stale");
    };
    if entry.target_path != resolved || output_key(path).is_none() {
        return (operation, "stale");
    }
    if entry.written_missing {
        return (
            operation,
            match std::fs::symlink_metadata(&resolved) {
                Err(e) if e.kind() == ErrorKind::NotFound => "current",
                Ok(_) => "stale",
                _ => "unknown",
            },
        );
    }
    let bytes = lizi_sandbox::with_path_lock(&resolved, || {
        anyhow::ensure!(
            policy.resolve_workspace_read_path(path)? == resolved
                && !lizi_sandbox::has_multiple_links(&resolved)?,
            "file unavailable"
        );
        stable_read(&resolved, MAX_ITEM.min(*remaining))
    });
    let state = match bytes {
        Ok(bytes) => {
            *remaining = remaining.saturating_sub(bytes.len() as u64);
            if entry.written_sha256.as_deref() == Some(file_digest(&bytes).as_str()) {
                "current"
            } else {
                "stale"
            }
        }
        Err(_) if matches!(std::fs::symlink_metadata(&resolved),Err(e) if e.kind()==ErrorKind::NotFound) => {
            "stale"
        }
        Err(_) => "unknown",
    };
    (operation, state)
}

impl LiziRuntime {
    pub(super) async fn publish_delivery(
        &mut self,
        mode: ExecutionMode,
        outcome: &mut TurnOutcome,
    ) -> Result<()> {
        if self.depth != 0
            || self.isolated_worker
            || !self.tools.is_project()
            || mode == ExecutionMode::Plan
            || !self.delivery.meaningful()
        {
            return Ok(());
        }
        let d = &self.delivery;
        let subset = d
            .paths
            .values()
            .take(MAX_FILES)
            .cloned()
            .collect::<Vec<_>>();
        let omitted_files = d.paths.len().saturating_sub(subset.len());
        let root = self.store.checkpoints_dir(&self.session_id);
        let policy = self.sandbox.policy().clone();
        let files = tokio::task::spawn_blocking(move || {
            let mut remaining = MAX_TOTAL;
            subset
                .into_iter()
                .map(|(path, id)| {
                    let (operation, state) =
                        confirm_file(&policy, &root, &path, &id, &mut remaining);
                    json!({"path":path,"checkpoint_id":id,"operation":operation,"state":state})
                })
                .collect::<Vec<_>>()
        })
        .await?;
        let mut checks = d.automatic.clone().unwrap_or_default();
        let mut pending = if self.autonomy.adaptive() {
            self.review.outstanding_summary(self.task_plan.as_ref())
        } else {
            Vec::new()
        };
        if let Some((attempt, ok)) = d.verifier {
            checks.push(check(
                "指定验收",
                if ok { "passed" } else { "failed" },
                &format!("第 {attempt} 次 · 详见验收记录"),
            ));
        } else if d.earlier_verification && d.automatic.is_none() && d.browser.is_none() {
            checks.push(check("验收时效", "stale", "旧结果不能证明当前版本通过"));
        }
        if let Some(ok) = d.browser {
            checks.push(check(
                "页面检查",
                if ok { "passed" } else { "failed" },
                "仅覆盖实际执行的页面步骤",
            ));
        }
        for (number, status) in self.review.command_results() {
            checks.push(check(
                "命令复测",
                status,
                &format!("第 {number} 条命令 · 仅核对相同命令的执行结果"),
            ));
        }
        if d.directories > 0 {
            checks.push(check(
                "目录操作",
                "incomplete",
                &format!("记录到 {} 次目录变化，文件恢复不覆盖空目录", d.directories),
            ));
        }
        if d.declined > 0 {
            pending.push(format!("{} 次操作没有获准，不计入已交付文件。", d.declined));
        }
        if d.conflicts > 0 {
            pending.push(format!("{} 项修改未合并，请核对方案和冲突。", d.conflicts));
        }
        if d.rewound {
            pending.push("工作区曾恢复历史版本，请核对当前内容。".into());
        }
        let stale = files.iter().filter(|row| row["state"] == "stale").count();
        let unknown = files.iter().filter(|row| row["state"] == "unknown").count() + omitted_files;
        if stale > 0 {
            checks.push(check(
                "交付版本",
                "stale",
                "当前文件已与最后一次写入记录不同",
            ));
            pending.push(format!("{stale} 份文件发生变化，未覆盖外部修改。"));
        }
        if unknown > 0 {
            checks.push(check(
                "交付版本",
                "incomplete",
                "部分写入超出核对范围或记录不可读",
            ));
            pending.push(format!("{unknown} 份文件无法确认当前版本。"));
        }
        if stale > 0 || unknown > 0 || d.rewound {
            for item in &mut checks {
                if item["status"] == "passed" {
                    item["status"] = json!("stale");
                }
            }
            if outcome.status == TurnStatus::Verified {
                outcome.status = TurnStatus::Partial;
                outcome.verification_failure =
                    Some("交付时无法确认所有文件仍为已验收版本。".into());
                outcome.final_answer = outcome.verification_failure.clone().unwrap_or_default();
            }
        }
        let note = match outcome.status {
            TurnStatus::Verified => None,
            TurnStatus::Unverified if d.verifier.is_some() => {
                Some("检查已运行，未能确认整个验收范围。")
            }
            TurnStatus::Unverified => None,
            TurnStatus::Partial if pending.is_empty() => {
                Some("仍有工作未交付，请核对上面的操作记录。")
            }
            TurnStatus::Partial => None,
            TurnStatus::VerificationFailed => Some("验收未通过，已保留实际写入及失败记录。"),
            TurnStatus::BudgetExhausted => Some("预算已到上限，后续步骤没有执行。"),
            TurnStatus::Aborted => Some("本次任务已停止，已写入的文件仍保留。"),
            TurnStatus::Error => Some("本次执行出错，请核对已写入内容后再继续。"),
        };
        if let Some(note) = note {
            pending.push(note.into());
        }
        let status = if !pending.is_empty()
            && matches!(
                outcome.status,
                TurnStatus::Verified | TurnStatus::Unverified
            ) {
            TurnStatus::Partial
        } else {
            outcome.status
        };
        checks.sort_by_key(|row| row["status"] == "passed");
        let omitted_checks = checks.len().saturating_sub(MAX_CHECKS);
        checks.truncate(MAX_CHECKS);
        self.emit(EventKind::DeliveryReport {report:json!({
            "version":1,"status":status,"steps":outcome.steps,"review_count":self.review.review_count(),
            "files":files,"checks":checks,"remaining":pending,"omitted_files":omitted_files,
            "omitted_checks":omitted_checks
        })})?;
        Ok(())
    }
}

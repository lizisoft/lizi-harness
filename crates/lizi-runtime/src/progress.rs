use super::{truncate_chars, verifier, LiziRuntime, ToolCall, ToolResult};
use anyhow::{bail, Result};
use std::collections::BTreeSet;

#[derive(Default)]
pub(super) struct RepairProgress {
    failed: Option<Failure>,
    changed_paths: BTreeSet<String>,
}

struct Failure {
    kind: String,
    version: u64,
    log: String,
}

fn operation(call: &ToolCall, result: &ToolResult) -> Option<(String, String)> {
    let first = result.content.lines().next().unwrap_or_default();
    match call.name.as_str() {
        "apply_patch" => {
            let path = call.arguments["path"].as_str().unwrap_or("?");
            let reason = if first.contains("not found") {
                "missing target"
            } else if first.contains("matches.") {
                "ambiguous target"
            } else if first.contains("conflict") {
                "version conflict"
            } else if first.contains("overlap") {
                "overlapping edits"
            } else {
                first
            };
            Some((
                format!("patch/{path}/{reason}"),
                format!(
                    "重新读取 {path:?}，按调用 {} 的定位片段检查唯一性和文件版本。",
                    call.id
                ),
            ))
        }
        "exec_cmd" | "bg_exec" => {
            let command = call.arguments["command"].as_str().unwrap_or_default();
            // Command output is already in the session. Do not copy potentially
            // sensitive command-line arguments into a second public summary.
            Some((
                format!("{}/{command}/{first}", call.name),
                format!(
                    "在原工作目录核对 {} 调用 {} 的命令与退出码，再决定是否重试。",
                    call.name, call.id
                ),
            ))
        }
        "spawn_subagent" if call.arguments["read_only"].as_bool() == Some(false) => Some((
            format!("delegate/{}", call.arguments["task"]),
            format!("核对写入子任务 {} 的输入与失败回执。", call.id),
        )),
        _ => None,
    }
}

impl RepairProgress {
    /// Compare two failed attempts at the same operation. Read-only diagnosis
    /// in between is fine. A successful edit or an unrelated revision resets it.
    pub async fn record(&mut self, rt: &mut LiziRuntime, call: &ToolCall, result: ToolResult) -> Result<()> {
        let info = operation(call, &result);
        let success = result.ok;
        let log = if info.is_some() && !success {
            truncate_chars(&result.content, 1200)
        } else {
            String::new()
        };
        rt.record_tool_result(result)?;
        let Some((kind, repeat)) = info else {
            return Ok(());
        };
        if let Some(path) = call.arguments["path"].as_str().filter(|_| success) {
            self.changed_paths.insert(path.to_owned());
        }
        if self.failed.is_none() && success {
            return Ok(());
        }
        let version = verifier::stamp(rt.sandbox.policy().workspace_root.clone()).await?;
        if success {
            if self.failed.as_ref().is_some_and(|prev| prev.version != version) {
                self.failed = None;
            }
            return Ok(());
        }
        if let Some(previous) = &self.failed {
            if previous.kind == kind && previous.version == version {
                let prior = if self.changed_paths.is_empty() {
                    String::new()
                } else {
                    format!(
                        " 本轮此前修改的文件为 {}。",
                        self.changed_paths
                            .iter()
                            .take(12)
                            .cloned()
                            .collect::<Vec<_>>()
                            .join("、")
                    )
                };
                bail!("连续两次同类修复失败，已停止重复尝试。\n复现步骤：{repeat}\n首次失败：{}\n最近失败：{log}\n工作区差异：两次失败之间未检测到文件变化。{prior}\n请检查目标或调整修复方案后继续。", previous.log);
            }
        }
        self.failed = Some(Failure { kind, version, log });
        Ok(())
    }
}

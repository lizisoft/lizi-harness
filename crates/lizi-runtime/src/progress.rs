use super::{truncate_chars, verifier, LiziRuntime, ToolCall, ToolResult};
use anyhow::{bail, Result};
use std::collections::{BTreeSet, HashMap};

#[derive(Default)]
pub(super) struct RepairProgress {
    failures: HashMap<String, Failure>,
    changed_paths: BTreeSet<String>,
}

struct Failure {
    version: u64,
    log: String,
    count: usize,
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
    pub async fn record(
        &mut self,
        rt: &mut LiziRuntime,
        call: &ToolCall,
        result: ToolResult,
    ) -> Result<()> {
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
        if self.failures.is_empty() && success {
            return Ok(());
        }
        let version = verifier::stamp(rt).await?;
        self.failures
            .retain(|_, failure| failure.version == version);
        if success {
            self.failures.remove(&kind);
            return Ok(());
        }
        if !rt.autonomy.adaptive() && !self.failures.contains_key(&kind) {
            self.failures.clear();
        }
        let previous = self.failures.entry(kind).or_insert_with(|| Failure {
            version,
            log: log.clone(),
            count: 0,
        });
        previous.count += 1;
        let max_failures = rt.autonomy.repeated_failures();
        if previous.count >= max_failures {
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
            let count = if max_failures == 2 {
                "两次".to_string()
            } else {
                format!("{max_failures} 次")
            };
            bail!("连续{count}同类修复失败，已停止重复尝试。\n复现步骤：{repeat}\n首次失败：{}\n最近失败：{log}\n工作区差异：失败期间未检测到文件变化。{prior}\n请检查目标或调整修复方案后继续。", previous.log);
        }
        if previous.count >= 2 {
            rt.context.set_runtime_guidance(Some(format!(
                "同一工作区版本上的修复已失败 {} 次（调用 {}）。{} 请选择有新证据的调整方案，避免原样重复。",
                previous.count, call.id, repeat
            )));
        }
        Ok(())
    }
}

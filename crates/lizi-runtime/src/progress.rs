use super::{truncate_chars, verifier, LiziRuntime, ToolCall, ToolResult};
use anyhow::{bail, Result};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs,
    hash::{DefaultHasher, Hash, Hasher},
    path::{Component, Path},
};

#[derive(Default)]
pub(super) struct RepairProgress {
    failures: HashMap<String, Failure>,
    changed_paths: BTreeSet<String>,
    adaptive: HashMap<String, AdaptiveFailure>,
    workspace_stamp: Option<u64>,
    background_receipts: HashSet<String>,
}

struct Failure {
    version: u64,
    log: String,
    count: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Cause {
    MissingTarget,
    AmbiguousTarget,
    VersionConflict,
    OverlappingEdits,
    InvalidInput,
    Restricted,
    UnavailableCommand,
    Timeout,
    CommandFailed,
    BackgroundUnsupported,
    MergeConflict,
    WorkerUnavailable,
    WorkerFailed,
    Other,
}

impl Cause {
    fn advice(self) -> &'static str {
        match self {
            Self::MissingTarget => "用 read_file 或 search_files 定位当前实际内容，确认路径和换行后重新构造定位片段；必要时改用已读取的完整小文件进行编辑。",
            Self::AmbiguousTarget => "利用回执中的匹配位置，读取目标行附近的上下文以创建唯一定位；若多处都需修改，提交互不重叠的准确编辑。",
            Self::VersionConflict => "重新读取最新文件并比较回执中的版本或差异，把意图重新应用到现有内容；保留其他人的改动及原有审批。",
            Self::OverlappingEdits => "先核对每段的位置和范围，将重叠的编辑合为一处，或分次修改并重新读取后续定位。",
            Self::InvalidInput => "检查当前工具声明的参数及回执指出的缺项，修正输入；如果目标超出工具能力，可选择另一个已授权的工具。",
            Self::Restricted => "遵守回执中的权限、隔离或拒绝决定；仅继续已授权且不绕过限制的工作，必要时说明确需用户处理的阻塞（若因严格隔离无法运行本机工具链，可提示用户在「设置 → 安全与权限」中切换本机兼容模式）。",
            Self::UnavailableCommand => "核对回执中缺少的程序、依赖或命令解析错误及项目声明的实际入口；若当前为严格隔离模式，外部工具链可能不可见，可提示用户在「设置 → 安全与权限」中确认运行保护模式；尝试等价入口前先核实其可用性。",
            Self::Timeout => "核对原命令是否仍在运行及已产生的结果，先用状态、日志或目标回读确定是否完成；可独立验证时缩小执行范围，勿盲目重发可能已有副作用的操作。",
            Self::CommandFailed => "从非零退出码及 stderr 定位具体失败阶段，核对项目实际命令、失败文件和依赖；先做能检验原因的小范围诊断，修正后再验证。",
            Self::BackgroundUnsupported => "当前隔离环境不支持后台命令。需要短时运行且获授权时使用 exec_cmd；长时任务先确定可用的执行入口。",
            Self::MergeConflict => "查看子任务的合并回执与审查产物，核对已合并文件、主工作区的最新版本及未合并差异；可继续独立工作，合并仍须遵守原审批。",
            Self::WorkerUnavailable => "核对子任务并发、深度、模型能力及隔离约束；可由父任务在现有授权范围内处理，或委派不同的只读诊断。",
            Self::WorkerFailed => "查看子任务失败回执和可能已完成的部分，确认实际工作区变化；调整子任务的输入或范围，或由父任务处理可验证的剩余工作。",
            Self::Other => "根据调用的具体失败回执核对目标和前置条件，优先选择能取得新证据的诊断，再判断是否需要调整方法。",
        }
    }
}

struct Diagnosis {
    cause: Cause,
    group: String,
    attempt: u64,
    evidence: u64,
    path: Option<String>,
    process: Option<String>,
}

#[derive(Default)]
struct AdaptiveFailure {
    version: Option<u64>,
    attempts: HashMap<(u64, u64), usize>,
    count: usize,
    first_log: String,
}

fn digest(value: impl Hash) -> u64 {
    let mut hash = DefaultHasher::new();
    value.hash(&mut hash);
    hash.finish()
}

fn command_error(body: &str) -> &str {
    let (stdout, stderr) = body.split_once("--- stderr ---").unwrap_or((body, ""));
    let stdout = stdout
        .split_once("--- stdout ---")
        .map_or(stdout, |(_, text)| text);
    // A command's first line is usually just its exit code. Prefer a concrete
    // diagnostic from stderr, or stdout when the application logs there.
    stderr
        .lines()
        .chain(stdout.lines())
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .find(|line| {
            let lower = line.to_ascii_lowercase();
            lower.contains("error")
                || lower.contains("not found")
                || lower.contains("failed")
                || lower.contains("not recognized")
                || lower.contains("找不到")
                || lower.contains("不是内部或外部命令")
                || lower.contains("无法识别")
        })
        .or_else(|| {
            stderr
                .lines()
                .chain(stdout.lines())
                .map(str::trim)
                .find(|line| !line.is_empty())
        })
        .unwrap_or_default()
}

fn diagnose(root: &Path, call: &ToolCall, result: &ToolResult) -> Option<Diagnosis> {
    let body = result
        .content
        .strip_prefix("Tool error: ")
        .unwrap_or(&result.content);
    let first = body.lines().next().unwrap_or_default();
    let lower = first.to_ascii_lowercase();
    // The status header is emitted by the tool. Child stdout/stderr below
    // the logs delimiter may contain arbitrary status-like text.
    let background = if call.name == "bg_logs" && result.ok {
        body.split_once("\n--- logs (")
    } else {
        None
    };
    let command = match call.name.as_str() {
        "exec_cmd" | "bg_exec" => call.arguments["command"].as_str().map(str::trim),
        "bg_logs" => {
            background.and_then(|(header, _)| header.lines().nth(1)?.strip_prefix("command: "))
        }
        _ => None,
    };
    let background_failed = command.is_some()
        && background.is_some_and(|(header, _)| {
            header
                .lines()
                .last()
                .and_then(|line| line.strip_prefix("running: false (exit_code: "))
                .and_then(|value| value.strip_suffix(')'))
                .and_then(|value| value.parse::<i32>().ok())
                .is_some_and(|code| code != 0)
        });
    if result.ok && !background_failed {
        return None;
    }

    let input_error = lower.starts_with("missing '")
        || lower.starts_with("hook blocked tool call: missing '")
        || lower.contains("must be")
        || lower.contains("required") && lower.contains("parameter");
    let restricted = lower.starts_with("hook blocked tool call:")
        || lower.contains("sandbox policy blocked")
        || lower.contains("approval denied")
        || lower.contains("approval cancelled")
        || lower.contains("requires approval")
        || lower.contains("outside workspace")
        || lower.contains("private control");
    let worker = call.name == "spawn_subagent";
    let patch = call.name == "apply_patch";
    let command_tool = matches!(call.name.as_str(), "exec_cmd" | "bg_exec") || background_failed;
    let detail = if background_failed {
        let logs = background
            .and_then(|(_, rest)| rest.split_once(" ---\n"))
            .map_or("", |(_, logs)| logs);
        command_error(logs)
    } else if command_tool {
        command_error(body)
    } else {
        first
    };
    let lower_detail = detail.to_ascii_lowercase();
    let cause = if lower.contains("does not support host background processes") {
        Cause::BackgroundUnsupported
    } else if worker && body.contains("Unmerged changes (alternatives in the review artifact):") {
        if body.contains("approval denied") || body.contains("approval cancelled") {
            Cause::Restricted
        } else {
            Cause::MergeConflict
        }
    } else if lower.starts_with("hook blocked tool call: missing '") {
        Cause::InvalidInput
    } else if restricted {
        Cause::Restricted
    } else if patch && lower.contains("not found") {
        Cause::MissingTarget
    } else if patch && lower.contains("matches.") {
        Cause::AmbiguousTarget
    } else if patch && lower.contains("conflict") {
        Cause::VersionConflict
    } else if patch && lower.contains("overlap") {
        Cause::OverlappingEdits
    } else if input_error {
        Cause::InvalidInput
    } else if command_tool
        && first.starts_with("exit_code: ")
        && body.lines().nth(1) == Some("timed_out: true")
    {
        Cause::Timeout
    } else if command_tool
        && [
            "command not found",
            "not recognized as",
            "no module named",
            "modulenotfounderror",
            "找不到",
            "不是内部或外部命令",
            "无法识别",
        ]
        .iter()
        .any(|pattern| lower_detail.contains(pattern))
    {
        Cause::UnavailableCommand
    } else if command_tool {
        Cause::CommandFailed
    } else if worker
        && (lower.contains("worker slot")
            || lower.contains("recursion denied")
            || lower.contains("nested delegation is restricted")
            || lower.contains("declares no tool support"))
    {
        Cause::WorkerUnavailable
    } else if worker {
        Cause::WorkerFailed
    } else {
        Cause::Other
    };

    let path = if patch
        && matches!(
            cause,
            Cause::MissingTarget
                | Cause::AmbiguousTarget
                | Cause::VersionConflict
                | Cause::OverlappingEdits
        ) {
        call.arguments["path"].as_str().map(str::to_owned)
    } else {
        None
    };
    let attempt = digest((&call.name, call.arguments.to_string()));
    // Key known location-specific blockers by target. Command wrappers and
    // subprocess log receipts share an identity when the concrete diagnostic
    // is the same. Unclassified failures only group identical operations.
    let group = if let Some(path) = &path {
        format!("patch/{}/{cause:?}", path_key(root, path))
    } else if command_tool {
        let identity = if cause == Cause::UnavailableCommand {
            digest(detail)
        } else {
            digest(command.unwrap_or_default())
        };
        format!("command/{identity}/{cause:?}")
    } else if worker {
        format!(
            "worker/{}/{cause:?}",
            digest(call.arguments["task"].as_str().unwrap_or_default())
        )
    } else {
        format!("{}/{attempt}/{cause:?}", call.name)
    };
    let evidence = digest((
        detail,
        body.lines()
            .filter(|line| {
                line.starts_with("Previous digest:") || line.starts_with("Current digest:")
            })
            .collect::<Vec<_>>(),
    ));
    let process = background_failed
        .then(|| first.strip_prefix("proc_id: ").map(str::to_owned))
        .flatten();
    Some(Diagnosis {
        cause,
        group,
        attempt,
        evidence,
        path,
        process,
    })
}

fn path_key(root: &Path, path: &str) -> String {
    let path = Path::new(path);
    let relative = path.strip_prefix(root).unwrap_or(path);
    let normalized: std::path::PathBuf = relative
        .components()
        .filter(|component| *component != Component::CurDir)
        .collect();
    let text = normalized.to_string_lossy().into_owned();
    if cfg!(windows) {
        text.to_ascii_lowercase()
    } else {
        text
    }
}

/// An ordinary patch failure has a known affected file. Inspect only that
/// location (never follow linked ancestors) instead of scanning a large tree.
/// Uncertain paths fall back to the workspace observation for the guard.
fn target_stamp(root: &Path, path: &str) -> Option<u64> {
    let path = Path::new(path);
    let relative = if path.is_absolute() {
        path.strip_prefix(root).ok()?
    } else {
        path
    };
    let mut current = root.to_path_buf();
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        match component {
            Component::CurDir => continue,
            Component::Normal(name)
                if ![".lizi", ".git"]
                    .iter()
                    .any(|part| name.to_string_lossy().eq_ignore_ascii_case(part)) =>
            {
                current.push(name)
            }
            _ => return None,
        }
        let metadata = match fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return Some(digest("missing"))
            }
            Err(_) => return None,
        };
        if metadata.file_type().is_symlink() {
            return None;
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::MetadataExt;
            if metadata.file_attributes() & 0x400 != 0 {
                return None;
            }
        }
        if components.peek().is_none() {
            if !metadata.is_file() {
                return None;
            }
            // Compare actual bytes for ordinary source files. Avoid extra I/O on
            // large files and avoid reading hard-linked files or private aliases.
            if metadata.len() <= 1024 * 1024
                && lizi_sandbox::has_multiple_links(&current).ok() == Some(false)
            {
                return fs::read(&current).ok().map(digest);
            }
            return Some(digest((metadata.len(), metadata.modified().ok()?)));
        }
    }
    None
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
    /// Preserve the basic repair loop. Adaptive repair additionally compares
    /// the concrete blocker, attempts and observations across related calls.
    pub async fn record(
        &mut self,
        rt: &mut LiziRuntime,
        call: &ToolCall,
        result: ToolResult,
    ) -> Result<()> {
        if rt.autonomy.adaptive() {
            return self.record_adaptive(rt, call, result).await;
        }
        self.record_basic(rt, call, result).await
    }

    async fn record_adaptive(
        &mut self,
        rt: &mut LiziRuntime,
        call: &ToolCall,
        result: ToolResult,
    ) -> Result<()> {
        let diagnosis = diagnose(&rt.sandbox.policy().workspace_root, call, &result);
        let log = diagnosis
            .as_ref()
            .map(|_| truncate_chars(&result.content, 1200));
        let artifact = result
            .truncated
            .then(|| result.artifact_id.clone())
            .flatten();
        let success = result.ok;
        rt.record_tool_result(result)?;
        let Some(diagnosis) = diagnosis else {
            if success && call.name != "bg_exec" && call.name != "bg_logs" {
                // A successful invocation of exactly the same operation is a
                // new receipt, even if the workspace itself was unchanged.
                let attempt = digest((&call.name, call.arguments.to_string()));
                self.adaptive.retain(|_, failure| {
                    !failure
                        .attempts
                        .keys()
                        .any(|(method, _)| *method == attempt)
                });
                if !lizi_tools::is_read_only_tool(&call.name) {
                    self.workspace_stamp = None;
                }
            }
            return Ok(());
        };
        if let Some(process) = diagnosis.process.as_ref() {
            // Polling the same stopped background process is observation, not
            // another execution of the failed command.
            if !self.background_receipts.insert(process.clone()) {
                return Ok(());
            }
        }

        let max_failures = rt.autonomy.repeated_failures();
        let group_limit = match diagnosis.cause {
            Cause::UnavailableCommand | Cause::Restricted | Cause::BackgroundUnsupported => {
                max_failures
            }
            _ => max_failures.saturating_mul(2),
        };
        let attempt = (diagnosis.attempt, diagnosis.evidence);
        let scoped_version = diagnosis
            .path
            .as_ref()
            .and_then(|path| target_stamp(&rt.sandbox.policy().workspace_root, path));
        let previous = self.adaptive.get(&diagnosis.group);
        let would_stop = previous.is_some_and(|failure| {
            failure.attempts.get(&attempt).copied().unwrap_or(0) + 1 >= max_failures
                || (failure.count + 1 >= group_limit
                    && failure
                        .attempts
                        .keys()
                        .any(|(_, evidence)| *evidence == diagnosis.evidence))
        });
        // Known patch targets need only a single-file observation. For failures
        // without a known file, reuse one workspace observation until a repeat
        // guard might stop work, then refresh it before making that decision.
        let version = if scoped_version.is_some() {
            scoped_version
        } else if rt.tools.is_project() && !matches!(diagnosis.cause, Cause::Restricted) {
            if self.workspace_stamp.is_none() || would_stop {
                self.workspace_stamp = verifier::stamp(rt).await.ok();
            }
            self.workspace_stamp
        } else {
            None
        };

        let log = log.unwrap_or_default();
        let failure = self.adaptive.entry(diagnosis.group).or_default();
        if failure.count == 0 || (version.is_some() && failure.version != version) {
            *failure = AdaptiveFailure {
                version,
                first_log: log.clone(),
                ..Default::default()
            };
        }
        let known_evidence = failure
            .attempts
            .keys()
            .any(|(_, evidence)| *evidence == diagnosis.evidence);
        failure.count += 1;
        let exact_count = failure.attempts.entry(attempt).or_default();
        *exact_count += 1;
        let description = format!("调用 {}（{}）", call.id, call.name);
        let artifact_hint = artifact
            .map(|id| format!(" 可用 read_artifact 检查完整回执 {id}。"))
            .unwrap_or_default();
        let path_hint = diagnosis
            .path
            .as_ref()
            .map(|path| format!(" 目标文件：{path:?}。"))
            .unwrap_or_default();
        let advice = diagnosis.cause.advice();
        if *exact_count >= max_failures || (failure.count >= group_limit && known_evidence) {
            let count = failure.count;
            let observation = if scoped_version.is_some() {
                "失败期间目标文件观测值未变。"
            } else if version.is_some() {
                "失败期间工作区的文件观测值未变。"
            } else {
                "未能确认文件变化，已取得的失败回执没有新证据。"
            };
            bail!("连续{count} 次同类修复失败，已停止重复尝试。\n复现步骤：{description}。{path_hint}\n首次失败：{}\n最近失败：{log}\n工作区差异：{observation}\n{advice}{artifact_hint}", failure.first_log);
        }

        if rt.autonomy.is_direct() {
            if failure.count == 1 {
                if matches!(
                    diagnosis.cause,
                    Cause::UnavailableCommand | Cause::Restricted
                ) && log.contains("isolated")
                {
                    rt.context.set_runtime_guidance(Some(format!(
                        "[Lizi receipt] {description} 因当前命令隔离受限；若需使用本机工具链或网络，可提示用户在「设置 → 安全与权限」切换本机兼容模式。{artifact_hint}"
                    )));
                } else {
                    rt.context.set_runtime_guidance(None);
                }
            } else {
                rt.context.set_runtime_guidance(Some(format!(
                    "[Lizi receipt] {description} 已同类失败 {} 次（重复方案 {} 次）。{path_hint}{artifact_hint}",
                    failure.count, *exact_count
                )));
            }
            return Ok(());
        }

        // A specific diagnosis is useful immediately, even before a second
        // attempt. No tool is automatically repeated, and no permission changes.
        let repeats = if failure.count > 1 {
            format!("相关修复已失败 {} 次（同一方案和回执 {} 次）。请优先选择能取得新证据的调整方案，避免原样重复。", failure.count, *exact_count)
        } else {
            "请根据已有回执推进尚可执行的工作。".into()
        };
        rt.context.set_runtime_guidance(Some(format!(
            "{description} 返回失败证据。{path_hint}{advice}{artifact_hint} {repeats}"
        )));
        Ok(())
    }

    /// Compare two failed attempts at the same operation. Read-only diagnosis
    /// in between is fine. A successful edit or an unrelated revision resets it.
    async fn record_basic(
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AutonomyConfig, BudgetConfig};
    use lizi_llm::MockProvider;
    use lizi_sandbox::{LocalGuardedSandbox, SandboxPolicy};
    use lizi_store::EventStore;
    use lizi_tools::ToolRegistry;
    use serde_json::json;
    use std::{path::PathBuf, sync::Arc};

    struct Scratch(PathBuf);

    impl Scratch {
        fn runtime() -> (Self, LiziRuntime) {
            let root = std::env::temp_dir().join(lizi_protocol::new_id("lizi_repair_strategy"));
            fs::create_dir_all(&root).unwrap();
            let store = EventStore::default_in_workspace(&root).unwrap();
            let sandbox =
                LocalGuardedSandbox::new(SandboxPolicy::default_for_workspace(&root).unwrap());
            let runtime = LiziRuntime::start_new(
                root.clone(),
                store,
                Arc::new(MockProvider::new("mock-repair")),
                Arc::new(ToolRegistry::with_core_tools()),
                Arc::new(sandbox),
                BudgetConfig::default(),
                None,
            )
            .unwrap()
            .with_autonomy(AutonomyConfig {
                max_repeated_failures: 4,
                ..Default::default()
            });
            (Self(root), runtime)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn call(name: &str, arguments: serde_json::Value) -> ToolCall {
        ToolCall {
            id: lizi_protocol::new_id("attempt"),
            name: name.into(),
            arguments,
        }
    }

    fn receipt(call: &ToolCall, ok: bool, content: &str) -> ToolResult {
        ToolResult {
            call_id: call.id.clone(),
            tool_name: call.name.clone(),
            ok,
            content: content.into(),
            truncated: false,
            total_bytes: content.len(),
            artifact_id: None,
            duration_ms: 0,
        }
    }

    fn patch(anchor: &str) -> ToolCall {
        call(
            "apply_patch",
            json!({"path":"target.txt", "target":anchor, "replacement":"fixed"}),
        )
    }

    #[test]
    fn failure_advice_uses_actual_receipt_categories() {
        let cases = [
            ("target text not found", Cause::MissingTarget),
            (
                "target text has 3 matches. Add unique surrounding text:",
                Cause::AmbiguousTarget,
            ),
            ("file version conflict", Cause::VersionConflict),
            ("edits overlap", Cause::OverlappingEdits),
            (
                "Hook blocked tool call: missing 'path'",
                Cause::InvalidInput,
            ),
            (
                "Hook blocked tool call: sandbox policy blocked dangerous command",
                Cause::Restricted,
            ),
        ];
        let patch = patch("old");
        for (body, expected) in cases {
            assert_eq!(
                diagnose(Path::new("."), &patch, &receipt(&patch, false, body))
                    .unwrap()
                    .cause,
                expected
            );
        }
        let command = call("exec_cmd", json!({"command":"synthetic-check"}));
        let timeout = receipt(
            &command,
            false,
            "Tool error: exit_code: 0\ntimed_out: true\n--- stdout ---\n\n--- stderr ---\n",
        );
        assert_eq!(
            diagnose(Path::new("."), &command, &timeout).unwrap().cause,
            Cause::Timeout
        );
        let worker = call(
            "spawn_subagent",
            json!({"task":"edit fixture","read_only":false}),
        );
        let denied = receipt(&worker, false, "child summary\nUnmerged changes (alternatives in the review artifact):\nfixture: merge approval denied");
        assert_eq!(
            diagnose(Path::new("."), &worker, &denied).unwrap().cause,
            Cause::Restricted
        );
    }

    #[tokio::test]
    async fn target_revision_and_novel_attempts_keep_repair_available() {
        let (scratch, mut runtime) = Scratch::runtime();
        let path = scratch.0.join("target.txt");
        fs::write(&path, "old content").unwrap();
        let mut progress = RepairProgress::default();
        let failure = "target text not found";
        let attempt = patch("absent");
        for _ in 0..3 {
            progress
                .record(&mut runtime, &attempt, receipt(&attempt, false, failure))
                .await
                .unwrap();
        }
        assert!(runtime
            .context
            .compile(&[])
            .messages
            .iter()
            .any(|message| message.content.contains("read_file 或 search_files")));
        // A different file is no evidence that this patch's target changed.
        fs::write(scratch.0.join("unrelated.txt"), "unrelated").unwrap();
        let alternate = patch("different anchor");
        progress
            .record(
                &mut runtime,
                &alternate,
                receipt(&alternate, false, failure),
            )
            .await
            .unwrap();
        fs::write(&path, "new content").unwrap();
        for _ in 0..3 {
            progress
                .record(&mut runtime, &attempt, receipt(&attempt, false, failure))
                .await
                .unwrap();
        }
        let error = progress
            .record(&mut runtime, &attempt, receipt(&attempt, false, failure))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("4 次同类修复失败") && error.contains("目标文件观测值未变"));
        assert!(
            progress.workspace_stamp.is_none(),
            "ordinary patches do not require a workspace scan"
        );
    }

    #[tokio::test]
    async fn repeated_command_blocker_groups_foreground_and_background_receipts() {
        let (_scratch, mut runtime) = Scratch::runtime();
        let mut progress = RepairProgress::default();
        let foreground = call("exec_cmd", json!({"command":"missing-program"}));
        let error = "Tool error: exit_code: 127\ntimed_out: false\n--- stdout ---\n\n--- stderr ---\nmissing-program: command not found";
        progress
            .record(
                &mut runtime,
                &foreground,
                receipt(&foreground, false, error),
            )
            .await
            .unwrap();
        let background = call("bg_logs", json!({"proc_id":"proc-a"}));
        let output = "proc_id: proc-a\ncommand: missing-program\nrunning: false (exit_code: 127)\n--- logs (last 20 lines) ---\nmissing-program: command not found";
        for _ in 0..5 {
            progress
                .record(
                    &mut runtime,
                    &background,
                    receipt(&background, true, output),
                )
                .await
                .unwrap();
        }
        assert_eq!(progress.adaptive.len(), 1);
        assert_eq!(
            progress.adaptive.values().next().unwrap().count,
            2,
            "polling one process does not count as another execution"
        );
        let variant = call(
            "exec_cmd",
            json!({"command":"missing-program", "timeout_secs":60}),
        );
        progress
            .record(&mut runtime, &variant, receipt(&variant, false, error))
            .await
            .unwrap();
        let wrapped = call("exec_cmd", json!({"command":"another-wrapper"}));
        let stopped = progress
            .record(&mut runtime, &wrapped, receipt(&wrapped, false, error))
            .await
            .unwrap_err()
            .to_string();
        assert!(stopped.contains("4 次同类修复失败") && stopped.contains("缺少的程序"));
    }
}

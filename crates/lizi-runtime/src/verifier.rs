use super::{
    format_verifier_output, truncate_chars, EventKind, ExecutionMode, LiziRuntime, RunControl,
    TurnOptions, TurnStatus,
};
use anyhow::{Context, Result};
use std::{
    fs,
    hash::{DefaultHasher, Hash, Hasher},
    path::Path,
};

pub(super) enum Action {
    Retry,
    Finish,
    Abort,
}

/// Never infer a passing check from prose, a completed tool, or a previous revision.
#[derive(Default)]
pub(super) struct Verification {
    command: Option<String>,
    browser: Option<lizi_tools::browser::BrowserRequest>,
    observed: Option<u64>,
    dirty: bool,
    verified: bool,
    attempts: usize,
    last_failure: Option<String>,
    repeated_failure: usize,
    pub failure: Option<String>,
    automatic: Option<super::automatic_check::AutomaticCheck>,
}

fn fingerprint(root: &Path, excluded_store: Option<&Path>) -> Result<u64> {
    let mut files = Vec::new();
    let mut directories = vec![root.to_path_buf()];
    while let Some(dir) = directories.pop() {
        for entry in
            fs::read_dir(&dir).with_context(|| format!("无法检查目录 {}", dir.display()))?
        {
            let entry = entry?;
            if excluded_store.is_some_and(|store| entry.path() == store) {
                continue;
            }
            let name = entry.file_name();
            if matches!(
                name.to_str(),
                Some(".git" | ".lizi" | "target" | "node_modules")
            ) {
                continue;
            }
            let file_type = entry.file_type()?;
            if file_type.is_symlink() {
                continue;
            }
            let metadata = match entry.metadata() {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                other => other?,
            };
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if metadata.file_attributes() & 0x400 != 0 {
                    continue;
                }
            }
            if metadata.is_dir() {
                directories.push(entry.path());
            } else if metadata.is_file() {
                files.push((entry.path(), metadata.len(), metadata.modified()?));
            }
        }
    }
    files.sort_unstable();
    let mut state = DefaultHasher::new();
    files.hash(&mut state);
    Ok(state.finish())
}

pub(super) async fn stamp(rt: &LiziRuntime) -> Result<u64> {
    let root = rt.sandbox.policy().workspace_root.clone();
    let store_root = rt
        .store
        .session_dir(&rt.session_id)
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf);
    tokio::task::spawn_blocking(move || {
        let root = root.canonicalize()?;
        let store = store_root
            .and_then(|path| path.canonicalize().ok())
            .filter(|path| path != &root && path.starts_with(&root));
        fingerprint(&root, store.as_deref())
    })
    .await?
}

impl Verification {
    pub fn require_recheck(&mut self) {
        if self.command.is_some() || self.browser.is_some() {
            self.dirty = true;
            self.verified = false;
        }
    }
    pub async fn begin(rt: &LiziRuntime, opts: &TurnOptions) -> Result<Self> {
        let command = opts
            .verify_command
            .as_deref()
            .map(str::trim)
            .filter(|cmd| !cmd.is_empty() && opts.execution_mode != ExecutionMode::Plan)
            .map(str::to_owned);
        let mut state = Self {
            command,
            browser: rt
                .browser_check
                .clone()
                .filter(|_| opts.execution_mode != ExecutionMode::Plan && rt.depth == 0),
            ..Default::default()
        };
        if state.command.is_none()
            && state.browser.is_none()
            && rt.autonomy.adaptive()
            && opts.execution_mode != ExecutionMode::Plan
            && rt.tools.is_project()
            && !rt.isolated_worker
        {
            state.automatic = Some(Default::default());
        }
        state.observe(rt).await?;
        Ok(state)
    }

    pub async fn observe(&mut self, rt: &LiziRuntime) -> Result<()> {
        if self.command.is_some() || self.browser.is_some() {
            let current = stamp(rt).await?;
            if self
                .observed
                .replace(current)
                .is_some_and(|before| current != before)
            {
                self.dirty = true;
                self.verified = false;
            }
        }
        Ok(())
    }

    pub fn status(&self) -> TurnStatus {
        if self.failure.is_some() {
            TurnStatus::VerificationFailed
        } else if self.verified && !self.dirty {
            TurnStatus::Verified
        } else {
            TurnStatus::Unverified
        }
    }

    pub fn automatic_summary(&self) -> Option<&str> {
        self.automatic.as_ref()?.summary.as_deref()
    }

    pub async fn finish(&mut self, rt: &mut LiziRuntime, ctrl: &RunControl) -> Result<Action> {
        if let Some(automatic) = &mut self.automatic {
            let action = automatic.finish(rt, ctrl).await?;
            self.failure = automatic.failure.clone();
            return Ok(action);
        }
        if self.command.is_none() && self.browser.is_none() {
            return Ok(Action::Finish);
        }
        let limit = rt.autonomy.verification_attempts();
        let command = match (self.command.as_deref(), self.browser.as_ref()) {
            (Some(cmd), Some(_)) => format!("{cmd} + 浏览器验收"),
            (Some(cmd), None) => cmd.to_owned(),
            _ => "浏览器验收".to_owned(),
        };
        let root = &rt.sandbox.policy().workspace_root;
        // Let short background commands publish their writes. Long-lived servers
        // cannot guarantee a stable snapshot, so never claim verification for them.
        for _ in 0..10 {
            if !rt.tools.has_running_processes(root).await {
                break;
            }
            tokio::select! {
                _ = ctrl.wait_abort() => return Ok(Action::Abort),
                _ = tokio::time::sleep(std::time::Duration::from_millis(100)) => {}
            }
        }
        self.observe(rt).await?;
        if !self.dirty {
            if rt.tools.has_running_processes(root).await {
                self.verified = false;
            }
            return Ok(Action::Finish);
        }
        if self.attempts >= limit {
            self.failure
                .get_or_insert_with(|| "文件已再次变更，已达到验证次数上限。".into());
            return Ok(Action::Finish);
        }

        self.attempts += 1;
        let attempt = self.attempts;
        self.dirty = false;
        self.verified = false;
        rt.emit(EventKind::VerifierStarted {
            command: command.clone(),
            attempt,
        })?;
        let (mut passed, mut output) = if let Some(cmd) = self.command.as_deref() {
            let result = tokio::select! {
                biased;
                _ = ctrl.wait_abort() => return Ok(Action::Abort),
                output = rt.sandbox.exec_check(cmd, Some(60)) => output,
            };
            match result {
                Ok(exec) => (
                    exec.exit_code == 0 && !exec.timed_out,
                    format_verifier_output(&exec),
                ),
                Err(e) => (
                    false,
                    truncate_chars(&format!("Verifier command error: {e}"), 3000),
                ),
            }
        } else {
            (true, String::new())
        };
        if let Some(request) = self.browser.as_ref() {
            use lizi_tools::browser::{run_browser, BrowserAction, BrowserReport};
            let configured = request.url.is_none()
                && request.path.is_some()
                && request.steps.iter().any(|s| {
                    matches!(
                        s.action,
                        BrowserAction::AssertText | BrowserAction::AssertVisible
                    )
                });
            let report = if configured {
                tokio::select! {
                    biased;
                    _ = ctrl.wait_abort() => return Ok(Action::Abort),
                    result = run_browser(rt.sandbox.policy(), &rt.store, &rt.session_id, request.clone()) =>
                        result.unwrap_or_else(|e|BrowserReport { error:Some(format!("{e:#}")), ..Default::default() })
                }
            } else {
                BrowserReport {
                    error: Some("自动验收需要项目内的页面和至少一个可见性或文字断言。".into()),
                    ..Default::default()
                }
            };
            passed &= report.ok;
            let message = if report.ok {
                format!("浏览器验收通过，共 {} 步。", report.steps.len())
            } else {
                format!(
                    "浏览器验收失败：{}",
                    report.error.as_deref().unwrap_or("请核对失败步骤和截图。")
                )
            };
            if !output.is_empty() {
                output.push('\n');
            }
            output.push_str(&message);
            rt.emit(EventKind::BrowserChecked {
                report: serde_json::to_value(&report)?,
                automatic: true,
            })?;
        }
        self.observe(rt).await?;
        if passed && self.dirty {
            passed = false;
            output.push_str("\n验证期间文件版本改变，结果已失效。");
        }
        if passed
            && rt
                .tools
                .has_running_processes(&rt.sandbox.policy().workspace_root)
                .await
        {
            passed = false;
            output.push_str("\n工作区仍有后台进程，不能确认最终文件版本。");
        }
        rt.emit(EventKind::VerifierCompleted {
            command: command.clone(),
            passed,
            output: output.clone(),
            attempt,
        })?;
        if passed {
            self.verified = true;
            self.failure = None;
            rt.context.set_verification_feedback(None);
            return Ok(Action::Finish);
        }
        self.failure = Some(output.clone());
        if self.last_failure.as_ref() == Some(&output) {
            self.repeated_failure += 1;
        } else {
            self.repeated_failure = 1;
            self.last_failure = Some(output.clone());
        }
        if attempt >= limit
            || (rt.autonomy.adaptive() && self.repeated_failure >= rt.autonomy.repeated_failures())
        {
            return Ok(Action::Finish);
        }
        rt.context.set_verification_feedback(Some(format!(
            "[Autonomous Verifier Failed (attempt {attempt}/{limit})] Command \x60{command}\x60 failed with:\n{output}\nPlease diagnose using the failure evidence, change the approach if necessary, then finish after a concrete repair."
        )));
        Ok(Action::Retry)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn workspace_ignores_bookkeeping_and_detects_nested_file_changes() {
        let root = std::env::temp_dir().join(lizi_protocol::new_id("verification"));
        fs::create_dir(&root).unwrap();
        let initial = fingerprint(&root, None).unwrap();
        for dir in [".git", ".lizi", "target", "node_modules"] {
            fs::create_dir(root.join(dir)).unwrap();
            fs::write(root.join(dir).join("log"), b"ignored").unwrap();
        }
        assert_eq!(initial, fingerprint(&root, None).unwrap());
        fs::create_dir(root.join("有 空格")).unwrap();
        let file = root.join("有 空格/a");
        fs::write(&file, b"ok").unwrap();
        assert_ne!(initial, fingerprint(&root, None).unwrap());
        fs::remove_file(file).unwrap();
        assert_eq!(initial, fingerprint(&root, None).unwrap());
        fs::remove_dir_all(root).unwrap();
    }
}

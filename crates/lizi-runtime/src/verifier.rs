use super::{
    format_verifier_output, truncate_chars, EventKind, ExecutionMode, LiziRuntime, RunControl,
    TurnOptions, TurnStatus,
};
use anyhow::{Context, Result};
use std::{
    fs,
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
    time::SystemTime,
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
    observed_content: Option<ContentStamp>,
    dirty: bool,
    verified: bool,
    attempts: usize,
    last_failure: Option<String>,
    repeated_failure: usize,
    pub failure: Option<String>,
    automatic: Option<super::automatic_check::AutomaticCheck>,
}

fn workspace_files(
    root: &Path,
    excluded_store: Option<&Path>,
) -> Result<Vec<(PathBuf, u64, SystemTime)>> {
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
    Ok(files)
}

fn fingerprint(root: &Path, excluded_store: Option<&Path>) -> Result<u64> {
    let mut state = DefaultHasher::new();
    workspace_files(root, excluded_store)?.hash(&mut state);
    Ok(state.finish())
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct ContentStamp {
    digest: u64,
    complete: bool,
}

/// A separate bounded content signature is used at the actual acceptance
/// boundary. Metadata alone misses same-length writes with preserved mtimes.
fn content_fingerprint(
    root: &Path,
    excluded_store: Option<&Path>,
    policy: &lizi_sandbox::SandboxPolicy,
) -> Result<ContentStamp> {
    const MAX_CONTENT_BYTES: u64 = 128 * 1024 * 1024;
    const MAX_SINGLE_FILE_BYTES: u64 = 16 * 1024 * 1024;
    const MAX_CONTENT_FILES: usize = 4096;
    let files = workspace_files(root, excluded_store)?;
    let search = policy.workspace_search_policy()?;
    let mut state = DefaultHasher::new();
    files.hash(&mut state);
    let mut remaining = MAX_CONTENT_BYTES;
    let mut complete = true;
    let mut seen = 0;
    for (path, size, _) in &files {
        if seen >= MAX_CONTENT_FILES {
            complete = false;
            break;
        }
        match search.verification_path(path) {
            Ok(None) => continue, // A private alias is not a project deliverable.
            Ok(Some(resolved)) if resolved == *path => {}
            _ => {
                complete = false;
                continue;
            }
        }
        seen += 1;
        if *size > MAX_SINGLE_FILE_BYTES.min(remaining) {
            complete = false;
            continue;
        }
        match super::automatic_check::stable_read(path, MAX_SINGLE_FILE_BYTES.min(remaining)) {
            Ok(bytes) => {
                remaining -= bytes.len() as u64;
                path.hash(&mut state);
                lizi_sandbox::file_digest(&bytes).hash(&mut state);
            }
            Err(_) => complete = false,
        }
    }
    Ok(ContentStamp {
        digest: state.finish(),
        complete,
    })
}

fn stamp_inputs(rt: &LiziRuntime) -> (PathBuf, Option<PathBuf>) {
    let root = rt.sandbox.policy().workspace_root.clone();
    let store_root = rt
        .store
        .session_dir(&rt.session_id)
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf);
    (root, store_root)
}

pub(super) async fn stamp(rt: &LiziRuntime) -> Result<u64> {
    let (root, store_root) = stamp_inputs(rt);
    tokio::task::spawn_blocking(move || {
        let root = root.canonicalize()?;
        let store = store_root
            .and_then(|path| path.canonicalize().ok())
            .filter(|path| path != &root && path.starts_with(&root));
        fingerprint(&root, store.as_deref())
    })
    .await?
}

async fn content_stamp(rt: &LiziRuntime) -> Result<ContentStamp> {
    let (root, store_root) = stamp_inputs(rt);
    let policy = rt.sandbox.policy().clone();
    tokio::task::spawn_blocking(move || {
        let root = root.canonicalize()?;
        let store = store_root
            .and_then(|path| path.canonicalize().ok())
            .filter(|path| path != &root && path.starts_with(&root));
        content_fingerprint(&root, store.as_deref(), &policy)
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
        if state.command.is_some() || state.browser.is_some() {
            state.observed_content = Some(content_stamp(rt).await?);
        }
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
        let before_content = content_stamp(rt).await?;
        if self
            .observed_content
            .replace(before_content)
            .is_some_and(|old| old != before_content)
        {
            self.dirty = true;
            self.verified = false;
        }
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
        let after_content = content_stamp(rt).await?;
        self.observed_content = Some(after_content);
        if before_content != after_content {
            self.dirty = true;
            self.verified = false;
        }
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
        if passed && !after_content.complete {
            output.push_str("\n配置的检查已运行并通过。部分工作区文件未能完成内容指纹核对，最终版本的完整性未确认。");
        }
        rt.emit(EventKind::VerifierCompleted {
            command: command.clone(),
            passed,
            output: output.clone(),
            attempt,
        })?;
        if passed {
            self.verified = after_content.complete;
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

    #[test]
    fn control_links_are_out_of_scope_but_large_project_files_are_incomplete() {
        let root = std::env::temp_dir().join(lizi_protocol::new_id("verification"));
        fs::create_dir_all(root.join(".lizi")).unwrap();
        let root = root.canonicalize().unwrap();
        fs::write(root.join(".lizi").join("local"), b"private fixture").unwrap();
        fs::hard_link(root.join(".lizi").join("local"), root.join("alias")).unwrap();
        fs::write(root.join("result.txt"), b"verified").unwrap();
        let policy = lizi_sandbox::SandboxPolicy::default_for_workspace(&root).unwrap();
        assert!(policy
            .workspace_search_policy()
            .unwrap()
            .verification_path(&root.join("alias"))
            .unwrap()
            .is_none());
        assert!(content_fingerprint(&root, None, &policy).unwrap().complete);
        fs::File::create(root.join("large.dat"))
            .unwrap()
            .set_len(17 * 1024 * 1024)
            .unwrap();
        assert!(!content_fingerprint(&root, None, &policy).unwrap().complete);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn acceptance_signature_catches_same_size_and_mtime_rewrite() {
        let root = std::env::temp_dir().join(lizi_protocol::new_id("verification"));
        fs::create_dir(&root).unwrap();
        let root = root.canonicalize().unwrap();
        let source = root.join("source.txt");
        fs::write(&source, b"old").unwrap();
        let modified = fs::metadata(&source).unwrap().modified().unwrap();
        let policy = lizi_sandbox::SandboxPolicy::default_for_workspace(&root).unwrap();
        let metadata_before = fingerprint(&root, None).unwrap();
        let content_before = content_fingerprint(&root, None, &policy).unwrap();
        assert!(content_before.complete);
        fs::write(&source, b"new").unwrap();
        fs::File::options()
            .write(true)
            .open(&source)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(modified))
            .unwrap();
        assert_eq!(metadata_before, fingerprint(&root, None).unwrap());
        let content_after = content_fingerprint(&root, None, &policy).unwrap();
        assert!(content_after.complete);
        assert!(content_before != content_after);
        fs::remove_dir_all(root).unwrap();
    }
}

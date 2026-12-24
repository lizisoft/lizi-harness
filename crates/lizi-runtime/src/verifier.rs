use super::{
    format_verifier_output, truncate_chars, EventKind, ExecutionMode, LiziRuntime, Message, RunControl,
    TurnOptions, TurnStatus,
};
use anyhow::{Context, Result};
use std::{
    fs,
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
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
    observed: Option<u64>,
    dirty: bool,
    verified: bool,
    attempts: usize,
    pub failure: Option<String>,
}

fn fingerprint(root: &Path) -> Result<u64> {
    let mut files = Vec::new();
    let mut directories = vec![root.to_path_buf()];
    while let Some(dir) = directories.pop() {
        for entry in fs::read_dir(&dir).with_context(|| format!("无法检查目录 {}", dir.display()))? {
            let entry = entry?;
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

pub(super) async fn stamp(root: PathBuf) -> Result<u64> {
    tokio::task::spawn_blocking(move || fingerprint(&root)).await?
}

impl Verification {
    pub async fn begin(rt: &LiziRuntime, opts: &TurnOptions) -> Result<Self> {
        let command = opts
            .verify_command
            .as_deref()
            .map(str::trim)
            .filter(|cmd| !cmd.is_empty() && opts.execution_mode != ExecutionMode::Plan)
            .map(str::to_owned);
        let mut state = Self {
            command,
            ..Default::default()
        };
        state.observe(rt).await?;
        Ok(state)
    }

    pub async fn observe(&mut self, rt: &LiziRuntime) -> Result<()> {
        if self.command.is_some() {
            let current = stamp(rt.sandbox.policy().workspace_root.clone()).await?;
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

    pub async fn finish(&mut self, rt: &mut LiziRuntime, ctrl: &RunControl) -> Result<Action> {
        let Some(command) = self.command.clone() else {
            return Ok(Action::Finish);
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
        if self.attempts >= 2 {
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
        let result = tokio::select! {
            biased;
            _ = ctrl.wait_abort() => return Ok(Action::Abort),
            output = rt.sandbox.exec(&command, Some(60)) => output,
        };
        let (mut passed, mut output) = match result {
            Ok(exec) => (
                exec.exit_code == 0 && !exec.timed_out,
                format_verifier_output(&exec),
            ),
            Err(e) => (
                false,
                truncate_chars(&format!("Verifier command error: {e}"), 3000),
            ),
        };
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
            return Ok(Action::Finish);
        }
        self.failure = Some(output.clone());
        if attempt >= 2 {
            return Ok(Action::Finish);
        }
        rt.context.push_message(Message::user(format!(
            "[Autonomous Verifier Failed (attempt {attempt}/2)] Command \x60{command}\x60 failed with:\n{output}\nPlease diagnose and fix the issue, then finish."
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
        let initial = fingerprint(&root).unwrap();
        for dir in [".git", ".lizi", "target", "node_modules"] {
            fs::create_dir(root.join(dir)).unwrap();
            fs::write(root.join(dir).join("log"), b"ignored").unwrap();
        }
        assert_eq!(initial, fingerprint(&root).unwrap());
        fs::create_dir(root.join("有 空格")).unwrap();
        let file = root.join("有 空格/a");
        fs::write(&file, b"ok").unwrap();
        assert_ne!(initial, fingerprint(&root).unwrap());
        fs::remove_file(file).unwrap();
        assert_eq!(initial, fingerprint(&root).unwrap());
        fs::remove_dir_all(root).unwrap();
    }
}

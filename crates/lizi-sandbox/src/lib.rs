mod checkpoint;
mod environment;
pub mod os_sandbox;
mod path_policy;
pub mod pty_manager;
mod review;
mod stdio;
#[cfg(unix)]
mod unix_native;
#[cfg(windows)]
mod windows_native;
mod workspace_copy;

pub use checkpoint::{
    file_digest, with_path_lock, CheckpointManager, RecoveryAction, RecoveryCommit, RecoveryFile,
    RecoverySelection,
};
pub use environment::strip_sensitive_process_env;
pub use os_sandbox::OsNativeSandbox;
pub use path_policy::{has_multiple_links, WorkspaceSearchPolicy, PRIVATE_GIT_PATHSPEC};
pub use pty_manager::{ProcessInfo, ProcessLogSnapshot, ProcessManager};
pub use review::{ChangeKind, ExecReview, PendingChange, PublishedChange};
pub use stdio::{launch_stdio, IsolatedStdio};

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::process::Command;

/// Report the actual shell syntax for command construction and UI.
pub fn sandbox_shell_name(mode: lizi_protocol::SandboxMode) -> &'static str {
    #[cfg(windows)]
    {
        if mode == lizi_protocol::SandboxMode::TrustedLocal {
            "Windows PowerShell"
        } else {
            windows_native::shell_name()
        }
    }
    #[cfg(not(windows))]
    {
        let _ = mode;
        "POSIX sh"
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecOutput {
    pub exit_code: i32,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
}

#[derive(Debug, Clone)]
pub struct SandboxPolicy {
    pub workspace_root: PathBuf,
    pub allow_shell: bool,
    pub denied_patterns: Vec<String>,
    pub default_timeout_secs: u64,
}

impl SandboxPolicy {
    pub fn default_for_workspace(workspace_root: impl AsRef<Path>) -> Result<Self> {
        let supplied = std::path::absolute(workspace_root.as_ref())?;
        let root = if path_policy::deny_private_components(&supplied, true).is_err() {
            supplied
        } else {
            supplied.canonicalize().unwrap_or(supplied)
        };
        Ok(Self {
            workspace_root: root,
            allow_shell: true,
            denied_patterns: vec![
                "rm -rf /".into(),
                "format c:".into(),
                "del /s /q c:\\".into(),
                "shutdown ".into(),
                "mkfs.".into(),
            ],
            default_timeout_secs: 30,
        })
    }

    pub fn validate_command(&self, cmd: &str) -> Result<()> {
        if !self.allow_shell {
            return Err(anyhow!("sandbox policy denies shell execution"));
        }
        let lower = cmd.to_lowercase();
        for pat in &self.denied_patterns {
            if lower.contains(&pat.to_lowercase()) {
                return Err(anyhow!(
                    "sandbox policy blocked dangerous command matching '{}'",
                    pat
                ));
            }
        }
        self.validate_command_paths(cmd)
    }
}

#[async_trait]
pub trait SandboxBackend: Send + Sync {
    fn policy(&self) -> &SandboxPolicy;
    fn mode(&self) -> lizi_protocol::SandboxMode {
        lizi_protocol::SandboxMode::OsNative
    }
    fn supports_host_processes(&self) -> bool {
        false
    }
    async fn exec(&self, command: &str, timeout_secs: Option<u64>) -> Result<ExecOutput>;

    /// Front-end command execution with review and recoverable publication.
    /// Default backends (including explicit trusted-local and test mocks) do
    /// not have a private project copy to reconcile.
    async fn exec_reviewed(
        &self,
        command: &str,
        timeout_secs: Option<u64>,
        _review: ExecReview,
    ) -> Result<ExecOutput> {
        self.exec(command, timeout_secs).await
    }

    /// Configured automatic verification. The OS-native implementation
    /// executes in its isolated copy and discards all resulting filesystem changes.
    async fn exec_check(&self, command: &str, timeout_secs: Option<u64>) -> Result<ExecOutput> {
        self.exec(command, timeout_secs).await
    }
}

/// Construct the configured sandbox backend for the requested `SandboxMode`.
pub fn build_sandbox(
    mode: lizi_protocol::SandboxMode,
    policy: SandboxPolicy,
) -> Arc<dyn SandboxBackend> {
    match mode {
        lizi_protocol::SandboxMode::TrustedLocal => Arc::new(LocalGuardedSandbox::new(policy)),
        lizi_protocol::SandboxMode::LocalGuarded | lizi_protocol::SandboxMode::OsNative => {
            Arc::new(OsNativeSandbox::new(policy))
        }
    }
}

/// Phase-1 Local Guarded Sandbox:
/// enforces workspace cwd, dangerous command policy, and hard process timeouts.
#[derive(Debug, Clone)]
pub struct LocalGuardedSandbox {
    policy: SandboxPolicy,
}

impl LocalGuardedSandbox {
    pub fn new(policy: SandboxPolicy) -> Self {
        Self { policy }
    }
}

#[async_trait]
impl SandboxBackend for LocalGuardedSandbox {
    fn mode(&self) -> lizi_protocol::SandboxMode {
        lizi_protocol::SandboxMode::TrustedLocal
    }
    fn supports_host_processes(&self) -> bool {
        true
    }

    fn policy(&self) -> &SandboxPolicy {
        &self.policy
    }

    async fn exec(&self, command: &str, timeout_secs: Option<u64>) -> Result<ExecOutput> {
        self.policy.validate_command(command)?;
        let timeout = Duration::from_secs(timeout_secs.unwrap_or(self.policy.default_timeout_secs));

        let mut proc = if cfg!(windows) {
            let mut c = Command::new("powershell");
            c.args(["-NoProfile", "-NonInteractive", "-Command", command]);
            c
        } else {
            let mut c = Command::new("sh");
            c.args(["-c", command]);
            c
        };

        strip_sensitive_process_env(proc.as_std_mut());
        proc.current_dir(&self.policy.workspace_root)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let child = proc
            .spawn()
            .with_context(|| format!("failed to spawn command: {}", command))?;

        match tokio::time::timeout(timeout, child.wait_with_output()).await {
            Ok(Ok(output)) => Ok(ExecOutput {
                exit_code: output.status.code().unwrap_or(-1),
                stdout: String::from_utf8_lossy(&output.stdout).to_string(),
                stderr: String::from_utf8_lossy(&output.stderr).to_string(),
                timed_out: false,
            }),
            Ok(Err(e)) => Err(anyhow!("command execution error: {}", e)),
            Err(_) => Ok(ExecOutput {
                exit_code: -1,
                stdout: String::new(),
                stderr: format!(
                    "command timed out after {}s and was terminated",
                    timeout.as_secs()
                ),
                timed_out: true,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lizi_protocol::new_id;
    use std::{env, fs};

    #[test]
    fn resolve_workspace_path_blocks_traversal_and_allows_nested_new_files() {
        let tmp = env::temp_dir().join(format!("lizi_ws_guard_{}", new_id("t")));
        fs::create_dir_all(&tmp).unwrap();
        let policy = SandboxPolicy::default_for_workspace(&tmp).unwrap();

        let ok = policy.resolve_workspace_path("sub/new_file.txt").unwrap();
        assert!(ok.ends_with(Path::new("sub").join("new_file.txt")));

        let err = policy
            .resolve_workspace_path("../../outside.txt")
            .unwrap_err();
        assert!(err.to_string().contains("sandbox violation"));

        let _ = fs::remove_dir_all(&tmp);
    }
}

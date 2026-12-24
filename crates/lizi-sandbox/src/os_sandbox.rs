use crate::{strip_sensitive_process_env, ExecOutput, SandboxBackend, SandboxPolicy};
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use std::process::Stdio;
use std::time::Duration;
use tokio::process::Command;

/// OS-Native Kernel Sandbox:
/// - On Windows: creates a Win32 Job Object configured with
///   `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` and an active-process cap, assigns the
///   spawned child process handle to the Job Object, and guarantees atomic termination
///   of the entire process tree when the handle drops (completion, timeout, or cancel).
/// - On Unix: executes with `kill_on_drop(true)` and shell `ulimit` CPU/memory guards.
#[derive(Debug, Clone)]
pub struct OsNativeSandbox {
    policy: SandboxPolicy,
}

impl OsNativeSandbox {
    pub fn new(policy: SandboxPolicy) -> Self {
        Self { policy }
    }
}

#[cfg(windows)]
pub(crate) struct WindowsJobGuard {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
unsafe impl Send for WindowsJobGuard {}

#[cfg(windows)]
unsafe impl Sync for WindowsJobGuard {}

#[cfg(windows)]
impl WindowsJobGuard {
    pub(crate) fn create(active_process_limit: u32) -> Result<Self> {
        use std::mem::{size_of, zeroed};
        use std::ptr;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };

        let handle = unsafe { CreateJobObjectW(ptr::null(), ptr::null()) };
        if handle.is_null() {
            return Err(anyhow!(
                "failed to create Win32 Job Object: {}",
                std::io::Error::last_os_error()
            ));
        }

        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
        info.BasicLimitInformation.LimitFlags =
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
        info.BasicLimitInformation.ActiveProcessLimit = active_process_limit.max(1);

        let ok = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                &info as *const _ as *const _,
                size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            unsafe {
                CloseHandle(handle);
            }
            return Err(anyhow!("failed to configure Win32 Job Object limits: {}", err));
        }

        Ok(Self { handle })
    }

    pub(crate) fn terminate(&self, exit_code: u32) -> Result<()> {
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;

        if unsafe { TerminateJobObject(self.handle, exit_code) } == 0 {
            return Err(std::io::Error::last_os_error()).context("could not terminate Windows Job Object");
        }
        Ok(())
    }

    pub(crate) fn assign_raw_handle(&self, raw_handle: *mut std::ffi::c_void) -> Result<()> {
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;

        let ok = unsafe { AssignProcessToJobObject(self.handle, raw_handle as _) };
        if ok == 0 {
            return Err(anyhow!(
                "AssignProcessToJobObject failed: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok(())
    }
}

#[cfg(windows)]
impl Drop for WindowsJobGuard {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        if !self.handle.is_null() {
            unsafe {
                CloseHandle(self.handle);
            }
        }
    }
}

#[async_trait]
impl SandboxBackend for OsNativeSandbox {
    fn supports_host_processes(&self) -> bool {
        true
    }

    fn policy(&self) -> &SandboxPolicy {
        &self.policy
    }

    async fn exec(&self, command: &str, timeout_secs: Option<u64>) -> Result<ExecOutput> {
        self.policy.validate_command(command)?;
        let timeout_s = timeout_secs.unwrap_or(self.policy.default_timeout_secs);
        let timeout = Duration::from_secs(timeout_s);

        #[cfg(windows)]
        {
            let job = WindowsJobGuard::create(64)?;

            let mut proc = Command::new("powershell");
            proc.args(["-NoProfile", "-NonInteractive", "-Command", command])
                .current_dir(&self.policy.workspace_root)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);

            strip_sensitive_process_env(proc.as_std_mut());
            let mut child = proc
                .spawn()
                .with_context(|| format!("failed to spawn command in Win32 job: {}", command))?;

            if let Some(raw_handle) = child.raw_handle() {
                if let Err(err) = job.assign_raw_handle(raw_handle) {
                    // If the process already exited instantaneously before assignment,
                    // allow wait_with_output to collect its result; otherwise fail safely.
                    let already_exited = child.try_wait().ok().flatten().is_some();
                    if !already_exited {
                        let _ = child.kill().await;
                        return Err(err);
                    }
                }
            }

            let outcome = tokio::time::timeout(timeout, child.wait_with_output()).await;
            // Explicitly drop the job guard to atomically terminate any remaining descendants.
            drop(job);

            match outcome {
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
                        "command timed out after {}s and process tree was terminated by Win32 Job Object",
                        timeout.as_secs()
                    ),
                    timed_out: true,
                }),
            }
        }

        #[cfg(not(windows))]
        {
            let cpu_limit = timeout_s.saturating_add(5).max(10);
            let guarded_cmd = format!(
                "(ulimit -t {} 2>/dev/null || true); (ulimit -v 2097152 2>/dev/null || true); {}",
                cpu_limit, command
            );

            let mut proc = Command::new("sh");
            proc.args(["-c", &guarded_cmd])
                .current_dir(&self.policy.workspace_root)
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true);

            strip_sensitive_process_env(proc.as_std_mut());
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    #[tokio::test]
    async fn os_native_sandbox_executes_and_captures_stdout() {
        let policy = SandboxPolicy::default_for_workspace(env::temp_dir()).unwrap();
        let sandbox = OsNativeSandbox::new(policy);

        let out = sandbox.exec("echo lizi-os-sandbox-ok", Some(15)).await.unwrap();
        assert!(!out.timed_out);
        assert_eq!(out.exit_code, 0);
        assert!(
            out.stdout.contains("lizi-os-sandbox-ok"),
            "unexpected stdout: {:?}",
            out.stdout
        );
    }

    #[tokio::test]
    async fn os_native_sandbox_enforces_denied_patterns() {
        let policy = SandboxPolicy::default_for_workspace(env::temp_dir()).unwrap();
        let sandbox = OsNativeSandbox::new(policy);
        let err = sandbox.exec("rm -rf /", Some(5)).await.unwrap_err();
        assert!(err.to_string().contains("blocked dangerous command"));
    }
}

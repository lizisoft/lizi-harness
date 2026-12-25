use crate::review::CommandPublication;
use crate::{ExecOutput, SandboxBackend, SandboxPolicy};
use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use std::time::Duration;

/// OS-native process isolation. Failure to establish the security boundary
/// always fails the command without starting it on the unrestricted host.
#[derive(Debug, Clone)]
pub struct OsNativeSandbox {
    policy: SandboxPolicy,
}

impl OsNativeSandbox {
    pub fn new(policy: SandboxPolicy) -> Self {
        Self { policy }
    }

    async fn execute(
        &self,
        command: &str,
        timeout_secs: Option<u64>,
        publication: CommandPublication,
    ) -> Result<ExecOutput> {
        self.policy.validate_command(command)?;
        let timeout = Duration::from_secs(timeout_secs.unwrap_or(self.policy.default_timeout_secs));
        let cancel = match &publication {
            CommandPublication::Reviewed(review) => Cancellation(review.cancelled.clone()),
            _ => Cancellation::default(),
        };
        let token = cancel.0.clone();
        #[cfg(windows)]
        {
            let workspace = self.policy.workspace_root.clone();
            let command = command.to_owned();
            tokio::task::spawn_blocking(move || {
                crate::windows_native::capture_shell(
                    &workspace,
                    &command,
                    timeout,
                    &token,
                    publication,
                )
            })
            .await
            .context("isolated Windows command worker failed")?
        }
        #[cfg(unix)]
        {
            crate::unix_native::capture_shell(
                &self.policy.workspace_root,
                command,
                timeout,
                token,
                publication,
            )
            .await
        }
        #[cfg(not(any(windows, unix)))]
        Err(anyhow!(
            "strict process isolation is unavailable on this operating system"
        ))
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
            return Err(anyhow!(
                "failed to configure Win32 Job Object limits: {}",
                err
            ));
        }

        Ok(Self { handle })
    }

    pub(crate) fn terminate(&self, exit_code: u32) -> Result<()> {
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;

        if unsafe { TerminateJobObject(self.handle, exit_code) } == 0 {
            return Err(std::io::Error::last_os_error())
                .context("could not terminate Windows Job Object");
        }
        Ok(())
    }

    pub(crate) fn terminate_and_wait(&self) -> Result<()> {
        use std::mem::size_of;
        use windows_sys::Win32::System::JobObjects::{
            JobObjectBasicAccountingInformation, QueryInformationJobObject,
            JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
        };
        self.terminate(1)?;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        loop {
            let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
            let ok = unsafe {
                QueryInformationJobObject(
                    self.handle,
                    JobObjectBasicAccountingInformation,
                    (&mut info as *mut JOBOBJECT_BASIC_ACCOUNTING_INFORMATION).cast(),
                    size_of::<JOBOBJECT_BASIC_ACCOUNTING_INFORMATION>() as u32,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(std::io::Error::last_os_error())
                    .context("cannot verify Windows process-tree exit");
            }
            if info.ActiveProcesses == 0 {
                return Ok(());
            }
            if std::time::Instant::now() >= deadline {
                return Err(anyhow!("isolated Windows process tree did not exit"));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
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
        self.execute(command, timeout_secs, CommandPublication::Legacy)
            .await
    }

    async fn exec_reviewed(
        &self,
        command: &str,
        timeout_secs: Option<u64>,
        review: crate::ExecReview,
    ) -> Result<ExecOutput> {
        self.execute(command, timeout_secs, CommandPublication::Reviewed(review))
            .await
    }

    async fn exec_check(&self, command: &str, timeout_secs: Option<u64>) -> Result<ExecOutput> {
        self.execute(command, timeout_secs, CommandPublication::Discard)
            .await
    }
}

#[derive(Default)]
pub(crate) struct Cancellation(pub std::sync::Arc<std::sync::atomic::AtomicBool>);

impl Drop for Cancellation {
    fn drop(&mut self) {
        self.0.store(true, std::sync::atomic::Ordering::Release);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    #[tokio::test]
    async fn os_native_sandbox_executes_and_captures_stdout() {
        let workspace = env::temp_dir().join(lizi_protocol::new_id("strict-fixture"));
        std::fs::create_dir(&workspace).unwrap();
        let policy = SandboxPolicy::default_for_workspace(&workspace).unwrap();
        let sandbox = OsNativeSandbox::new(policy);

        let out = sandbox
            .exec("echo lizi-os-sandbox-ok", Some(15))
            .await
            .unwrap();
        std::fs::remove_dir_all(&workspace).unwrap();
        assert!(!out.timed_out);
        assert_eq!(out.exit_code, 0, "{out:?}");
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

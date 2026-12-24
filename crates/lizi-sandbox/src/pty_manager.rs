use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Utc};
use lizi_protocol::new_id;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::{oneshot, Notify, RwLock};

#[path = "pty_terminal.rs"]
mod terminal;

const MAX_LOG_LINES: usize = 500;
const STOP_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessInfo {
    pub id: String,
    pub command: String,
    pub running: bool,
    pub exit_code: Option<i32>,
    pub started_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProcessLogSnapshot {
    pub id: String,
    pub command: String,
    pub running: bool,
    pub exit_code: Option<i32>,
    pub lines: Vec<String>,
}

struct ProcessState {
    running: bool,
    exit_code: Option<i32>,
    lines: VecDeque<String>,
    partial: String,
}

impl ProcessState {
    fn push_line(&mut self, line: String) {
        if self.lines.len() >= MAX_LOG_LINES {
            self.lines.pop_front();
        }
        self.lines.push_back(line);
    }
}

struct ManagedProcess {
    workspace: PathBuf,
    id: String,
    command: String,
    started_at: DateTime<Utc>,
    state: Mutex<ProcessState>,
    kill_tx: Mutex<Option<oneshot::Sender<()>>>,
    input: Option<terminal::InputSender>,
    exited: Notify,
}

type StopReceiver = oneshot::Receiver<()>;

impl ManagedProcess {
    fn new(
        command: &str,
        workspace: PathBuf,
        input: Option<terminal::InputSender>,
    ) -> (Arc<Self>, StopReceiver) {
        let (kill_tx, kill_rx) = oneshot::channel();
        (
            Arc::new(Self {
                workspace,
                id: new_id("proc"),
                command: command.into(),
                started_at: Utc::now(),
                state: Mutex::new(ProcessState {
                    running: true,
                    exit_code: None,
                    lines: VecDeque::with_capacity(MAX_LOG_LINES),
                    partial: String::new(),
                }),
                kill_tx: Mutex::new(Some(kill_tx)),
                input,
                exited: Notify::new(),
            }),
            kill_rx,
        )
    }

    fn finish(&self, exit_code: Option<i32>) {
        {
            let mut state = self.state.lock().unwrap();
            state.running = false;
            state.exit_code = exit_code;
        }
        self.kill_tx.lock().unwrap().take();
        self.exited.notify_waiters();
    }

    fn request_stop(&self) -> bool {
        self.kill_tx
            .lock()
            .unwrap()
            .take()
            .is_some_and(|sender| sender.send(()).is_ok())
    }

    fn info(&self) -> ProcessInfo {
        let st = self.state.lock().unwrap();
        ProcessInfo {
            id: self.id.clone(),
            command: self.command.clone(),
            running: st.running,
            exit_code: st.exit_code,
            started_at: self.started_at,
        }
    }

    fn check_workspace(&self, cwd: &Path) -> Result<()> {
        if !same_workspace(&self.workspace, &workspace(cwd)?) {
            bail!("background process '{}' belongs to another workspace", self.id);
        }
        Ok(())
    }
}

fn workspace(cwd: &Path) -> Result<PathBuf> {
    cwd.canonicalize()
        .with_context(|| format!("cannot resolve workspace '{}'", cwd.display()))
}

fn same_workspace(left: &Path, right: &Path) -> bool {
    // canonicalize resolves the same directory to the same filesystem spelling,
    // including Windows drive prefixes and case-sensitive directories.
    left == right
}

/// Thread-safe background process manager with bounded ring-buffer log capture and clean termination.
#[derive(Default)]
pub struct ProcessManager {
    procs: RwLock<HashMap<String, Arc<ManagedProcess>>>,
}

impl Drop for ProcessManager {
    fn drop(&mut self) {
        for managed in self.procs.get_mut().values() {
            managed.request_stop();
        }
    }
}

impl ProcessManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Start the existing non-interactive stdout/stderr pipe mode.
    pub async fn start(&self, command: &str, cwd: &Path) -> Result<ProcessInfo> {
        crate::SandboxPolicy::default_for_workspace(cwd)?.validate_command_paths(command)?;
        let (managed, kill_rx) = ManagedProcess::new(command, workspace(cwd)?, None);
        let mut proc = if cfg!(windows) {
            let mut c = Command::new("powershell");
            c.args(["-NoProfile", "-NonInteractive", "-Command", command]);
            c
        } else {
            let mut c = Command::new("sh");
            c.args(["-c", command]);
            c
        };

        crate::strip_sensitive_process_env(proc.as_std_mut());
        proc.current_dir(cwd)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        #[cfg(windows)]
        let job_guard = crate::os_sandbox::WindowsJobGuard::create(64).ok();

        let mut child = proc
            .spawn()
            .with_context(|| format!("failed to spawn background process: {command}"))?;

        #[cfg(windows)]
        if let (Some(ref job), Some(raw_handle)) = (&job_guard, child.raw_handle()) {
            let _ = job.assign_raw_handle(raw_handle);
        }

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        let cleanup = PendingStart(Some(Arc::clone(&managed)));

        if let Some(out) = stdout {
            let proc_ref = Arc::clone(&managed);
            tokio::spawn(async move {
                let mut reader = BufReader::new(out).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    proc_ref.state.lock().unwrap().push_line(line);
                }
            });
        }

        if let Some(err) = stderr {
            let proc_ref = Arc::clone(&managed);
            tokio::spawn(async move {
                let mut reader = BufReader::new(err).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    proc_ref
                        .state
                        .lock()
                        .unwrap()
                        .push_line(format!("[stderr] {line}"));
                }
            });
        }

        let proc_monitor = Arc::clone(&managed);
        tokio::spawn(async move {
            let exit_code = tokio::select! {
                res = child.wait() => res.ok().and_then(|s| s.code()),
                _ = kill_rx => {
                    let _ = child.kill().await;
                    child.wait().await.ok().and_then(|s| s.code()).or(Some(-1))
                }
            };
            #[cfg(windows)]
            drop(job_guard);
            proc_monitor.finish(exit_code);
        });

        self.register(managed, cleanup).await
    }

    /// Start an interactive child attached to a native terminal.
    pub async fn start_pty(&self, command: &str, cwd: &Path) -> Result<ProcessInfo> {
        crate::SandboxPolicy::default_for_workspace(cwd)?.validate_command_paths(command)?;
        let (input, input_rx) = terminal::input_channel();
        let (managed, kill_rx) = ManagedProcess::new(command, workspace(cwd)?, Some(input));
        let cleanup = PendingStart(Some(Arc::clone(&managed)));
        terminal::start(Arc::clone(&managed), kill_rx, input_rx).await?;
        self.register(managed, cleanup).await
    }

    /// Send validated UTF-8 terminal input. A caller can append CR for Enter.
    pub async fn write_input(&self, proc_id: &str, input: &str, cwd: &Path) -> Result<()> {
        let managed = self.find(proc_id).await?;
        managed.check_workspace(cwd)?;
        crate::SandboxPolicy::default_for_workspace(cwd)?.validate_command_paths(input)?;
        let channel = managed
            .input
            .as_ref()
            .context("process has no interactive terminal")?;
        if !managed.state.lock().unwrap().running {
            bail!("background process '{proc_id}' already exited");
        }
        if let Err(error) = terminal::send_input(channel, input).await {
            if error.is::<terminal::InputTimeout>() {
                managed.request_stop();
            }
            return Err(error);
        }
        Ok(())
    }

    async fn register(&self, managed: Arc<ManagedProcess>, mut cleanup: PendingStart) -> Result<ProcessInfo> {
        self.procs
            .write()
            .await
            .insert(managed.id.clone(), Arc::clone(&managed));
        cleanup.0.take();
        Ok(managed.info())
    }

    async fn find(&self, proc_id: &str) -> Result<Arc<ManagedProcess>> {
        self.procs
            .read()
            .await
            .get(proc_id)
            .cloned()
            .ok_or_else(|| anyhow!("background process '{proc_id}' not found"))
    }

    /// Return status and up to tail_lines most recent log lines for proc_id.
    pub async fn logs(&self, proc_id: &str, tail_lines: usize) -> Result<ProcessLogSnapshot> {
        let managed = self.find(proc_id).await?;
        Ok(Self::snapshot(&managed, tail_lines))
    }

    pub async fn logs_in_workspace(
        &self,
        proc_id: &str,
        tail_lines: usize,
        cwd: &Path,
    ) -> Result<ProcessLogSnapshot> {
        let managed = self.find(proc_id).await?;
        managed.check_workspace(cwd)?;
        Ok(Self::snapshot(&managed, tail_lines))
    }

    fn snapshot(managed: &ManagedProcess, tail_lines: usize) -> ProcessLogSnapshot {
        let st = managed.state.lock().unwrap();
        let partial = (!st.partial.is_empty()).then_some(&st.partial);
        let count = st.lines.len() + usize::from(partial.is_some());
        let skip = count.saturating_sub(tail_lines.min(MAX_LOG_LINES));
        let lines = st.lines.iter().chain(partial).skip(skip).cloned().collect();

        ProcessLogSnapshot {
            id: managed.id.clone(),
            command: managed.command.clone(),
            running: st.running,
            exit_code: st.exit_code,
            lines,
        }
    }

    /// Request stop and wait until the child has exited. Preserve its observed exit code.
    pub async fn stop(&self, proc_id: &str) -> Result<bool> {
        let managed = self.find(proc_id).await?;
        Self::stop_managed(&managed).await
    }

    pub async fn stop_in_workspace(&self, proc_id: &str, cwd: &Path) -> Result<bool> {
        let managed = self.find(proc_id).await?;
        managed.check_workspace(cwd)?;
        Self::stop_managed(&managed).await
    }

    async fn stop_managed(managed: &ManagedProcess) -> Result<bool> {
        let notified = managed.exited.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        if !managed.state.lock().unwrap().running || !managed.request_stop() {
            return Ok(false);
        }
        tokio::time::timeout(STOP_TIMEOUT, notified)
            .await
            .context("background process stop requested but exit was not confirmed")?;
        if managed.input.is_some() && managed.state.lock().unwrap().exit_code.is_none() {
            bail!("the terminal monitor could not verify the process exit status");
        }
        Ok(true)
    }

    pub async fn running_in(&self, cwd: &Path) -> bool {
        let Ok(cwd) = workspace(cwd) else {
            return false;
        };
        self.procs
            .read()
            .await
            .values()
            .any(|process| same_workspace(&process.workspace, &cwd) && process.state.lock().unwrap().running)
    }

    /// List all managed background processes, ordered by start time.
    pub async fn list(&self) -> Vec<ProcessInfo> {
        let mut infos: Vec<_> = self
            .procs
            .read()
            .await
            .values()
            .map(|process| process.info())
            .collect();
        infos.sort_by_key(|p| p.started_at);
        infos
    }
}

struct PendingStart(Option<Arc<ManagedProcess>>);

impl Drop for PendingStart {
    fn drop(&mut self) {
        if let Some(process) = &self.0 {
            process.request_stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;

    #[tokio::test]
    async fn process_manager_start_logs_and_stop_lifecycle() {
        let mgr = ProcessManager::new();
        let cwd = env::temp_dir();
        let cmd = if cfg!(windows) {
            "Write-Output 'lizi-bg-ready'; Start-Sleep -Seconds 30"
        } else {
            "echo lizi-bg-ready; sleep 30"
        };

        let info = mgr.start(cmd, &cwd).await.unwrap();
        assert!(info.running);
        assert!(info.id.starts_with("proc_"));
        wait_for(&mgr, &info.id, |snapshot| {
            snapshot.lines.iter().any(|line| line.contains("lizi-bg-ready"))
        })
        .await;

        let listed = mgr.list().await;
        assert!(listed.iter().any(|p| p.id == info.id && p.running));
        assert!(mgr.stop(&info.id).await.unwrap());
        assert!(!mgr.logs(&info.id, 50).await.unwrap().running);
        assert!(!mgr.stop(&info.id).await.unwrap());
    }

    async fn wait_for(
        manager: &ProcessManager,
        id: &str,
        predicate: impl Fn(&ProcessLogSnapshot) -> bool,
    ) -> ProcessLogSnapshot {
        for _ in 0..100 {
            let snapshot = manager.logs(id, 500).await.unwrap();
            if predicate(&snapshot) {
                return snapshot;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("expected process state, got {:?}", manager.logs(id, 500).await);
    }

    #[tokio::test]
    async fn native_terminal_shows_partial_prompt_accepts_input_and_reports_exit() {
        let manager = ProcessManager::new();
        let cwd = env::temp_dir();
        let command = if cfg!(windows) {
            "$line = Read-Host 'lizi-pty-prompt'; [Console]::WriteLine('lizi-pty-result=' + $line); exit 7"
        } else {
            "printf 'lizi-pty-prompt: '; IFS= read -r line; printf 'lizi-pty-result=%s\\n' \"$line\"; exit 7"
        };
        let process = manager.start_pty(command, &cwd).await.unwrap();
        wait_for(&manager, &process.id, |snapshot| {
            snapshot.running && snapshot.lines.iter().any(|line| line.contains("lizi-pty-prompt"))
        })
        .await;
        let other = std::env::current_dir().unwrap();
        assert!(manager.write_input(&process.id, "wrong\r", &other).await.is_err());
        assert!(manager.logs_in_workspace(&process.id, 10, &other).await.is_err());
        assert!(manager.stop_in_workspace(&process.id, &other).await.is_err());
        manager.write_input(&process.id, "交互-42\r", &cwd).await.unwrap();
        let snapshot = wait_for(&manager, &process.id, |snapshot| !snapshot.running).await;
        assert_eq!(snapshot.exit_code, Some(7));
        assert!(
            snapshot
                .lines
                .iter()
                .any(|line| line.contains("lizi-pty-result=交互-42")),
            "output: {:?}",
            snapshot.lines
        );
        assert!(!snapshot.lines.iter().any(|line| line.contains('\u{001b}')));
    }

    #[tokio::test]
    async fn stopping_terminal_confirms_exit_and_rejects_more_input() {
        let manager = ProcessManager::new();
        let cwd = env::temp_dir();
        let command = if cfg!(windows) {
            "Read-Host 'lizi-pty-stop'"
        } else {
            "printf 'lizi-pty-stop'; read line"
        };
        let process = manager.start_pty(command, &cwd).await.unwrap();
        assert!(manager.stop_in_workspace(&process.id, &cwd).await.unwrap());
        let snapshot = manager.logs_in_workspace(&process.id, 10, &cwd).await.unwrap();
        assert!(!snapshot.running);
        assert!(snapshot.exit_code.is_some_and(|code| code != 0));
        assert!(manager.write_input(&process.id, "late\r", &cwd).await.is_err());
        assert!(!manager.running_in(&cwd).await);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_terminal_stop_reaps_a_spawned_descendant() {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
        use windows_sys::Win32::System::Threading::{OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE};

        let manager = ProcessManager::new();
        let cwd = env::temp_dir();
        let command = "$child = Start-Process -FilePath powershell.exe -ArgumentList '-NoProfile', '-Command', 'Start-Sleep -Seconds 30' -NoNewWindow -PassThru; [Console]::WriteLine('lizi-child=' + $child.Id); $null = Read-Host 'lizi-hold'";
        let process = manager.start_pty(command, &cwd).await.unwrap();
        let pid = |snapshot: &ProcessLogSnapshot| -> Option<u32> {
            snapshot.lines.iter().find_map(|line| {
                let (_, suffix) = line.split_once("lizi-child=")?;
                let digits: String = suffix.chars().take_while(char::is_ascii_digit).collect();
                digits.parse().ok()
            })
        };
        let snapshot = wait_for(&manager, &process.id, |snapshot| pid(snapshot).is_some()).await;
        let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid(&snapshot).unwrap()) };
        assert!(!handle.is_null(), "{}", std::io::Error::last_os_error());
        let child = unsafe { OwnedHandle::from_raw_handle(handle) };
        assert_eq!(
            unsafe { WaitForSingleObject(child.as_raw_handle(), 0) },
            WAIT_TIMEOUT
        );
        assert!(manager.stop_in_workspace(&process.id, &cwd).await.unwrap());
        assert_eq!(
            unsafe { WaitForSingleObject(child.as_raw_handle(), 3000) },
            WAIT_OBJECT_0
        );
    }
}

use anyhow::{anyhow, bail, Context, Result};
use chrono::{DateTime, Utc};
use lizi_protocol::new_id;
use lizi_protocol::SandboxMode;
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
    mode: SandboxMode,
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
        mode: SandboxMode,
    ) -> (Arc<Self>, StopReceiver) {
        let (kill_tx, kill_rx) = oneshot::channel();
        (
            Arc::new(Self {
                workspace,
                mode,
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

    async fn wait_for_exit(&self) {
        // Subscribe before inspecting the flag so a concurrent finish cannot
        // be missed, even when another caller already sent the stop request.
        let exited = self.exited.notified();
        tokio::pin!(exited);
        exited.as_mut().enable();
        if self.state.lock().unwrap().running {
            exited.await;
        }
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
            bail!(
                "background process '{}' belongs to another workspace",
                self.id
            );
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
    registry: RwLock<Registry>,
}

#[derive(Default)]
struct Registry {
    closing: bool,
    procs: HashMap<String, Arc<ManagedProcess>>,
}

impl Drop for ProcessManager {
    fn drop(&mut self) {
        for managed in self.registry.get_mut().procs.values() {
            managed.request_stop();
        }
    }
}

impl ProcessManager {
    pub fn new() -> Self {
        Self::default()
    }

    async fn begin_start(&self) -> Result<tokio::sync::RwLockWriteGuard<'_, Registry>> {
        let registry = self.registry.write().await;
        if registry.closing {
            bail!("background process manager is shutting down");
        }
        Ok(registry)
    }

    /// Close admission, signal every child first, then wait for monitors to
    /// finish (including terminal I/O) within one shared deadline.
    pub async fn shutdown(&self) -> Result<()> {
        let active: Vec<_> = {
            let mut registry = self.registry.write().await;
            registry.closing = true;
            registry
                .procs
                .values()
                .filter(|p| p.state.lock().unwrap().running)
                .cloned()
                .collect()
        };
        for process in &active {
            process.request_stop();
        }
        tokio::time::timeout(STOP_TIMEOUT, async {
            for process in &active {
                process.wait_for_exit().await;
            }
        })
        .await
        .context("background processes did not finish shutting down in time")
    }

    /// Start the existing non-interactive stdout/stderr pipe mode.
    pub async fn start(&self, command: &str, cwd: &Path) -> Result<ProcessInfo> {
        self.start_with_mode(SandboxMode::OsNative, command, cwd)
            .await
    }

    pub async fn start_with_mode(
        &self,
        mode: SandboxMode,
        command: &str,
        cwd: &Path,
    ) -> Result<ProcessInfo> {
        crate::SandboxPolicy::default_for_workspace(cwd)?.validate_command(command)?;
        let (managed, kill_rx) = ManagedProcess::new(command, workspace(cwd)?, None, mode);
        if mode != SandboxMode::TrustedLocal {
            self.begin_start()
                .await?
                .procs
                .insert(managed.id.clone(), Arc::clone(&managed));
            let mut cleanup = PendingStart(Some(Arc::clone(&managed)));
            if let Err(err) = start_isolated_background(Arc::clone(&managed), kill_rx).await {
                managed.finish(None);
                self.registry.write().await.procs.remove(&managed.id);
                return Err(err);
            }
            cleanup.0.take();
            return Ok(managed.info());
        }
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
        let job_guard = crate::os_sandbox::WindowsJobGuard::create(64)?;

        // No await between spawning the child and publishing its monitor.
        let mut registry = self.begin_start().await?;
        let mut child = proc
            .spawn()
            .with_context(|| format!("failed to spawn background process: {command}"))?;

        #[cfg(windows)]
        if let Some(raw_handle) = child.raw_handle() {
            if let Err(error) = job_guard.assign_raw_handle(raw_handle) {
                if child.try_wait()?.is_none() {
                    child.start_kill()?;
                    return Err(error);
                }
            }
        }

        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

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

        registry
            .procs
            .insert(managed.id.clone(), Arc::clone(&managed));
        Ok(managed.info())
    }

    /// Start an interactive child attached to a native terminal.
    pub async fn start_pty(&self, command: &str, cwd: &Path) -> Result<ProcessInfo> {
        self.start_pty_with_mode(SandboxMode::OsNative, command, cwd)
            .await
    }

    pub async fn start_pty_with_mode(
        &self,
        mode: SandboxMode,
        command: &str,
        cwd: &Path,
    ) -> Result<ProcessInfo> {
        crate::SandboxPolicy::default_for_workspace(cwd)?.validate_command(command)?;
        let (input, input_rx) = terminal::input_channel();
        let (managed, kill_rx) = ManagedProcess::new(command, workspace(cwd)?, Some(input), mode);
        // The monitor starts on a native thread. Publish it before the first
        // startup await so shutdown also covers a cancelled or pending start.
        self.begin_start()
            .await?
            .procs
            .insert(managed.id.clone(), Arc::clone(&managed));
        let mut cleanup = PendingStart(Some(Arc::clone(&managed)));
        if let Err(err) = terminal::start(Arc::clone(&managed), kill_rx, input_rx).await {
            managed.finish(None);
            self.registry.write().await.procs.remove(&managed.id);
            return Err(err);
        }
        cleanup.0.take();
        Ok(managed.info())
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

    async fn find(&self, proc_id: &str) -> Result<Arc<ManagedProcess>> {
        self.registry
            .read()
            .await
            .procs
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
        if !managed.state.lock().unwrap().running {
            return Ok(false);
        }
        let requested = managed.request_stop();
        tokio::time::timeout(STOP_TIMEOUT, managed.wait_for_exit())
            .await
            .context("background process stop requested but exit was not confirmed")?;
        if managed.input.is_some() && managed.state.lock().unwrap().exit_code.is_none() {
            bail!("the terminal monitor could not verify the process exit status");
        }
        Ok(requested)
    }

    pub async fn running_in(&self, cwd: &Path) -> bool {
        let Ok(cwd) = workspace(cwd) else {
            return false;
        };
        self.registry.read().await.procs.values().any(|process| {
            same_workspace(&process.workspace, &cwd) && process.state.lock().unwrap().running
        })
    }

    /// List all managed background processes, ordered by start time.
    pub async fn list(&self) -> Vec<ProcessInfo> {
        let mut infos: Vec<_> = self
            .registry
            .read()
            .await
            .procs
            .values()
            .map(|process| process.info())
            .collect();
        infos.sort_by_key(|p| p.started_at);
        infos
    }
}

#[cfg(windows)]
async fn start_isolated_background(
    managed: Arc<ManagedProcess>,
    mut stop: StopReceiver,
) -> Result<()> {
    use crate::windows_native::{Launch, PipeChild};
    use std::io::{BufRead, BufReader};
    use std::thread;
    let (ready, started) = oneshot::channel();
    thread::Builder::new()
        .name("lizi-isolated-background".into())
        .spawn(move || {
            let startup = (|| -> Result<PipeChild> {
                let launch = Launch::new(&managed.workspace)?;
                if !matches!(stop.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
                    bail!("strict background startup cancelled");
                }
                launch.shell(&managed.command, false)
            })();
            let PipeChild {
                mut child,
                stdin,
                stdout,
                stderr,
            } = match startup {
                Ok(child) => child,
                Err(error) => {
                    managed.finish(None);
                    let _ = ready.send(Err(error));
                    return;
                }
            };
            drop(stdin);
            let _ = ready.send(Ok(()));
            let reader = |file: std::fs::File, is_error| {
                let managed = Arc::clone(&managed);
                thread::spawn(move || {
                    let mut bytes = Vec::new();
                    let mut reader = BufReader::new(file);
                    while reader.read_until(b'\n', &mut bytes).is_ok_and(|n| n != 0) {
                        let line = crate::windows_native::decode_output(&bytes)
                            .trim_end_matches(['\r', '\n'])
                            .to_string();
                        managed.state.lock().unwrap().push_line(if is_error {
                            format!("[stderr] {line}")
                        } else {
                            line
                        });
                        bytes.clear();
                    }
                })
            };
            let output = reader(stdout, false);
            let errors = reader(stderr, true);
            let mut code = loop {
                match child.try_wait() {
                    Ok(Some(code)) => break code,
                    Ok(None) => {}
                    Err(error) => {
                        managed
                            .state
                            .lock()
                            .unwrap()
                            .push_line(format!("[stderr] {error:#}"));
                        break -1;
                    }
                }
                if !matches!(stop.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
                    break -1;
                }
                thread::sleep(Duration::from_millis(20));
            };
            if let Err(error) = child.finish(code == 0) {
                managed.state.lock().unwrap().push_line(format!(
                    "[stderr] isolated project changes could not be published: {error:#}"
                ));
                code = -1;
            }
            let _ = output.join();
            let _ = errors.join();
            managed.finish(Some(code));
        })?;
    started
        .await
        .context("isolated background startup worker exited early")?
}

#[cfg(unix)]
async fn start_isolated_background(managed: Arc<ManagedProcess>, stop: StopReceiver) -> Result<()> {
    let (ready, started) = oneshot::channel();
    tokio::spawn(async move {
        let result = crate::unix_native::background(
            &managed.workspace,
            &managed.command,
            stop,
            ready,
            |line| {
                managed.state.lock().unwrap().push_line(line);
            },
        )
        .await;
        match result {
            Ok(code) => managed.finish(Some(code)),
            Err(error) => {
                managed
                    .state
                    .lock()
                    .unwrap()
                    .push_line(format!("[stderr] {error:#}"));
                managed.finish(Some(-1));
            }
        }
    });
    started
        .await
        .context("isolated background startup worker exited early")?
}

#[cfg(not(any(windows, unix)))]
async fn start_isolated_background(_: Arc<ManagedProcess>, _: StopReceiver) -> Result<()> {
    bail!("strict process isolation is unavailable on this operating system")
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
    async fn shutdown_includes_cancelled_start_and_refuses_new_work() {
        use std::future::{poll_fn, Future};
        use std::task::Poll;

        let manager = ProcessManager::new();
        let cwd = env::temp_dir();
        let hold = if cfg!(windows) {
            "Start-Sleep -Seconds 30"
        } else {
            "sleep 30"
        };
        let process = manager
            .start_with_mode(SandboxMode::TrustedLocal, hold, &cwd)
            .await
            .unwrap();
        let mut start =
            Box::pin(manager.start_pty_with_mode(SandboxMode::TrustedLocal, hold, &cwd));
        // Run exactly one poll. Dropping the request cannot detach its worker.
        let initial = poll_fn(|cx| Poll::Ready(start.as_mut().poll(cx))).await;
        drop(start);
        if let Poll::Ready(result) = initial {
            result.unwrap();
        }
        assert_eq!(manager.list().await.len(), 2);
        manager.shutdown().await.unwrap();
        assert!(!manager.logs(&process.id, 1).await.unwrap().running);
        assert!(manager.list().await.iter().all(|p| !p.running));
        assert!(manager.start(hold, &cwd).await.is_err());
        assert!(manager.start_pty(hold, &cwd).await.is_err());
        manager.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn repeated_stop_waits_for_an_already_requested_exit() {
        let (managed, _receiver) =
            ManagedProcess::new("fixture", env::temp_dir(), None, SandboxMode::TrustedLocal);
        assert!(managed.request_stop());
        let stop = ProcessManager::stop_managed(&managed);
        tokio::pin!(stop);
        assert!(tokio::time::timeout(Duration::from_millis(20), &mut stop)
            .await
            .is_err());
        managed.finish(Some(1));
        assert!(!stop.await.unwrap());
    }

    #[tokio::test]
    async fn process_manager_start_logs_and_stop_lifecycle() {
        let mgr = ProcessManager::new();
        let cwd = env::temp_dir();
        let cmd = if cfg!(windows) {
            "Write-Output 'lizi-bg-ready'; Start-Sleep -Seconds 30"
        } else {
            "echo lizi-bg-ready; sleep 30"
        };

        let info = mgr
            .start_with_mode(SandboxMode::TrustedLocal, cmd, &cwd)
            .await
            .unwrap();
        assert!(info.running);
        assert!(info.id.starts_with("proc_"));
        wait_for(&mgr, &info.id, |snapshot| {
            snapshot
                .lines
                .iter()
                .any(|line| line.contains("lizi-bg-ready"))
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
        // Use a bounded wall-clock deadline for concurrent cold PowerShell
        // launches. Success still requires the actual prompt or exit record.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(40);
        while tokio::time::Instant::now() < deadline {
            let snapshot = manager.logs(id, 500).await.unwrap();
            if predicate(&snapshot) {
                return snapshot;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!(
            "expected process state, got {:?}",
            manager.logs(id, 500).await
        );
    }

    #[tokio::test]
    async fn native_terminal_shows_partial_prompt_accepts_input_and_reports_exit() {
        let manager = ProcessManager::new();
        let cwd = env::temp_dir();
        let command = if cfg!(windows) {
            "[Console]::WriteLine('lizi-input-cp=' + [Console]::InputEncoding.CodePage); \
             [Console]::WriteLine('lizi-output-cp=' + [Console]::OutputEncoding.CodePage); \
             [Console]::WriteLine('lizi-native-cp=' + $OutputEncoding.CodePage); \
             $line = Read-Host 'lizi-pty-prompt'; [Console]::WriteLine('lizi-pty-result=' + $line); exit 7"
        } else {
            "printf 'lizi-pty-prompt: '; IFS= read -r line; printf 'lizi-pty-result=%s\\n' \"$line\"; exit 7"
        };
        let process = manager
            .start_pty_with_mode(SandboxMode::TrustedLocal, command, &cwd)
            .await
            .unwrap();
        wait_for(&manager, &process.id, |snapshot| {
            snapshot.running
                && snapshot
                    .lines
                    .iter()
                    .any(|line| line.contains("lizi-pty-prompt"))
        })
        .await;
        let other = std::env::current_dir().unwrap();
        assert!(manager
            .write_input(&process.id, "wrong\r", &other)
            .await
            .is_err());
        assert!(manager
            .logs_in_workspace(&process.id, 10, &other)
            .await
            .is_err());
        assert!(manager
            .stop_in_workspace(&process.id, &other)
            .await
            .is_err());
        manager
            .write_input(&process.id, "交互-42\r", &cwd)
            .await
            .unwrap();
        let snapshot = wait_for(&manager, &process.id, |snapshot| !snapshot.running).await;
        assert_eq!(snapshot.exit_code, Some(7));
        #[cfg(windows)]
        for stream in ["input", "output", "native"] {
            let expected = format!("lizi-{stream}-cp=65001");
            assert!(
                snapshot.lines.iter().any(|line| line.contains(&expected)),
                "expected {expected}, got {:?}",
                snapshot.lines
            );
        }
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
        let process = manager
            .start_pty_with_mode(SandboxMode::TrustedLocal, command, &cwd)
            .await
            .unwrap();
        assert!(manager.stop_in_workspace(&process.id, &cwd).await.unwrap());
        let snapshot = manager
            .logs_in_workspace(&process.id, 10, &cwd)
            .await
            .unwrap();
        assert!(!snapshot.running);
        assert!(snapshot.exit_code.is_some_and(|code| code != 0));
        assert!(manager
            .write_input(&process.id, "late\r", &cwd)
            .await
            .is_err());
        assert!(!manager.running_in(&cwd).await);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn windows_terminal_stop_reaps_a_spawned_descendant() {
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use windows_sys::Win32::Foundation::{WAIT_OBJECT_0, WAIT_TIMEOUT};
        use windows_sys::Win32::System::Threading::{
            OpenProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
        };

        let manager = ProcessManager::new();
        let cwd = env::temp_dir();
        let command = "$child = Start-Process -FilePath powershell.exe -ArgumentList '-NoProfile', '-Command', 'Start-Sleep -Seconds 30' -NoNewWindow -PassThru; [Console]::WriteLine('lizi-child=' + $child.Id); $null = Read-Host 'lizi-hold'";
        let process = manager
            .start_pty_with_mode(SandboxMode::TrustedLocal, command, &cwd)
            .await
            .unwrap();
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

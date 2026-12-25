use super::{ManagedProcess, ProcessState, StopReceiver};
use anyhow::{anyhow, bail, Context, Result};
use portable_pty::{Child, CommandBuilder, MasterPty, PtyPair, PtySize};
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tokio::sync::oneshot;

const POLL_INTERVAL: Duration = Duration::from_millis(20);
const INPUT_TIMEOUT: Duration = Duration::from_secs(3);
const MAX_INPUT_BYTES: usize = 16 * 1024;
const MAX_LINE_BYTES: usize = 8 * 1024;
const TERMINAL_SIZE: PtySize = PtySize {
    rows: 40,
    cols: 120,
    pixel_width: 0,
    pixel_height: 0,
};

pub(super) type InputSender = SyncSender<Input>;
type ChildProcess = Box<dyn Child + Send + Sync>;

pub(super) struct Input {
    bytes: Vec<u8>,
    deadline: Instant,
    completion: Option<oneshot::Sender<io::Result<()>>>,
}

#[derive(Debug)]
pub(super) struct InputTimeout;

impl std::fmt::Display for InputTimeout {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("terminal input timed out; requesting process stop")
    }
}

impl std::error::Error for InputTimeout {}

pub(super) fn input_channel() -> (InputSender, Receiver<Input>) {
    mpsc::sync_channel(8)
}

pub(super) async fn send_input(channel: &InputSender, input: &str) -> Result<()> {
    if input.len() > MAX_INPUT_BYTES {
        bail!("terminal input must not exceed {MAX_INPUT_BYTES} bytes");
    }
    if input.is_empty() {
        return Ok(());
    }
    let (completion, result) = oneshot::channel();
    channel
        .try_send(Input {
            bytes: input.as_bytes().to_vec(),
            deadline: Instant::now() + INPUT_TIMEOUT,
            completion: Some(completion),
        })
        .map_err(|err| match err {
            mpsc::TrySendError::Full(_) => anyhow!("terminal input queue is full"),
            mpsc::TrySendError::Disconnected(_) => anyhow!("terminal input is closed"),
        })?;
    match tokio::time::timeout(INPUT_TIMEOUT, result).await {
        Err(_) => Err(InputTimeout.into()),
        Ok(Err(_)) => Err(anyhow!("terminal closed before confirming input")),
        Ok(Ok(Err(error))) if error.kind() == io::ErrorKind::TimedOut => Err(InputTimeout.into()),
        Ok(Ok(result)) => result.context("could not write terminal input"),
    }
}

pub(super) async fn start(
    managed: Arc<ManagedProcess>,
    mut stop: StopReceiver,
    input: Receiver<Input>,
) -> Result<()> {
    let (ready, started) = oneshot::channel();
    thread::Builder::new()
        .name("lizi-pty-monitor".into())
        .spawn(move || {
            #[cfg(windows)]
            if managed.mode != lizi_protocol::SandboxMode::TrustedLocal {
                run_isolated_terminal(managed, stop, input, ready);
                return;
            }
            let mut terminal = match Terminal::open(&managed, input, &mut stop) {
                Ok(terminal) => terminal,
                Err(error) => {
                    managed.finish(None);
                    let _ = ready.send(Err(error));
                    return;
                }
            };
            let _ = ready.send(Ok(()));
            let status = terminal.wait(&mut stop, &managed);
            drop(terminal);
            managed.finish(status);
        })?;
    started
        .await
        .context("terminal startup worker exited early")?
}

#[cfg(windows)]
fn run_isolated_terminal(
    managed: Arc<ManagedProcess>,
    mut stop: StopReceiver,
    input: Receiver<Input>,
    ready: oneshot::Sender<Result<()>>,
) {
    use crate::windows_native::{Launch, NativeMaster};
    let opened = (|| {
        let launch = Launch::new(&managed.workspace)?;
        if !matches!(stop.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
            bail!("isolated terminal startup cancelled");
        }
        let master = NativeMaster::new(TERMINAL_SIZE)?;
        let terminal_handle = master.handle();
        let transport = Transport::start(Box::new(master), Arc::clone(&managed), input)?;
        if !matches!(stop.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
            bail!("isolated terminal startup cancelled");
        }
        let child = launch.terminal(&managed.command, terminal_handle)?;
        Ok((child, transport))
    })();
    let (mut child, transport) = match opened {
        Ok(value) => value,
        Err(error) => {
            managed.finish(None);
            let _ = ready.send(Err(error));
            return;
        }
    };
    let _ = ready.send(Ok(()));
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
        thread::sleep(POLL_INTERVAL);
    };
    if let Err(error) = child.finish(code == 0) {
        managed.state.lock().unwrap().push_line(format!(
            "[stderr] isolated project changes could not be published: {error:#}"
        ));
        code = -1;
    }
    drop(transport);
    managed.finish(Some(code));
}

struct Terminal {
    tree: ProcessTree,
    child: ChildProcess,
    transport: Transport,
}

impl Terminal {
    fn open(
        managed: &Arc<ManagedProcess>,
        input: Receiver<Input>,
        stop: &mut StopReceiver,
    ) -> Result<Self> {
        if !matches!(stop.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
            bail!("terminal startup cancelled");
        }
        #[cfg(windows)]
        let (command, scope) = {
            let (mut command, scope) = ProcessTree::prepare(&managed.command)?;
            command.cwd(&managed.workspace);
            (command, scope)
        };
        #[cfg(unix)]
        let (command, scope) =
            ProcessTree::prepare_mode(&managed.command, &managed.workspace, managed.mode)?;
        let PtyPair { master, slave } = portable_pty::native_pty_system()
            .openpty(TERMINAL_SIZE)
            .context("native pseudo-terminal could not be opened")?;
        configure_master(master.as_ref())?;
        let transport = Transport::start(master, Arc::clone(managed), input)?;
        if !matches!(stop.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
            drop(slave);
            bail!("terminal startup cancelled");
        }
        let result = slave.spawn_command(command);
        drop(slave);
        let mut child = result.context("could not spawn the shell in the native terminal")?;
        // On Windows the user script is still behind the startup gate. Never
        // release it if the caller cancelled while the shell was spawning.
        let binding =
            if cfg!(unix) || matches!(stop.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
                scope.bind(child.as_ref())
            } else {
                Err(anyhow!("terminal startup cancelled"))
            };
        let tree = match binding {
            Ok(tree) => tree,
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        };
        Ok(Self {
            tree,
            child,
            transport,
        })
    }

    fn wait(&mut self, stop: &mut StopReceiver, managed: &ManagedProcess) -> Option<i32> {
        #[cfg(windows)]
        let _ = managed;
        loop {
            match self.child.try_wait() {
                Ok(Some(status)) => {
                    self.tree.terminate(self.transport.master.as_deref());
                    #[cfg(unix)]
                    if status.success() {
                        if let Err(error) = self.tree.publish() {
                            // The terminal monitor reports publication errors
                            // as failed exit status rather than hiding them.
                            managed.state.lock().unwrap().push_line(format!(
                                "[stderr] isolated terminal publication failed: {error:#}"
                            ));
                            return Some(-1);
                        }
                    }
                    #[cfg(target_os = "macos")]
                    if status.success() && managed.mode != lizi_protocol::SandboxMode::TrustedLocal
                    {
                        managed.state.lock().unwrap().push_line(
                            "macOS isolation uses a disposable project copy; its changes are not published".into());
                    }
                    return Some(status.exit_code() as i32);
                }
                Ok(None) => {}
                Err(_) => {
                    self.tree.terminate(self.transport.master.as_deref());
                    let _ = self.child.kill();
                    return self
                        .child
                        .wait()
                        .ok()
                        .map(|status| status.exit_code() as i32);
                }
            }
            if !matches!(stop.try_recv(), Err(oneshot::error::TryRecvError::Empty)) {
                self.tree.terminate(self.transport.master.as_deref());
                let _ = self.child.kill();
                return self.child.wait().ok().map(|status| {
                    let code = status.exit_code() as i32;
                    if code == 0 {
                        -1
                    } else {
                        code
                    }
                });
            }
            thread::sleep(POLL_INTERVAL);
        }
    }
}

struct Transport {
    master: Option<Box<dyn MasterPty + Send>>,
    reader: Option<JoinHandle<()>>,
    writer: Option<JoinHandle<()>>,
    input_stopped: Arc<AtomicBool>,
    output_stopped: Arc<AtomicBool>,
}

impl Transport {
    fn start(
        master: Box<dyn MasterPty + Send>,
        managed: Arc<ManagedProcess>,
        input_rx: Receiver<Input>,
    ) -> Result<Self> {
        let output = master.try_clone_reader()?;
        let input = master.take_writer()?;
        let mut transport = Self {
            master: Some(master),
            reader: None,
            writer: None,
            input_stopped: Arc::new(AtomicBool::new(false)),
            output_stopped: Arc::new(AtomicBool::new(false)),
        };
        let stopped = Arc::clone(&transport.output_stopped);
        transport.reader = Some(
            thread::Builder::new()
                .name("lizi-pty-output".into())
                .spawn(move || {
                    read_output(output, &managed, &stopped);
                })?,
        );
        let stopped = Arc::clone(&transport.input_stopped);
        transport.writer = Some(thread::Builder::new().name("lizi-pty-input".into()).spawn(
            move || {
                write_input(input, input_rx, &stopped);
            },
        )?);
        Ok(transport)
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        // ClosePseudoConsole can block while draining the final output.
        // Keep the reader and writer alive until it returns.
        drop(self.master.take());
        self.input_stopped.store(true, Ordering::Release);
        self.output_stopped.store(true, Ordering::Release);
        if let Some(writer) = self.writer.take() {
            join_io(writer, true);
        }
        if let Some(reader) = self.reader.take() {
            join_io(reader, false);
        }
    }
}

fn join_io(thread: JoinHandle<()>, input: bool) {
    #[cfg(windows)]
    {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::IO::CancelSynchronousIo;

        let allow_drain = if input {
            Duration::ZERO
        } else {
            Duration::from_millis(300)
        };
        let cancel_at = Instant::now() + allow_drain;
        while !thread.is_finished() {
            if Instant::now() >= cancel_at {
                // The thread owns its pipe exclusively and is stopping.
                unsafe { CancelSynchronousIo(thread.as_raw_handle()) };
            }
            std::thread::sleep(POLL_INTERVAL);
        }
    }
    #[cfg(not(windows))]
    let _ = input;
    let _ = thread.join();
}

fn write_input(mut writer: impl Write, input: Receiver<Input>, stopped: &AtomicBool) {
    while !stopped.load(Ordering::Acquire) {
        match input.recv_timeout(POLL_INTERVAL) {
            Ok(request) => {
                let result = write_request(&mut writer, &request, stopped);
                if let Some(completion) = request.completion {
                    let _ = completion.send(result);
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn write_request(writer: &mut impl Write, request: &Input, stopped: &AtomicBool) -> io::Result<()> {
    let mut remaining = request.bytes.as_slice();
    while !remaining.is_empty() {
        if stopped.load(Ordering::Acquire) {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        if Instant::now() >= request.deadline {
            return Err(io::ErrorKind::TimedOut.into());
        }
        match writer.write(remaining) {
            Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
            Ok(written) => remaining = &remaining[written..],
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => thread::sleep(POLL_INTERVAL),
            Err(error) => return Err(error),
        }
    }
    writer.flush()
}

fn read_output(mut output: impl Read, managed: &ManagedProcess, stopped: &AtomicBool) {
    let mut parser = TerminalLog::default();
    let mut chunk = [0; 4096];
    let mut drain_deadline = None;
    loop {
        if stopped.load(Ordering::Acquire)
            && Instant::now()
                >= *drain_deadline
                    .get_or_insert_with(|| Instant::now() + Duration::from_millis(300))
        {
            break;
        }
        match output.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => parser.feed(
                &chunk[..n],
                &mut managed.state.lock().unwrap(),
                managed.input.as_ref(),
            ),
            Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                if stopped.load(Ordering::Acquire) {
                    break;
                }
                thread::sleep(POLL_INTERVAL);
            }
            Err(error)
                if error.kind() == io::ErrorKind::Interrupted
                    && !stopped.load(Ordering::Acquire) =>
            {
                continue
            }
            Err(_) => break,
        }
    }
    if !parser.utf8_tail.is_empty() {
        parser.consume("\u{fffd}", &mut managed.state.lock().unwrap(), None);
    }
}

#[derive(Default)]
enum Escape {
    #[default]
    Ground,
    Start,
    Intermediate,
    Csi,
    String,
    StringEscape,
}

#[derive(Default)]
struct TerminalLog {
    utf8_tail: Vec<u8>,
    escape: Escape,
    csi: String,
    returned: bool,
}

impl TerminalLog {
    fn feed(&mut self, chunk: &[u8], state: &mut ProcessState, input: Option<&InputSender>) {
        let mut bytes = std::mem::take(&mut self.utf8_tail);
        bytes.extend_from_slice(chunk);
        let mut pending = bytes.as_slice();
        loop {
            match std::str::from_utf8(pending) {
                Ok(text) => {
                    self.consume(text, state, input);
                    return;
                }
                Err(error) => {
                    let valid = error.valid_up_to();
                    let text = std::str::from_utf8(&pending[..valid]).expect("valid UTF-8 prefix");
                    self.consume(text, state, input);
                    match error.error_len() {
                        Some(invalid) => {
                            self.consume("\u{fffd}", state, input);
                            pending = &pending[valid + invalid..];
                        }
                        None => {
                            self.utf8_tail.extend_from_slice(&pending[valid..]);
                            return;
                        }
                    }
                }
            }
        }
    }

    fn consume(&mut self, text: &str, state: &mut ProcessState, input: Option<&InputSender>) {
        for ch in text.chars() {
            match self.escape {
                Escape::Ground => match ch {
                    '\u{1b}' => self.escape = Escape::Start,
                    '\u{9b}' => {
                        self.csi.clear();
                        self.escape = Escape::Csi;
                    }
                    '\u{90}' | '\u{98}' | '\u{9d}'..='\u{9f}' => self.escape = Escape::String,
                    '\r' => self.returned = true,
                    '\n' => {
                        self.returned = false;
                        let line = std::mem::take(&mut state.partial);
                        state.push_line(line);
                    }
                    '\u{8}' => {
                        apply_carriage_return(&mut self.returned, &mut state.partial);
                        state.partial.pop();
                    }
                    '\t' => self.push_visible(ch, state),
                    ch if !ch.is_control()
                        && !matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') =>
                    {
                        self.push_visible(ch, state);
                    }
                    _ => {}
                },
                Escape::Start => match ch {
                    '[' => {
                        self.csi.clear();
                        self.escape = Escape::Csi;
                    }
                    ']' | 'P' | 'X' | '^' | '_' => self.escape = Escape::String,
                    '\u{20}'..='\u{2f}' => self.escape = Escape::Intermediate,
                    '\u{1b}' => {}
                    _ => self.escape = Escape::Ground,
                },
                Escape::Intermediate if ('\u{30}'..='\u{7e}').contains(&ch) => {
                    self.escape = Escape::Ground
                }
                Escape::Intermediate => {}
                Escape::Csi if ('\u{40}'..='\u{7e}').contains(&ch) => {
                    if ch == 'n' && self.csi == "6" {
                        if let Some(input) = input {
                            // Applications may still query the terminal cursor.
                            let _ = input.try_send(Input {
                                bytes: b"\x1b[1;1R".to_vec(),
                                deadline: Instant::now() + INPUT_TIMEOUT,
                                completion: None,
                            });
                        }
                    }
                    self.escape = Escape::Ground;
                }
                Escape::Csi if !('\u{20}'..='\u{3f}').contains(&ch) => self.escape = Escape::Ground,
                Escape::Csi if self.csi.len() < 12 => self.csi.push(ch),
                Escape::Csi => {}
                Escape::String => match ch {
                    '\u{7}' | '\u{9c}' => self.escape = Escape::Ground,
                    '\u{1b}' => self.escape = Escape::StringEscape,
                    _ => {}
                },
                Escape::StringEscape => {
                    self.escape = if ch == '\\' {
                        Escape::Ground
                    } else {
                        Escape::String
                    };
                }
            }
        }
    }

    fn push_visible(&mut self, ch: char, state: &mut ProcessState) {
        apply_carriage_return(&mut self.returned, &mut state.partial);
        if state.partial.len() + ch.len_utf8() > MAX_LINE_BYTES {
            let boundary = state
                .partial
                .char_indices()
                .map(|(index, _)| index)
                .find(|index| *index >= MAX_LINE_BYTES / 4)
                .unwrap_or_default();
            state.partial.drain(..boundary);
        }
        state.partial.push(ch);
    }
}

fn apply_carriage_return(returned: &mut bool, partial: &mut String) {
    if std::mem::take(returned) {
        partial.clear();
    }
}

#[cfg(unix)]
fn configure_master(master: &dyn MasterPty) -> Result<()> {
    let fd = master
        .as_raw_fd()
        .context("native terminal master did not supply a file descriptor")?;
    // The cloned terminal reader and writer share this open file description.
    let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
    if flags < 0 || unsafe { libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) } < 0 {
        return Err(io::Error::last_os_error())
            .context("could not enable nonblocking terminal I/O");
    }
    Ok(())
}

#[cfg(windows)]
fn configure_master(_master: &dyn MasterPty) -> Result<()> {
    Ok(())
}

#[cfg(unix)]
struct ProcessTree {
    group: Option<libc::pid_t>,
    isolation: Option<crate::unix_native::Launch>,
}

#[cfg(unix)]
impl ProcessTree {
    fn prepare_mode(
        command: &str,
        workspace: &std::path::Path,
        mode: lizi_protocol::SandboxMode,
    ) -> Result<(CommandBuilder, Self)> {
        if mode != lizi_protocol::SandboxMode::TrustedLocal {
            let scope = crate::unix_native::Launch::shell(workspace, command)?;
            let builder = scope.pty_builder();
            return Ok((
                builder,
                Self {
                    group: None,
                    isolation: Some(scope),
                },
            ));
        }
        let mut builder = CommandBuilder::new("sh");
        crate::environment::strip_pty_env(&mut builder);
        builder.args(["-c", command]);
        builder.env("TERM", "xterm-256color");
        builder.cwd(workspace);
        Ok((
            builder,
            Self {
                group: None,
                isolation: None,
            },
        ))
    }

    fn bind(mut self, child: &dyn Child) -> Result<Self> {
        let pid = child
            .process_id()
            .and_then(|pid| libc::pid_t::try_from(pid).ok())
            .filter(|pid| *pid > 1)
            .context("native terminal child did not supply a process-group leader")?;
        self.group = Some(pid);
        Ok(self)
    }

    fn terminate(&mut self, master: Option<&(dyn MasterPty + Send)>) {
        // The portable Unix backend creates a new session with the child as leader.
        if let Some(group) = self.group.take() {
            let foreground = master.and_then(|master| master.process_group_leader());
            // A shell running with job control can hand its terminal to a different group.
            if let Some(foreground) = foreground.filter(|id| *id > 1 && *id != group) {
                if unsafe { libc::getsid(foreground) } == group {
                    unsafe { libc::killpg(foreground, libc::SIGKILL) };
                }
            }
            unsafe { libc::killpg(group, libc::SIGKILL) };
        }
    }

    fn publish(&self) -> Result<()> {
        if let Some(scope) = &self.isolation {
            scope.publish()?;
        }
        Ok(())
    }
}

#[cfg(unix)]
impl Drop for ProcessTree {
    fn drop(&mut self) {
        self.terminate(None);
    }
}

#[cfg(windows)]
struct ProcessTree {
    job: Option<crate::os_sandbox::WindowsJobGuard>,
    gate: std::os::windows::io::OwnedHandle,
}

#[cfg(windows)]
impl ProcessTree {
    fn prepare(command: &str) -> Result<(CommandBuilder, Self)> {
        use std::os::windows::io::FromRawHandle;
        use windows_sys::Win32::System::Threading::CreateEventW;

        let job = crate::os_sandbox::WindowsJobGuard::create(64)
            .context("cannot launch terminal without a Windows process-tree Job Object")?;
        let gate_name = format!("Local\\{}", lizi_protocol::new_id("lizi_pty_ready"));
        let wide: Vec<_> = gate_name.encode_utf16().chain([0]).collect();
        let handle = unsafe { CreateEventW(std::ptr::null(), 1, 0, wide.as_ptr()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error())
                .context("could not create terminal startup gate");
        }
        let gate = unsafe { std::os::windows::io::OwnedHandle::from_raw_handle(handle) };
        let mut builder = CommandBuilder::new("powershell.exe");
        crate::environment::strip_pty_env(&mut builder);
        // The portable ConPTY implementation starts the process immediately.
        // Gate the user script before it can start a descendant, until the job
        // is bound. A single-quoted argument preserves script text verbatim.
        // ConPTY exchanges UTF-8, whereas Windows PowerShell inherits the
        // machine's OEM code page. Set the encodings only in this new console
        // so Read-Host, Console.WriteLine and native pipelines round-trip.
        let literal = command.replace('\'', "''");
        let bootstrap = format!(
            "try {{ $g = [Threading.EventWaitHandle]::OpenExisting('{gate_name}'); \
             if (-not $g.WaitOne(15000)) {{ exit 124 }} }} catch {{ exit 125 }} \
             finally {{ if ($null -ne $g) {{ $g.Dispose() }} }}; \
             [Console]::InputEncoding = [Text.UTF8Encoding]::new($false); \
             [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false); \
             $OutputEncoding = [Console]::OutputEncoding; \
             & ([ScriptBlock]::Create('{literal}')); if (-not $?) {{ exit 1 }}"
        );
        builder.args(["-NoLogo", "-NoProfile", "-Command", &bootstrap]);
        Ok((
            builder,
            Self {
                job: Some(job),
                gate,
            },
        ))
    }

    fn bind(self, child: &dyn Child) -> Result<Self> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::System::Threading::SetEvent;

        let handle = child
            .as_raw_handle()
            .context("ConPTY child did not supply a process handle")?;
        self.job
            .as_ref()
            .context("Windows terminal Job Object already closed")?
            .assign_raw_handle(handle)
            .context("cannot attach interactive terminal process to a Windows Job Object")?;
        if unsafe { SetEvent(self.gate.as_raw_handle()) } == 0 {
            return Err(io::Error::last_os_error())
                .context("could not release terminal startup gate");
        }
        Ok(self)
    }

    fn terminate(&mut self, _master: Option<&(dyn MasterPty + Send)>) {
        if let Some(job) = self.job.take() {
            let _ = job.terminate(1);
        }
    }
}

#[cfg(all(windows, test))]
#[path = "conpty_tests.rs"]
mod conpty_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[test]
    fn incremental_terminal_logs_strip_controls_and_keep_partial_unicode() {
        let mut state = ProcessState {
            running: true,
            exit_code: None,
            lines: VecDeque::new(),
            partial: String::new(),
        };
        let mut parser = TerminalLog::default();
        parser.feed(
            b"\x1b[32mready\x1b[0m\r\n\x1b]52;c;ignored",
            &mut state,
            None,
        );
        parser.feed(b"\x1b\\", &mut state, None);
        let prompt = "输入: ".as_bytes();
        parser.feed(&prompt[..2], &mut state, None);
        assert!(state.partial.is_empty());
        parser.feed(&prompt[2..], &mut state, None);
        assert_eq!(state.lines.front().unwrap(), "ready");
        assert_eq!(state.partial, "输入: ");
        for _ in 0..520 {
            parser.feed(b"\rprogress\r\n", &mut state, None);
        }
        assert_eq!(state.lines.len(), 500);
        assert!(state.lines.iter().all(|line| line == "progress"));
    }
}

//! Unix isolation uses an OS-enforced sandbox launcher. No plain-shell
//! fallback is permitted when the launcher or its security features fail.
use crate::review::{check_cancelled, CommandPublication};
use crate::{workspace_copy::WorkspaceCopy, ExecOutput};
use anyhow::{bail, Context, Result};
use std::collections::HashMap;
use std::ffi::OsString;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{atomic::AtomicBool, Arc};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::oneshot;

pub(crate) struct Launch {
    copy: WorkspaceCopy,
    launcher: PathBuf,
    args: Vec<OsString>,
    cwd: PathBuf,
}

impl Launch {
    pub(crate) fn shell(workspace: &Path, command: &str) -> Result<Self> {
        Self::new(
            workspace,
            "/bin/sh",
            &["-c".into(), command.into()],
            &HashMap::new(),
        )
    }

    pub(crate) fn new(
        workspace: &Path,
        program: &str,
        args: &[String],
        env: &HashMap<String, String>,
    ) -> Result<Self> {
        let copy = WorkspaceCopy::new(workspace, |root| {
            std::fs::DirBuilder::new().mode(0o700).create(root)?;
            Ok(())
        })?;
        let (launcher, mut invocation, cwd, home) = platform_arguments(workspace, &copy)?;
        let mut child_env = HashMap::from([
            ("HOME".into(), home.clone()),
            ("TMPDIR".into(), format!("{home}/temp")),
            ("XDG_CONFIG_HOME".into(), format!("{home}/roaming")),
            ("XDG_CACHE_HOME".into(), format!("{home}/local")),
            ("PATH".into(), "/usr/bin:/bin:/usr/sbin:/sbin".into()),
            ("LANG".into(), "C.UTF-8".into()),
            ("TERM".into(), "xterm-256color".into()),
        ]);
        child_env.extend(env.clone());
        // The host launcher must not receive arbitrary explicit environment
        // variables (e.g. LD_PRELOAD). Apply them only after the OS boundary
        // has been installed, without putting values into the host argv.
        let mut script = String::new();
        for (name, value) in child_env {
            let mut chars = name.chars();
            if !chars
                .next()
                .is_some_and(|ch| ch == '_' || ch.is_ascii_alphabetic())
                || chars.any(|ch| ch != '_' && !ch.is_ascii_alphanumeric())
                || value.contains('\0')
            {
                bail!("invalid explicit isolated child environment variable");
            }
            let value = value.replace('\'', "'\"'\"'");
            script.push_str(&format!("export {name}='{value}'\n"));
        }
        script.push_str("exec \"$@\"\n");
        std::fs::write(copy.scratch().join(".environment"), script)?;
        invocation.extend([
            "/bin/sh".into(),
            format!("{home}/.environment").into(),
            program.into(),
        ]);
        invocation.extend(args.iter().map(OsString::from));
        Ok(Self {
            copy,
            launcher,
            args: invocation,
            cwd,
        })
    }

    pub(crate) fn spawn(self) -> Result<Child> {
        let mut command = Command::new(&self.launcher);
        command
            .args(&self.args)
            .env_clear()
            .current_dir(&self.cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .process_group(0);
        let process = command
            .spawn()
            .context("could not start strict Unix process isolation")?;
        let group = process
            .id()
            .and_then(|pid| i32::try_from(pid).ok())
            .context("isolated process did not provide a process identifier")?;
        Ok(Child {
            process,
            group: Some(group),
            launch: Some(self),
        })
    }

    pub(crate) fn pty_builder(&self) -> portable_pty::CommandBuilder {
        let mut command = portable_pty::CommandBuilder::new(&self.launcher);
        command.env_clear();
        command.args(&self.args);
        command.cwd(&self.cwd);
        command
    }

    pub(crate) fn publish(&self) -> Result<()> {
        #[cfg(target_os = "linux")]
        {
            self.copy.publish()
        }
        #[cfg(not(target_os = "linux"))]
        {
            // Seatbelt protects the host even if a child changes its process
            // group, but cannot prove that every descendant has exited.
            // Never publish a potentially still-mutating staging tree.
            Ok(())
        }
    }
}

#[cfg(target_os = "linux")]
fn platform_arguments(
    workspace: &Path,
    copy: &WorkspaceCopy,
) -> Result<(PathBuf, Vec<OsString>, PathBuf, String)> {
    let launcher = ["/usr/bin/bwrap", "/bin/bwrap"].into_iter().map(PathBuf::from)
        .find(|path| path.is_file()).context(
            "strict isolation requires bubblewrap (bwrap); select TrustedLocal explicitly for unrestricted host commands")?;
    let mut args: Vec<OsString> = [
        "--unshare-all",
        "--unshare-user",
        "--unshare-net",
        "--disable-userns",
        "--die-with-parent",
        "--new-session",
        "--cap-drop",
        "ALL",
        "--proc",
        "/proc",
        "--dev",
        "/dev",
        "--tmpfs",
        "/tmp",
    ]
    .into_iter()
    .map(OsString::from)
    .collect();
    let workspace = workspace.canonicalize()?;
    // Only ordinary OS binaries and runtime resources are read-only mounted.
    // Do not mount the user profile, host temporary files, D-Bus sockets, or
    // the live project itself.
    for path in [
        "/usr/bin",
        "/usr/sbin",
        "/usr/lib",
        "/usr/lib64",
        "/usr/share",
        "/bin",
        "/sbin",
        "/lib",
        "/lib64",
        "/etc/ld.so.cache",
    ] {
        let source = Path::new(path);
        if source.exists() {
            if workspace.starts_with(source.canonicalize()?) {
                bail!("strict isolation cannot mount an OS runtime path containing the original project");
            }
            args.extend(["--ro-bind".into(), source.into(), source.into()]);
        }
    }
    args.extend([
        "--bind".into(),
        copy.project().into(),
        "/project".into(),
        "--bind".into(),
        copy.scratch().into(),
        "/home/lizi".into(),
        "--chdir".into(),
        "/project".into(),
        "--".into(),
    ]);
    Ok((
        launcher,
        args,
        copy.project().to_path_buf(),
        "/home/lizi".into(),
    ))
}

#[cfg(target_os = "macos")]
fn platform_arguments(
    workspace: &Path,
    copy: &WorkspaceCopy,
) -> Result<(PathBuf, Vec<OsString>, PathBuf, String)> {
    let launcher = PathBuf::from("/usr/bin/sandbox-exec");
    if !launcher.is_file() {
        bail!("strict isolation requires macOS sandbox-exec; select TrustedLocal explicitly for unrestricted host commands");
    }
    let workspace = workspace.canonicalize()?;
    let mut profile = String::from(
        "(version 1)(deny default)(allow process-fork)(allow process-exec)(allow sysctl-read)\
         (allow process-info* (target same-sandbox))(allow signal (target same-sandbox))\
         (allow file-read* (literal \"/\") (literal \"/private/var/select/sh\")\
               (literal \"/dev/urandom\") (literal \"/dev/random\") (literal \"/dev/zero\"))\
         (allow file-read-metadata (literal \"/usr\") (literal \"/dev\") (literal \"/private\")\
               (literal \"/etc\") (literal \"/tmp\") (literal \"/var\") (literal \"/private/etc/localtime\"))\
         (allow file-read-data file-write-data (subpath \"/dev/fd\"))\
         (allow system-mac-syscall (mac-policy-name \"vnguard\"))\
         (allow system-mac-syscall (require-all (mac-policy-name \"Sandbox\") (mac-syscall-number 67)))\
         (allow mach-lookup (global-name \"com.apple.system.opendirectoryd.libinfo\")\
               (global-name \"com.apple.system.opendirectoryd.membership\")\
               (global-name \"com.apple.secinitd\") (global-name \"com.apple.bsd.dirhelper\"))",
    );
    for allowed in [
        "/System",
        "/private/var/db/dyld",
        "/private/var/db/timezone",
        "/usr/share/locale",
        "/usr/libexec",
        "/usr/lib",
        "/usr/bin",
        "/usr/sbin",
        "/bin",
        "/sbin",
        "/Library/Apple/System/Library",
    ] {
        if workspace.starts_with(allowed) {
            bail!("strict isolation cannot allow an OS runtime containing the original project");
        }
        // Execution and executable mappings are distinct Seatbelt operations.
        // Restrict system-library access to these read-only runtime directories.
        profile.push_str(&format!(
            "(allow file-read* file-map-executable (subpath {allowed:?}))"
        ));
    }
    // The shell resolves its cwd through the temporary directory's parents.
    // Grant traversal metadata for the exact ancestors, never their contents.
    for parent in copy.project().ancestors().skip(1) {
        let literal =
            serde_json::to_string(parent.to_str().context("invalid temporary directory")?)?;
        profile.push_str(&format!("(allow file-read-metadata (literal {literal}))"));
    }
    for path in [copy.project(), copy.scratch()] {
        let literal =
            serde_json::to_string(path.to_str().context("isolated path is not valid UTF-8")?)?;
        profile.push_str(&format!(
            "(allow file-read* file-write* file-map-executable (subpath {literal}))"
        ));
    }
    profile.push_str("(allow file-read* file-write* (literal \"/dev/null\"))(deny network*)");
    Ok((
        launcher,
        vec!["-p".into(), profile.into()],
        copy.project().to_path_buf(),
        copy.scratch().to_string_lossy().to_string(),
    ))
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn platform_arguments(
    _: &Path,
    _: &WorkspaceCopy,
) -> Result<(PathBuf, Vec<OsString>, PathBuf, String)> {
    bail!("strict process isolation is unavailable on this Unix platform")
}

pub(crate) struct Child {
    pub(crate) process: tokio::process::Child,
    group: Option<i32>,
    launch: Option<Launch>,
}

impl Child {
    fn stop_tree(&mut self) {
        if let Some(group) = self.group.take() {
            // The wrapper has its own process group. On Linux bubblewrap
            // additionally kills all members of its PID namespace.
            unsafe { libc::killpg(group, libc::SIGKILL) };
        }
    }

    async fn finish(&mut self, success: bool) -> Result<()> {
        self.stop_tree();
        let _ = self.process.wait().await?;
        if success {
            if let Some(launch) = self.launch.as_ref() {
                launch.publish()?;
            }
        }
        Ok(())
    }
}

impl Drop for Child {
    fn drop(&mut self) {
        self.stop_tree();
        let _ = self.process.start_kill();
    }
}

pub(crate) async fn capture_shell(
    workspace: &Path,
    command: &str,
    timeout: Duration,
    cancelled: Arc<AtomicBool>,
    publication: CommandPublication,
) -> Result<ExecOutput> {
    let workspace = workspace.to_path_buf();
    let command = command.to_owned();
    let launch = tokio::task::spawn_blocking(move || Launch::shell(&workspace, &command))
        .await
        .context("strict Unix isolation setup failed")??;
    check_cancelled(&cancelled)?;
    let mut child = launch.spawn()?;
    drop(child.process.stdin.take());
    let mut stdout = child
        .process
        .stdout
        .take()
        .context("isolated stdout is unavailable")?;
    let mut stderr = child
        .process
        .stderr
        .take()
        .context("isolated stderr is unavailable")?;
    let output = tokio::spawn(async move {
        let mut buf = Vec::new();
        stdout.read_to_end(&mut buf).await?;
        Ok::<_, std::io::Error>(buf)
    });
    let errors = tokio::spawn(async move {
        let mut buf = Vec::new();
        stderr.read_to_end(&mut buf).await?;
        Ok::<_, std::io::Error>(buf)
    });
    let abort = async {
        while !cancelled.load(std::sync::atomic::Ordering::Acquire) {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    };
    use std::os::unix::process::ExitStatusExt;
    let (code, timed_out, signal) = tokio::select! {
        _ = abort => (-1, false, None),
        status = tokio::time::timeout(timeout, child.process.wait()) => match status {
            Ok(result) => {
                let status=result?;
                (status.code().unwrap_or(-1), false,status.signal())
            },
            Err(_) => (-1, true, None),
        }
    };
    child.stop_tree();
    let _ = child.process.wait().await?;
    // A runaway descendant cannot block the caller forever on pipe drainage.
    let stdout = tokio::time::timeout(Duration::from_secs(2), output)
        .await
        .context("could not drain isolated stdout")???;
    let stderr = tokio::time::timeout(Duration::from_secs(2), errors)
        .await
        .context("could not drain isolated stderr")???;
    let launch = child
        .launch
        .take()
        .context("isolated command has no staging workspace")?;
    let success = code == 0 && !timed_out;
    tokio::task::spawn_blocking(move || -> Result<()> {
        if success {
            check_cancelled(&cancelled)?;
            #[cfg(target_os = "linux")]
            match publication {
                CommandPublication::Legacy => launch.copy.publish()?,
                CommandPublication::Reviewed(review) => {
                    launch.copy.publish_reviewed(&review, &cancelled)?
                }
                CommandPublication::Discard => {}
            }
            #[cfg(not(target_os = "linux"))]
            let _ = publication;
        }
        launch.copy.cleanup()
    })
    .await
    .context("strict Unix publication worker failed")??;
    let mut stderr = String::from_utf8_lossy(&stderr).to_string();
    if let Some(signal) = signal {
        stderr.push_str(&format!(
            "\nIsolated process exited on signal {signal}. No changes were published."
        ));
    }
    if timed_out {
        stderr.push_str("\nstrict isolated command timed out; project changes discarded");
    }
    #[cfg(target_os = "macos")]
    if code == 0 {
        stderr.push_str(
            "\nmacOS isolation uses a disposable project copy; its changes are not published",
        );
    }
    Ok(ExecOutput {
        exit_code: code,
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr,
        timed_out,
    })
}

pub(crate) async fn background(
    workspace: &Path,
    command: &str,
    mut stop: oneshot::Receiver<()>,
    ready: oneshot::Sender<Result<()>>,
    mut log: impl FnMut(String) + Send,
) -> Result<i32> {
    let workspace = workspace.to_path_buf();
    let command = command.to_owned();
    let startup = tokio::task::spawn_blocking(move || Launch::shell(&workspace, &command))
        .await
        .context("strict Unix background setup worker failed")?;
    let mut child = match startup.and_then(Launch::spawn) {
        Ok(child) => child,
        Err(error) => {
            let _ = ready.send(Err(error));
            return Ok(-1);
        }
    };
    let _ = ready.send(Ok(()));
    drop(child.process.stdin.take());
    let mut out = BufReader::new(
        child
            .process
            .stdout
            .take()
            .context("isolated stdout is unavailable")?,
    )
    .lines();
    let mut err = BufReader::new(
        child
            .process
            .stderr
            .take()
            .context("isolated stderr is unavailable")?,
    )
    .lines();
    let (mut out_open, mut err_open) = (true, true);
    let code = loop {
        tokio::select! {
            _ = &mut stop => break -1,
            status = child.process.wait() => break status?.code().unwrap_or(-1),
            result = out.next_line(), if out_open => match result? {
                Some(line) => log(line), None => out_open = false,
            },
            result = err.next_line(), if err_open => match result? {
                Some(line) => log(format!("[stderr] {line}")), None => err_open = false,
            }
        }
    };
    child.finish(code == 0).await?;
    let _ = tokio::time::timeout(Duration::from_millis(300), async {
        while let Ok(Some(line)) = out.next_line().await {
            log(line);
        }
        while let Ok(Some(line)) = err.next_line().await {
            log(format!("[stderr] {line}"));
        }
    })
    .await;
    #[cfg(target_os = "macos")]
    if code == 0 {
        log("macOS isolation uses a disposable project copy; its changes are not published".into());
    }
    Ok(code)
}

#[cfg(all(test, target_os = "macos"))]
#[tokio::test]
async fn macos_shell_reads_only_the_project_copy_and_cannot_publish() {
    let base = std::env::temp_dir()
        .canonicalize()
        .unwrap()
        .join(lizi_protocol::new_id("macos-boundary"));
    let project = base.join("project");
    std::fs::create_dir_all(&project).unwrap();
    std::fs::write(project.join("input.txt"), "fixture-input\n").unwrap();
    std::fs::write(base.join("outside.txt"), "not-for-child").unwrap();
    let outside = base
        .join("outside.txt")
        .to_string_lossy()
        .replace('\'', "'\\''");
    let command=format!("set -e; /bin/cat input.txt; if /bin/cat '{outside}' 2>/dev/null; then exit 31; fi; printf revised > input.txt; printf sandbox-ok");
    let result = capture_shell(
        &project,
        &command,
        Duration::from_secs(15),
        Arc::new(AtomicBool::new(false)),
        CommandPublication::Legacy,
    )
    .await
    .unwrap();
    let original = std::fs::read_to_string(project.join("input.txt")).unwrap();
    std::fs::remove_dir_all(&base).unwrap();
    assert_eq!(result.exit_code, 0, "{result:?}");
    assert_eq!(result.stdout, "fixture-input\nsandbox-ok");
    assert_eq!(original, "fixture-input\n");
}

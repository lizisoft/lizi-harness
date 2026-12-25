use anyhow::{Context, Result};
use lizi_protocol::SandboxMode;
use std::collections::HashMap;
use std::path::Path;
use std::process::Stdio;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::process::Command;

/// Retaining this object keeps its subprocess boundary alive. Dropping it
/// terminates the subprocess tree and discards its staging project.
pub struct IsolatedStdio {
    pub stdin: Option<Box<dyn AsyncWrite + Send + Unpin>>,
    pub stdout: Option<Box<dyn AsyncRead + Send + Unpin>>,
    pub stderr: Option<Box<dyn AsyncRead + Send + Unpin>>,
    _scope: Scope,
}

enum Scope {
    #[cfg(windows)]
    Windows {
        _child: crate::windows_native::NativeChild,
    },
    #[cfg(unix)]
    Unix { _child: crate::unix_native::Child },
    Trusted {
        _child: tokio::process::Child,
        #[cfg(windows)]
        _job: crate::os_sandbox::WindowsJobGuard,
    },
}

/// Launch an executable with its exact argument vector. Strict MCP transports
/// receive the same filesystem and network isolation as other tool children.
/// Explicitly configured variables are passed only into that child.
pub async fn launch_stdio(
    mode: SandboxMode,
    workspace: &Path,
    program: &str,
    args: &[String],
    env: &HashMap<String, String>,
) -> Result<IsolatedStdio> {
    if mode == SandboxMode::TrustedLocal {
        let mut command = Command::new(program);
        crate::strip_sensitive_process_env(command.as_std_mut());
        command
            .args(args)
            .envs(env)
            .current_dir(workspace)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(windows)]
        let job = crate::os_sandbox::WindowsJobGuard::create(64)?;
        let mut child = command
            .spawn()
            .context("could not start trusted local subprocess")?;
        #[cfg(windows)]
        job.assign_raw_handle(
            child
                .raw_handle()
                .context("missing trusted local process handle")?,
        )?;
        return Ok(IsolatedStdio {
            stdin: child.stdin.take().map(|stream| Box::new(stream) as _),
            stdout: child.stdout.take().map(|stream| Box::new(stream) as _),
            stderr: child.stderr.take().map(|stream| Box::new(stream) as _),
            _scope: Scope::Trusted {
                _child: child,
                #[cfg(windows)]
                _job: job,
            },
        });
    }
    #[cfg(windows)]
    {
        let (workspace, program, args, env) = (
            workspace.to_path_buf(),
            program.to_owned(),
            args.to_vec(),
            env.clone(),
        );
        let child = tokio::task::spawn_blocking(move || {
            crate::windows_native::Launch::new(&workspace)?.direct(&program, &args, &env)
        })
        .await
        .context("isolated subprocess worker failed")??;
        Ok(IsolatedStdio {
            stdin: Some(Box::new(tokio::fs::File::from_std(child.stdin))),
            stdout: Some(Box::new(tokio::fs::File::from_std(child.stdout))),
            stderr: Some(Box::new(tokio::fs::File::from_std(child.stderr))),
            _scope: Scope::Windows {
                _child: child.child,
            },
        })
    }
    #[cfg(unix)]
    {
        let launch = crate::unix_native::Launch::new(workspace, program, args, env)?;
        let mut child = launch.spawn()?;
        Ok(IsolatedStdio {
            stdin: child
                .process
                .stdin
                .take()
                .map(|stream| Box::new(stream) as _),
            stdout: child
                .process
                .stdout
                .take()
                .map(|stream| Box::new(stream) as _),
            stderr: child
                .process
                .stderr
                .take()
                .map(|stream| Box::new(stream) as _),
            _scope: Scope::Unix { _child: child },
        })
    }
    #[cfg(not(any(windows, unix)))]
    anyhow::bail!("strict process isolation is unavailable on this operating system")
}

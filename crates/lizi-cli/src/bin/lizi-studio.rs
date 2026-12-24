#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
#[path = "studio/tray.rs"]
mod tray;

#[cfg(windows)]
fn main() -> std::process::ExitCode {
    use clap::Parser;
    use std::process::ExitCode;

    let quiet = std::env::args_os().any(|arg| arg == "--no-open");
    let args = match Args::try_parse() {
        Ok(args) => args,
        Err(error) => {
            if error.use_stderr() && !quiet {
                tray::show_error(&error.to_string());
            }
            let _ = error.print();
            return ExitCode::from(error.exit_code() as u8);
        }
    };

    match run(args) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error:#}");
            if !quiet {
                tray::show_error(&format!("{error:#}"));
            }
            ExitCode::FAILURE
        }
    }
}

#[cfg(not(windows))]
fn main() -> std::process::ExitCode {
    eprintln!("lizi-studio is the Windows launcher. Use lizi ui on this platform.");
    std::process::ExitCode::FAILURE
}

#[cfg(windows)]
#[derive(clap::Parser)]
#[command(version, about = "栗子 Harness 的 Windows 工作台")]
struct Args {
    /// 工作区目录，默认使用 dist 的上一级
    #[arg(long)]
    workspace: Option<std::path::PathBuf>,

    /// 首选端口
    #[arg(long, default_value_t = 7860)]
    port: u16,

    /// 启动时不打开浏览器
    #[arg(long)]
    no_open: bool,
}

#[cfg(windows)]
fn run(args: Args) -> anyhow::Result<()> {
    use anyhow::Context;
    use std::time::Duration;

    let workspace = match args.workspace {
        Some(path) => path,
        None => default_workspace(&std::env::current_exe().context("无法定位启动器")?)?,
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .context("无法创建工作台运行环境")?;
    let studio = runtime.block_on(lizi_web::launch(workspace, args.port))?;
    let Some(server) = studio.server else {
        if !args.no_open {
            tray::open_url(&studio.url)?;
        }
        return Ok(());
    };

    let tray_result = tray::run(&studio.url, &server, args.no_open);
    let shutting_down = !server.is_finished();
    if shutting_down {
        server.abort();
    }
    let service_result = runtime.block_on(server);
    runtime.shutdown_timeout(Duration::from_secs(2));
    tray_result?;
    match service_result {
        Ok(result) => result,
        Err(error) if shutting_down && error.is_cancelled() => Ok(()),
        Err(error) => Err(error).context("工作台服务已停止"),
    }
}

#[cfg(windows)]
fn default_workspace(executable: &std::path::Path) -> anyhow::Result<std::path::PathBuf> {
    use anyhow::Context;

    executable
        .parent()
        .and_then(std::path::Path::parent)
        .map(std::path::Path::to_path_buf)
        .context("无法定位 dist 的上一级，请通过 --workspace 指定目录")
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use clap::Parser;
    use std::path::Path;

    #[test]
    fn studio_arguments_default_and_override() {
        let defaults = Args::try_parse_from(["lizi-studio"]).unwrap();
        assert_eq!(defaults.port, 7860);
        assert!(defaults.workspace.is_none());
        assert!(!defaults.no_open);

        let args = Args::try_parse_from([
            "lizi-studio",
            "--workspace",
            r"C:\工作 空间",
            "--port",
            "0",
            "--no-open",
        ])
        .unwrap();
        assert_eq!(args.workspace.as_deref(), Some(Path::new(r"C:\工作 空间")));
        assert_eq!(args.port, 0);
        assert!(args.no_open);
    }

    #[test]
    fn dist_parent_is_used_as_workspace() {
        let workspace = default_workspace(Path::new(r"D:\示例应用\dist\lizi-studio.exe")).unwrap();
        assert_eq!(workspace, Path::new(r"D:\示例应用"));
    }
}

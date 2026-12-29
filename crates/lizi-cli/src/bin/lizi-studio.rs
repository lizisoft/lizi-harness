#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(any(windows, target_os = "macos"))]
#[path = "../build_info.rs"]
mod build_info;

#[cfg(windows)]
#[path = "studio/tray.rs"]
mod tray;

#[cfg(target_os = "macos")]
#[path = "studio/macos_tray.rs"]
mod tray;

#[cfg(any(windows, target_os = "macos"))]
fn main() -> std::process::ExitCode {
    use clap::Parser;
    use std::process::ExitCode;

    if let Some(result) = build_info::requested() {
        return if result.is_ok() {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        };
    }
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

#[cfg(not(any(windows, target_os = "macos")))]
fn main() -> std::process::ExitCode {
    eprintln!("lizi-studio is the Windows/macOS desktop launcher. Use lizi ui on this platform.");
    std::process::ExitCode::FAILURE
}

#[cfg(any(windows, target_os = "macos"))]
#[derive(clap::Parser)]
#[command(version, about = "栗子 Harness 桌面工作台")]
struct Args {
    /// 工作区目录；便携版默认使用 dist 的上一级，安装版默认使用系统应用数据目录
    #[arg(long)]
    workspace: Option<std::path::PathBuf>,

    /// 首选端口
    #[arg(long, default_value_t = 7860)]
    port: u16,

    /// 启动时不打开窗口或浏览器
    #[arg(long)]
    no_open: bool,

    /// 使用系统默认浏览器打开，而不是独立桌面窗口
    #[arg(long)]
    browser: bool,
}

#[cfg(any(windows, target_os = "macos"))]
fn run(args: Args) -> anyhow::Result<()> {
    use anyhow::Context;
    use std::time::Duration;

    let workspace = match args.workspace {
        Some(path) => path,
        None => default_workspace(&std::env::current_exe().context("无法定位启动器")?)?,
    };
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .context("无法创建工作台运行环境")?;
    let workspace = std::path::absolute(workspace)?;
    let studio = runtime.block_on(lizi_web::launch(workspace.clone(), args.port))?;
    let Some(server) = studio.server.as_ref() else {
        if !args.no_open {
            let focused = !args.browser
                && (0..20).any(|attempt| {
                    if attempt != 0 {
                        std::thread::sleep(Duration::from_millis(50));
                    }
                    tray::focus_existing(&studio.url)
                });
            if !focused {
                tray::open_url(&studio.url)?;
            }
        }
        return Ok(());
    };

    let tray_result = tray::run(&studio.url, server, args.no_open, args.browser, &workspace);
    let service_result = runtime.block_on(studio.shutdown());
    runtime.shutdown_timeout(Duration::from_secs(2));
    tray_result?;
    service_result.context("工作台服务已停止")
}

#[cfg(any(windows, target_os = "macos"))]
fn default_workspace(executable: &std::path::Path) -> anyhow::Result<std::path::PathBuf> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(std::path::PathBuf::from);
    let local_app_data = std::env::var_os("LOCALAPPDATA").map(std::path::PathBuf::from);
    resolve_default_workspace(
        executable,
        cfg!(windows),
        home.as_deref(),
        local_app_data.as_deref(),
    )
}

#[cfg(any(windows, target_os = "macos"))]
fn resolve_default_workspace(
    executable: &std::path::Path,
    is_windows: bool,
    home: Option<&std::path::Path>,
    local_app_data: Option<&std::path::Path>,
) -> anyhow::Result<std::path::PathBuf> {
    use anyhow::anyhow;
    use std::path::Path;

    let parent = executable
        .parent()
        .ok_or_else(|| anyhow!("无法定位启动器所在目录，请通过 --workspace 指定目录"))?;

    let is_macos_app_bundle = parent
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n == "MacOS")
        && parent
            .parent()
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            .is_some_and(|n| n == "Contents")
        && parent
            .parent()
            .and_then(Path::parent)
            .and_then(Path::extension)
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("app"));

    if is_macos_app_bundle {
        let home =
            home.ok_or_else(|| anyhow!("无法定位用户主目录（HOME），请通过 --workspace 指定目录"))?;
        return Ok(home
            .join("Library")
            .join("Application Support")
            .join("LiziHarness"));
    }

    if parent
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.eq_ignore_ascii_case("dist"))
    {
        if let Some(root) = parent.parent() {
            return Ok(root.to_path_buf());
        }
    }

    if is_windows {
        if let Some(dir) = local_app_data {
            return Ok(dir.join("LiziHarness"));
        }
        if let Some(dir) = home {
            return Ok(dir.join(".lizi-harness"));
        }
        return Err(anyhow!(
            "无法定位系统应用数据目录（LOCALAPPDATA / USERPROFILE），请通过 --workspace 指定目录"
        ));
    }

    let home =
        home.ok_or_else(|| anyhow!("无法定位用户主目录（HOME），请通过 --workspace 指定目录"))?;
    Ok(home
        .join("Library")
        .join("Application Support")
        .join("LiziHarness"))
}

#[cfg(all(test, any(windows, target_os = "macos")))]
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
        assert!(!defaults.browser);

        let args = Args::try_parse_from([
            "lizi-studio",
            "--workspace",
            r"C:\工作 空间",
            "--port",
            "0",
            "--no-open",
            "--browser",
        ])
        .unwrap();
        assert_eq!(args.workspace.as_deref(), Some(Path::new(r"C:\工作 空间")));
        assert_eq!(args.port, 0);
        assert!(args.no_open);
        assert!(args.browser);
    }

    #[test]
    fn dist_parent_is_used_as_workspace() {
        let workspace = resolve_default_workspace(
            Path::new(r"D:/示例项目/dist/lizi-studio.exe"),
            true,
            Some(Path::new(r"C:/Users/Demo")),
            Some(Path::new(r"C:/Users/Demo/AppData/Local")),
        )
        .unwrap();
        assert_eq!(workspace, Path::new(r"D:/示例项目"));
    }

    #[test]
    fn macos_app_bundle_uses_application_support() {
        let workspace = resolve_default_workspace(
            Path::new("/Applications/Lizi Studio.app/Contents/MacOS/lizi-studio"),
            false,
            Some(Path::new("/Users/demo")),
            None,
        )
        .unwrap();
        assert_eq!(
            workspace,
            Path::new("/Users/demo/Library/Application Support/LiziHarness")
        );
    }

    #[test]
    fn installed_windows_binary_uses_local_app_data() {
        let workspace = resolve_default_workspace(
            Path::new(r"C:/Users/Demo/AppData/Local/Programs/Lizi Studio/lizi-studio.exe"),
            true,
            Some(Path::new(r"C:/Users/Demo")),
            Some(Path::new(r"C:/Users/Demo/AppData/Local")),
        )
        .unwrap();
        assert_eq!(
            workspace,
            Path::new(r"C:/Users/Demo/AppData/Local/LiziHarness")
        );
    }
}

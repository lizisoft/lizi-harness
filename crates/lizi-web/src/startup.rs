use crate::{routes::build_router, state::AppState};
use anyhow::{anyhow, Context, Result};
use lizi_protocol::new_id;
use lizi_store::EventStore;
use serde::{Deserialize, Serialize};
use std::{
    fs::{self, OpenOptions, TryLockError},
    io,
    net::{Ipv4Addr, SocketAddrV4},
    path::{Path, PathBuf},
    process::Command,
    time::Duration,
};
use tokio::{net::TcpListener, task::JoinHandle, time::Instant};

pub(crate) const STUDIO_SERVICE: &str = "lizi-studio";
const STARTUP_WAIT: Duration = Duration::from_secs(5);

pub struct Studio {
    pub url: String,
    /// A new listener owns the workspace lease until the task stops. Reuse returns `None`.
    pub server: Option<JoinHandle<Result<()>>>,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    #[cfg(test)]
    owner: Option<AppState>,
}

impl Studio {
    /// A second launcher has no ownership of the existing service or its terminals.
    pub async fn shutdown(self) -> Result<()> {
        if let Some(stop) = self.stop {
            let _ = stop.send(());
        }
        if let Some(server) = self.server {
            server.await.context("Studio listener task failed")??;
        }
        Ok(())
    }
}

#[derive(Serialize, Deserialize)]
struct Endpoint {
    port: u16,
    instance_id: String,
}

#[derive(Deserialize)]
struct Health {
    ok: bool,
    service: String,
    instance_id: String,
    #[serde(default)]
    version: String,
}

fn studio_url(port: u16) -> String {
    format!("http://127.0.0.1:{port}")
}

/// Returns a bound local listener or reuses the live Studio for the same workspace.
pub async fn launch(workspace: PathBuf, port: u16) -> Result<Studio> {
    fs::create_dir_all(&workspace)?;
    let app_root = workspace
        .canonicalize()
        .context("locate Studio workspace")?;
    let root_store = EventStore::default_in_workspace(&app_root)?;
    let data_dir = app_root.join(".lizi");
    let endpoint_path = data_dir.join("studio-endpoint.json");
    let lease = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(data_dir.join("studio.lock"))
        .context("open Studio workspace lease")?;
    let mut client = None;
    let deadline = Instant::now() + STARTUP_WAIT;

    loop {
        match lease.try_lock() {
            Ok(()) => break,
            Err(TryLockError::WouldBlock) => {
                if client.is_none() {
                    client = Some(health_client()?);
                }
                if let Some((url, version)) =
                    probe_existing(&endpoint_path, client.as_ref().unwrap()).await
                {
                    check_running_version(&version)?;
                    return Ok(Studio {
                        url,
                        server: None,
                        stop: None,
                        #[cfg(test)]
                        owner: None,
                    });
                }
                if Instant::now() >= deadline {
                    return Err(anyhow!(
                        "当前工作区的 Studio 正在启动或健康检查超时，请稍后重试。"
                    ));
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            Err(TryLockError::Error(error)) => {
                return Err(error).context("acquire Studio workspace lease")
            }
        }
    }

    let listener = bind_available(port).await?;
    let port = listener.local_addr()?.port();
    let instance_id = new_id("studio");
    let state = AppState::from_workspace(&app_root, root_store, instance_id.clone());
    #[cfg(test)]
    let owner = state.clone();
    publish_endpoint(&endpoint_path, &Endpoint { port, instance_id })?;
    let (stop, stopping) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        // Keep the workspace lease until all terminals have closed. Dropping
        // the listener alone does not stop already detached chat tasks.
        let _lease = lease;
        let scheduler = crate::jobs::scheduler(state.clone());
        tokio::pin!(scheduler);
        let mut scheduler_finished = false;
        let result = tokio::select! {
            result = axum::serve(listener, build_router(state.clone())) => result,
            Ok(()) = stopping => Ok(()),
            _ = &mut scheduler => {
                scheduler_finished = true;
                Err(io::Error::other("定时任务服务意外停止"))
            },
        };
        crate::jobs::shutdown(&state);
        if let Ok(runs) = state.active_runs.lock() {
            for control in runs.values() {
                control.abort();
            }
        }
        if !scheduler_finished {
            scheduler.await;
        }
        state.processes.shutdown().await?;
        result?;
        Ok(())
    });
    Ok(Studio {
        url: studio_url(port),
        server: Some(server),
        stop: Some(stop),
        #[cfg(test)]
        owner: Some(owner),
    })
}

async fn bind_available(preferred: u16) -> Result<TcpListener> {
    for port in preferred..=u16::MAX {
        let address = SocketAddrV4::new(Ipv4Addr::LOCALHOST, port);
        match TcpListener::bind(address).await {
            Ok(listener) => return Ok(listener),
            Err(error)
                if port != 0
                    && matches!(
                        error.kind(),
                        io::ErrorKind::AddrInUse | io::ErrorKind::PermissionDenied
                    ) =>
            {
                continue
            }
            Err(error) => return Err(error).with_context(|| format!("bind Studio to {address}")),
        }
    }
    TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .context("bind Studio to an available loopback port")
}

// Never silently fall back to the old interface or terminate a live user turn.
fn check_running_version(running: &str) -> Result<()> {
    let current = env!("CARGO_PKG_VERSION");
    if running == current {
        return Ok(());
    }
    let previous = if !running.is_empty()
        && running.len() <= 30
        && running
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'-' | b'+'))
    {
        running
    } else {
        "其他版本"
    };
    Err(anyhow!("后台仍在运行栗子 {previous}，当前启动器为 {current}。请先保存草稿并等正在执行的任务结束，再从系统托盘或菜单栏选择「退出服务」，然后重新打开栗子。仅关闭窗口会保留后台服务。"))
}

async fn probe_existing(path: &Path, client: &reqwest::Client) -> Option<(String, String)> {
    let endpoint: Endpoint = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
    if endpoint.port == 0 {
        return None;
    }
    let url = studio_url(endpoint.port);
    let health = probe_health(&url, client).await?;
    (health.instance_id == endpoint.instance_id).then_some((url, health.version))
}

fn health_client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_millis(400))
        .build()?)
}

async fn probe_health(url: &str, client: &reqwest::Client) -> Option<Health> {
    let mut response = client
        .get(format!("{url}/api/health"))
        .send()
        .await
        .ok()?
        .error_for_status()
        .ok()?;
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.ok()? {
        if body.len() + chunk.len() > 4096 {
            return None;
        }
        body.extend_from_slice(&chunk);
    }
    let health: Health = serde_json::from_slice(&body).ok()?;
    let suffix = health.instance_id.strip_prefix("studio_")?;
    (health.ok
        && health.service == STUDIO_SERVICE
        && suffix.len() == 12
        && suffix.bytes().all(|byte| byte.is_ascii_hexdigit()))
    .then_some(health)
}

fn publish_endpoint(path: &Path, endpoint: &Endpoint) -> Result<()> {
    let temp = path.with_file_name(format!(".{}.tmp", new_id("studio_endpoint")));
    let bytes = serde_json::to_vec(endpoint)?;
    if let Err(error) = fs::write(&temp, bytes).and_then(|()| fs::rename(&temp, path)) {
        let _ = fs::remove_file(temp);
        return Err(error).context("publish bound Studio endpoint");
    }
    Ok(())
}

pub async fn serve(workspace: PathBuf, port: u16) -> Result<()> {
    let mut studio = launch(workspace, port).await?;
    let url = &studio.url;
    println!("=== Lizi Harness Studio v{} ===", env!("CARGO_PKG_VERSION"));
    println!("URL: {url}");
    if let Some(server) = &mut studio.server {
        tokio::select! {
            result = server => result.context("Studio listener task failed")??,
            signal = tokio::signal::ctrl_c() => {
                studio.shutdown().await?;
                signal?;
            }
        }
    } else if let Err(error) = open_browser(url) {
        eprintln!("已复用此工作区的 Studio。浏览器启动失败，请打开 {url}。{error}");
    }
    Ok(())
}

fn open_browser(url: &str) -> io::Result<()> {
    #[cfg(windows)]
    let mut browser = Command::new("rundll32.exe");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        browser
            .arg("url.dll,FileProtocolHandler")
            .creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(target_os = "macos")]
    let mut browser = Command::new("open");
    #[cfg(all(not(windows), not(target_os = "macos")))]
    let mut browser = Command::new("xdg-open");
    lizi_sandbox::strip_sensitive_process_env(&mut browser);
    browser.arg(url).spawn()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Workspace(PathBuf);

    impl Workspace {
        fn new() -> Self {
            Self(std::env::temp_dir().join(new_id("lizi_studio_test")))
        }
    }

    impl Drop for Workspace {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn port(url: &str) -> u16 {
        reqwest::Url::parse(url).unwrap().port().unwrap()
    }

    #[test]
    fn upgrades_cannot_silently_reuse_a_stale_service() {
        check_running_version(env!("CARGO_PKG_VERSION")).unwrap();
        let err = check_running_version("2.1.0").unwrap_err().to_string();
        assert!(
            err.contains("退出服务")
                && err.contains("2.1.0")
                && err.contains(env!("CARGO_PKG_VERSION"))
        );
        assert!(!check_running_version("bad\nvalue")
            .unwrap_err()
            .to_string()
            .contains("bad"));
    }

    #[tokio::test]
    async fn only_the_owner_closes_running_terminals_before_returning() {
        let root = Workspace::new();
        let first = launch(root.0.clone(), 0).await.unwrap();
        let manager = first.owner.as_ref().unwrap().processes.clone();
        let hold = if cfg!(windows) {
            "Read-Host 'hold'"
        } else {
            "read line"
        };
        let terminal = manager.start_pty(hold, &root.0).await.unwrap();
        let second = launch(root.0.clone(), 0).await.unwrap();
        assert_eq!(first.url, second.url);
        second.shutdown().await.unwrap();
        assert!(manager.running_in(&root.0).await);
        first.shutdown().await.unwrap();
        let result = manager.logs(&terminal.id, 10).await.unwrap();
        assert!(!result.running);
        assert!(result.exit_code.is_some());
        assert!(manager.start_pty(hold, &root.0).await.is_err());
    }

    #[tokio::test]
    async fn simultaneous_launches_share_the_same_workspace_and_release_the_lease() {
        let root = Workspace::new();
        let (first, second) = tokio::join!(launch(root.0.clone(), 0), launch(root.0.clone(), 8191));
        let first = first.unwrap();
        let second = second.unwrap();
        assert_eq!(first.url, second.url);
        assert_ne!(port(&first.url), 0);
        assert_ne!(first.server.is_some(), second.server.is_some());
        assert!(probe_health(&first.url, &health_client().unwrap())
            .await
            .is_some());

        let server = first.server.or(second.server).unwrap();
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        let replacement = launch(root.0.clone(), 0).await.unwrap();
        let task = replacement
            .server
            .expect("closing the listener releases its lease");
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn preferred_port_in_use_switches_to_a_free_local_port() {
        let foreign = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let foreign_port = foreign.local_addr().unwrap().port();
        let root = Workspace::new();
        let studio = launch(root.0.clone(), foreign_port).await.unwrap();
        assert_ne!(port(&studio.url), foreign_port);
        assert!(probe_health(&studio.url, &health_client().unwrap())
            .await
            .is_some());

        let server = studio.server.unwrap();
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }

    #[tokio::test]
    async fn different_workspaces_use_separate_studio_instances() {
        let first_root = Workspace::new();
        let second_root = Workspace::new();
        let first = launch(first_root.0.clone(), 0).await.unwrap();
        let second = launch(second_root.0.clone(), port(&first.url))
            .await
            .unwrap();
        assert_ne!(first.url, second.url);

        for studio in [first, second] {
            let server = studio.server.unwrap();
            server.abort();
            assert!(server.await.unwrap_err().is_cancelled());
        }
    }
}

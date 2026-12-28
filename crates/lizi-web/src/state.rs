use anyhow::Result;
use lizi_runtime::RunControl;
use lizi_sandbox::ProcessManager;
use lizi_store::{EventStore, McpServerConfig};
use lizi_tools::{McpClient, McpRemoteTool, Tool};
use std::{
    collections::HashMap,
    fs,
    path::PathBuf,
    sync::{Arc, Mutex, RwLock},
};
use tokio::sync::Mutex as AsyncMutex;

/// Persistent MCP client pool so stdio MCP servers stay warm across chat turns
/// instead of respawning child processes on every message.
#[derive(Default)]
pub(crate) struct McpPool {
    cached_configs: Vec<McpServerConfig>,
    servers: HashMap<usize, (Arc<McpClient>, Vec<Arc<dyn Tool>>)>,
    cached_scope: Option<(PathBuf, lizi_protocol::SandboxMode)>,
    pub(crate) cached_tools: Vec<Arc<dyn Tool>>,
    pub(crate) status_notes: Vec<String>,
    pub(crate) initialized: bool,
}

impl McpPool {
    pub(crate) async fn resolve_tools(
        &mut self,
        configs: &[McpServerConfig],
        workspace: &std::path::Path,
        mode: lizi_protocol::SandboxMode,
    ) -> Vec<Arc<dyn Tool>> {
        let enabled: Vec<McpServerConfig> = configs.iter().filter(|c| c.enabled).cloned().collect();
        let scope = (workspace.to_path_buf(), mode);
        if self.cached_configs != enabled || self.cached_scope.as_ref() != Some(&scope) {
            self.invalidate();
            self.cached_configs = enabled.clone();
            self.cached_scope = Some(scope);
        }
        self.servers.retain(|_, (client, _)| client.is_usable());
        if self.initialized && self.servers.len() == enabled.len() {
            return self.cached_tools.clone();
        }

        // Only rediscover missing servers. Never retry a tools/call here.
        self.initialized = false;
        self.cached_tools.clear();
        self.status_notes.clear();
        for (index, cfg) in enabled.iter().enumerate() {
            if let Some((_, tools)) = self.servers.get(&index) {
                self.cached_tools.extend(tools.iter().cloned());
                self.status_notes.push(format!(
                    "MCP '{}': connected ({} tools)", cfg.name, tools.len()
                ));
                continue;
            }
            match McpClient::connect_in(cfg, workspace, mode).await {
                Ok(client) => {
                    let client = Arc::new(client);
                    match client.list_tools().await {
                        Ok(tools) => {
                            let count = tools.len();
                            let start = self.cached_tools.len();
                            for info in tools {
                                let remote =
                                    McpRemoteTool::new(cfg.name.clone(), Arc::clone(&client), info);
                                self.cached_tools.push(Arc::new(remote));
                            }
                            self.servers
                                .insert(index, (client, self.cached_tools[start..].to_vec()));
                            self.status_notes
                                .push(format!("MCP '{}': connected ({} tools)", cfg.name, count));
                        }
                        Err(e) => {
                            self.status_notes
                                .push(format!("MCP '{}': tools/list failed: {}", cfg.name, e));
                        }
                    }
                }
                Err(e) => {
                    self.status_notes
                        .push(format!("MCP '{}': connect failed: {}", cfg.name, e));
                }
            }
        }
        self.initialized = true;
        self.cached_tools.clone()
    }

    pub(crate) fn invalidate(&mut self) {
        self.initialized = false;
        self.cached_scope = None;
        self.cached_configs.clear();
        self.servers.clear();
        self.cached_tools.clear();
        self.status_notes.clear();
    }
}

#[cfg(test)]
mod mcp_pool_tests {
    use super::*;
    use serde_json::{json, Value};
    use std::io::{BufRead, Write};

    #[test]
    fn disconnect_fixture() {
        if std::env::var("LIZI_POOL_FIXTURE").as_deref() != Ok("yes") {
            return;
        }
        let mut out = std::io::stdout().lock();
        for line in std::io::stdin().lock().lines() {
            let request: Value = serde_json::from_str(&line.unwrap()).unwrap();
            let result = match request["method"].as_str().unwrap() {
                "initialize" => json!({}),
                "notifications/initialized" => continue,
                "tools/list" => json!({"tools": [{"name": "disconnect"}]}),
                "tools/call" => return,
                _ => panic!("unexpected method"),
            };
            let reply = json!({"jsonrpc":"2.0", "id":request["id"], "result":result});
            writeln!(out, "\n{reply}").unwrap();
            out.flush().unwrap();
        }
    }

    #[tokio::test]
    async fn reconnect_only_disconnected_server() {
        let root = std::env::temp_dir().join(lizi_protocol::new_id("mcp_pool"));
        fs::create_dir(&root).unwrap();
        let configs = ["first", "second"].map(|name| McpServerConfig {
            name: name.into(),
            command: std::env::current_exe().unwrap().to_str().unwrap().into(),
            args: vec![
                "--exact".into(),
                "state::mcp_pool_tests::disconnect_fixture".into(),
                "--nocapture".into(),
            ],
            env: [("LIZI_POOL_FIXTURE".into(), "yes".into())].into(),
            enabled: true,
        });
        let mut pool = McpPool::default();
        let mode = lizi_protocol::SandboxMode::TrustedLocal;
        let first = pool.resolve_tools(&configs, &root, mode).await;
        assert_eq!(first.len(), 2);
        let warm = pool.resolve_tools(&configs, &root, mode).await;
        assert!(Arc::ptr_eq(&first[0], &warm[0]));
        assert!(pool.servers[&0].0.call_tool("disconnect", json!({})).await.is_err());
        let next = pool.resolve_tools(&configs, &root, mode).await;
        assert!(!Arc::ptr_eq(&first[0], &next[0]));
        assert!(Arc::ptr_eq(&first[1], &next[1]));
        drop((first, warm, next, pool));
        let _ = fs::remove_dir_all(root);
    }
}

pub(crate) fn clean_display_path(path: &std::path::Path) -> String {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        return format!(r"\\{rest}");
    }
    raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_string()
}

fn norm_ws_key(raw: &str) -> String {
    let cleaned = if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        format!(r"\\{rest}")
    } else {
        raw.strip_prefix(r"\\?\").unwrap_or(raw).to_string()
    };
    #[cfg(windows)]
    {
        cleaned
            .replace('/', "\\")
            .trim_end_matches('\\')
            .to_lowercase()
    }
    #[cfg(not(windows))]
    {
        cleaned.trim_end_matches('/').to_string()
    }
}

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) instance_id: String,
    pub(crate) root_store: EventStore,
    pub(crate) general_workspace: PathBuf,
    pub(crate) active_workspace: Arc<RwLock<Option<PathBuf>>>,
    /// Held until an interactive run finishes, including approval waits.
    pub(crate) project_lease: Arc<tokio::sync::RwLock<()>>,
    /// A local compatibility exception never survives a restart or a project change.
    pub(crate) trusted_workspace: Arc<RwLock<Option<PathBuf>>>,
    pub(crate) active_runs: Arc<Mutex<HashMap<String, RunControl>>>,
    pub(crate) processes: Arc<ProcessManager>,
    pub(crate) mcp_pool: Arc<AsyncMutex<McpPool>>,
    pub(crate) jobs: Arc<crate::jobs::JobStore>,
    pub(crate) channels: crate::channels::ChannelStore,
}

impl AppState {
    pub(crate) fn from_workspace(
        app_root: &std::path::Path,
        root_store: EventStore,
        instance_id: String,
    ) -> Self {
        let general_workspace = app_root.join(".lizi").join("scratch");
        let _ = fs::create_dir_all(&general_workspace);

        // Do NOT force-register the app's own install directory as a user project!
        // Start in clean General Chat (no-project) mode unless the user already selected a valid project.
        let mut cfg = root_store.load_config();
        let initial_project_ws: Option<PathBuf> = cfg
            .active_project_id
            .as_deref()
            .and_then(|aid| cfg.projects.iter().find(|p| p.id == aid))
            .and_then(|p| {
                let path = PathBuf::from(&p.path);
                if path.is_dir() {
                    Some(path.canonicalize().unwrap_or(path))
                } else {
                    None
                }
            });
        if initial_project_ws.is_none() && cfg.active_project_id.is_some() {
            cfg.active_project_id = None;
            let _ = root_store.save_config(&cfg);
        }

        Self {
            instance_id,
            jobs: Arc::new(crate::jobs::JobStore::open(
                root_store.config_path().with_file_name("jobs.json"),
            )),
            channels: crate::channels::ChannelStore::new(
                root_store.config_path().with_file_name("channels.json"),
            ),
            root_store,
            general_workspace,
            active_workspace: Arc::new(RwLock::new(initial_project_ws)),
            project_lease: Arc::new(tokio::sync::RwLock::new(())),
            trusted_workspace: Arc::new(RwLock::new(None)),
            active_runs: Arc::new(Mutex::new(HashMap::new())),
            processes: Arc::new(ProcessManager::new()),
            mcp_pool: Arc::new(AsyncMutex::new(McpPool::default())),
        }
    }

    /// Returns `Some(path)` only when a user project folder is currently active; `None` in General Chat mode.
    pub(crate) fn current_project_workspace(&self) -> Option<PathBuf> {
        self.active_workspace
            .read()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    pub(crate) fn execution_mode_for(&self, root: &std::path::Path) -> lizi_protocol::SandboxMode {
        if self.root_store.load_config().sandbox_mode == lizi_protocol::SandboxMode::TrustedLocal
            || self
                .trusted_workspace
                .read()
                .is_ok_and(|p| p.as_deref() == Some(root))
        {
            lizi_protocol::SandboxMode::TrustedLocal
        } else {
            lizi_protocol::SandboxMode::OsNative
        }
    }
    pub(crate) fn clear_project_trust(&self) {
        if let Ok(mut pool) = self.mcp_pool.try_lock() {
            pool.invalidate();
        }
    }

    /// Returns the active project workspace, or the isolated scratch directory in General Chat mode.
    pub(crate) fn effective_workspace(&self) -> PathBuf {
        self.current_project_workspace()
            .unwrap_or_else(|| self.general_workspace.clone())
    }

    pub(crate) fn current_workspace_display(&self) -> String {
        self.current_project_workspace()
            .map(|p| clean_display_path(&p))
            .unwrap_or_default()
    }

    pub(crate) fn current_store(&self) -> Result<EventStore> {
        match self.current_project_workspace() {
            Some(ws) => EventStore::default_in_workspace(ws),
            None => Ok(self.root_store.clone()),
        }
    }

    pub(crate) fn store_shares_root(&self, workspace: &std::path::Path) -> bool {
        let Some(root_dir) = self.root_store.config_path().parent().map(PathBuf::from) else {
            return false;
        };
        let root_real = root_dir.canonicalize().unwrap_or(root_dir);
        let ws_lizi = workspace.join(".lizi");
        let ws_real = ws_lizi.canonicalize().unwrap_or(ws_lizi);
        norm_ws_key(&root_real.to_string_lossy()) == norm_ws_key(&ws_real.to_string_lossy())
    }

    /// When a user opens the portable app root itself as a project, General Chat
    /// and that project physically share `.lizi/sessions`. Filter by recorded
    /// session workspace so each bucket only shows its own conversations.
    pub(crate) fn filter_sessions_for_scope(
        &self,
        workspace: Option<&std::path::Path>,
        sessions: Vec<lizi_protocol::SessionSummary>,
    ) -> Vec<lizi_protocol::SessionSummary> {
        let general_real = self
            .general_workspace
            .canonicalize()
            .unwrap_or_else(|_| self.general_workspace.clone());
        let general_key = norm_ws_key(&general_real.to_string_lossy());
        match workspace {
            Some(ws) => {
                if !self.store_shares_root(ws) {
                    return sessions;
                }
                sessions
                    .into_iter()
                    .filter(|s| {
                        let key = norm_ws_key(&s.workspace);
                        key.is_empty() || key != general_key
                    })
                    .collect()
            }
            None => {
                let root_parent_key = self
                    .root_store
                    .config_path()
                    .parent()
                    .and_then(|p| p.parent())
                    .map(|p| {
                        let real = p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
                        norm_ws_key(&real.to_string_lossy())
                    });
                let colliding: Vec<String> = self
                    .root_store
                    .load_config()
                    .projects
                    .into_iter()
                    .filter(|p| self.store_shares_root(std::path::Path::new(&p.path)))
                    .map(|p| {
                        let pb = PathBuf::from(&p.path);
                        let real = pb.canonicalize().unwrap_or(pb);
                        norm_ws_key(&real.to_string_lossy())
                    })
                    .collect();
                if colliding.is_empty() && root_parent_key.is_none() {
                    return sessions;
                }
                sessions
                    .into_iter()
                    .filter(|s| {
                        let key = norm_ws_key(&s.workspace);
                        key == general_key
                            || (root_parent_key.as_deref() != Some(key.as_str())
                                && !colliding.iter().any(|c| c == &key))
                    })
                    .collect()
            }
        }
    }
}

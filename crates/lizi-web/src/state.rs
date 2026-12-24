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
    pub(crate) cached_tools: Vec<Arc<dyn Tool>>,
    pub(crate) status_notes: Vec<String>,
    pub(crate) initialized: bool,
}

impl McpPool {
    pub(crate) async fn resolve_tools(
        &mut self,
        configs: &[McpServerConfig],
    ) -> Vec<Arc<dyn Tool>> {
        let enabled: Vec<McpServerConfig> = configs.iter().filter(|c| c.enabled).cloned().collect();
        if self.initialized && self.cached_configs == enabled {
            return self.cached_tools.clone();
        }

        // Drop old clients first (kill_on_drop terminates stale child processes cleanly)
        self.cached_tools.clear();
        self.status_notes.clear();
        self.cached_configs = enabled.clone();

        for cfg in &enabled {
            match McpClient::connect(cfg).await {
                Ok(client) => {
                    let client = Arc::new(client);
                    match client.list_tools().await {
                        Ok(tools) => {
                            let count = tools.len();
                            for info in tools {
                                let remote =
                                    McpRemoteTool::new(cfg.name.clone(), Arc::clone(&client), info);
                                self.cached_tools.push(Arc::new(remote));
                            }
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
        self.cached_configs.clear();
        self.cached_tools.clear();
        self.status_notes.clear();
    }
}

fn clean_display_path(path: &std::path::Path) -> String {
    let raw = path.to_string_lossy();
    raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_string()
}

#[derive(Clone)]
pub(crate) struct AppState {
    pub(crate) instance_id: String,
    pub(crate) root_store: EventStore,
    pub(crate) general_workspace: PathBuf,
    pub(crate) active_workspace: Arc<RwLock<Option<PathBuf>>>,
    pub(crate) active_runs: Arc<Mutex<HashMap<String, RunControl>>>,
    pub(crate) processes: Arc<ProcessManager>,
    pub(crate) mcp_pool: Arc<AsyncMutex<McpPool>>,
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
            root_store,
            general_workspace,
            active_workspace: Arc::new(RwLock::new(initial_project_ws)),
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
}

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
                    "MCP '{}': connected ({} tools)",
                    cfg.name,
                    tools.len()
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
        assert!(pool.servers[&0]
            .0
            .call_tool("disconnect", json!({}))
            .await
            .is_err());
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

/// Compare existing filesystem objects so aliases, short names and case-sensitive
/// Windows directories behave like their actual filesystem rather than the UI spelling.
pub(crate) fn same_workspace(left: &std::path::Path, right: &std::path::Path) -> bool {
    if left == right {
        return true;
    }
    if let Ok(same) = same_file::is_same_file(left, right) {
        return same;
    }
    match (left.canonicalize(), right.canonicalize()) {
        (Ok(left), Ok(right)) => left == right,
        _ => false,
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
    /// Last successful document protocol negotiation, scoped to one Studio.
    /// No credentials, model client, messages or document state are cached.
    pub(crate) revision_transport: Arc<Mutex<Option<(String, std::time::Instant)>>>,
    pub(crate) jobs: Arc<crate::jobs::JobStore>,
    pub(crate) channels: crate::channels::ChannelStore,
}

impl AppState {
    /// History and project lists read the same scope as live turns. Let a
    /// short refresh drain instead of reporting a non-existent running task.
    /// Never queue a switch behind an approval or a genuinely active run.
    pub(crate) async fn change_scope(&self) -> Result<tokio::sync::RwLockWriteGuard<'_, ()>, ()> {
        // The lease is authoritative. A controller listed by a separate
        // workspace does not itself own the current project.
        if let Ok(exclusive) = self.project_lease.try_write() {
            return Ok(exclusive);
        }
        if self
            .active_runs
            .lock()
            .map_or(true, |runs| !runs.is_empty())
        {
            return Err(());
        }
        tokio::time::timeout(
            std::time::Duration::from_millis(750),
            self.project_lease.write(),
        )
        .await
        .map_err(|_| ())
    }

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
            revision_transport: Arc::default(),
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
        // The sessions directory can itself be aliased independently of .lizi.
        same_workspace(
            &self.root_store.config_path().with_file_name("sessions"),
            &workspace.join(".lizi").join("sessions"),
        )
    }

    /// A caller must hold the project lease through any operations that use the
    /// selected workspace and store. Explicit empty ID means General Chat;
    /// missing ID preserves compatibility with older callers.
    pub(crate) fn project_id_matches(&self, requested: Option<&str>) -> bool {
        let Some(requested) = requested else {
            return true;
        };
        let cfg = self.root_store.load_config();
        let active = cfg.active_project_id.as_deref().unwrap_or("");
        if active != requested {
            return false;
        }
        match self.current_project_workspace() {
            Some(workspace) => cfg.projects.iter().any(|p| {
                p.id == active && same_workspace(std::path::Path::new(&p.path), &workspace)
            }),
            None => active.is_empty(),
        }
    }

    /// In a shared store, the immutable SessionStarted workspace is the only
    /// reliable scope. An old trace without a usable workspace stays in the
    /// General Chat bucket in the root store. In a dedicated project store, old
    /// traces with no workspace or whose workspace was moved keep their history.
    fn session_matches_scope(&self, workspace: Option<&std::path::Path>, recorded: &str) -> bool {
        let recorded = std::path::Path::new(recorded);
        let legacy = !recorded.is_absolute();
        let is_general = !legacy && same_workspace(recorded, &self.general_workspace);
        let missing = matches!(recorded.try_exists(), Ok(false));
        // A portable app may have moved. Its former reserved scratch path is
        // recognizable only when that old location no longer exists.
        let old_scratch =
            !legacy && missing && recorded.ends_with(std::path::Path::new(".lizi").join("scratch"));
        let Some(workspace) = workspace else {
            return legacy || is_general || old_scratch;
        };
        if self.store_shares_root(workspace) {
            return !legacy && !is_general && !old_scratch && same_workspace(recorded, workspace);
        }
        if !legacy && same_workspace(recorded, workspace) {
            return true;
        }
        // A .lizi or sessions symlink to another project's store cannot claim
        // unknown or migrated traces. Assign those to the physical store owner.
        let Ok(canonical_workspace) = workspace.canonicalize() else {
            return false;
        };
        let expected_sessions = canonical_workspace.join(".lizi").join("sessions");
        let owns_store = expected_sessions
            .canonicalize()
            .is_ok_and(|actual| actual == expected_sessions);
        owns_store && (legacy || (!is_general && missing))
    }

    pub(crate) fn filter_sessions_for_scope(
        &self,
        workspace: Option<&std::path::Path>,
        sessions: Vec<lizi_protocol::SessionSummary>,
    ) -> Vec<lizi_protocol::SessionSummary> {
        let mut scoped = HashMap::new();
        sessions
            .into_iter()
            .filter(|s| {
                s.kind == lizi_protocol::SessionKind::Chat
                    && *scoped
                        .entry(s.workspace.clone())
                        .or_insert_with(|| self.session_matches_scope(workspace, &s.workspace))
            })
            .collect()
    }

    /// Apply the same scope and effective-kind check to direct ID lookups as to
    /// lists. Summarization also recognizes legacy internal traces without meta.
    pub(crate) fn authorize_session(
        &self,
        store: &EventStore,
        workspace: Option<&std::path::Path>,
        id: &str,
    ) -> std::result::Result<(), (axum::http::StatusCode, String)> {
        use axum::http::StatusCode;
        let missing = || (StatusCode::NOT_FOUND, "找不到当前项目中的会话。".to_owned());
        let sessions = store
            .config_path()
            .with_file_name("sessions")
            .canonicalize()
            .map_err(|_| missing())?;
        let session_dir = store.session_dir(id);
        let actual = session_dir.canonicalize().map_err(|_| missing())?;
        // Do not accept a symlink or an alternate spelling of an ID. The
        // active run registry is keyed by the canonical ID, including case.
        if actual.parent() != Some(sessions.as_path())
            || actual.file_name() != Some(std::ffi::OsStr::new(id))
            || !session_dir
                .symlink_metadata()
                .is_ok_and(|meta| meta.is_dir() && !meta.is_symlink())
        {
            return Err(missing());
        }
        let summary = store.summarize_session(id).map_err(|_| missing())?;
        if !self.session_matches_scope(workspace, &summary.workspace) {
            return Err(missing());
        }
        if summary.kind != lizi_protocol::SessionKind::Chat {
            return Err((
                StatusCode::FORBIDDEN,
                "内部运行记录请从任务面板查看。".to_owned(),
            ));
        }
        Ok(())
    }
}

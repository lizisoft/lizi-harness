mod attachments;
mod knowledge;
pub use knowledge::*;
mod fork_resources;
mod session_index;
mod trace_recovery;

use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use lizi_protocol::{
    new_id, EventId, EventKind, ExecutionMode, MemoryEntry, OutputDetail, ReasoningEffort,
    SandboxMode, SessionId, SessionKind, SessionMeta, SessionSummary, TraceEvent, Usage,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// Persisted user model & API key profile saved in `.lizi/config.json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelProfile {
    pub id: String,
    pub label: String,
    /// "mock" | "openai" | "anthropic"
    pub provider: String,
    pub api_base: String,
    pub api_key: String,
    pub model: String,
    #[serde(default)]
    pub available_models: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub visible_models: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectEntry {
    pub id: String,
    pub name: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct McpServerConfig {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

fn default_true() -> bool {
    true
}

/// Model selection is never allowed to change provider, API endpoint or credential.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelRouting {
    pub enabled: bool,
    pub image: String,
    pub project: String,
    pub long_context: String,
    pub worker: String,
    pub short_chat: String,
    pub long_threshold: Option<usize>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelPolicy {
    pub discovered: HashMap<String, serde_json::Value>,
    pub overrides: HashMap<String, serde_json::Value>,
    pub routing: ModelRouting,
    pub chat_fallback: bool,
    /// Only explicitly authorized candidates on this profile can be selected.
    pub auto_models: Vec<String>,
    /// Opaque revision, rotated when credentials change. Never derived from a key.
    #[serde(skip_serializing_if = "String::is_empty")]
    pub credential_revision: String,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ModelPreference {
    #[default]
    Auto,
    Fast,
    Deep,
    Manual,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ReplyLanguage {
    #[default]
    Auto,
    Chinese,
    TraditionalChinese,
    English,
}
impl ReplyLanguage {
    pub fn instruction(self) -> &'static str {
        match self {
            Self::Auto => "",
            Self::Chinese => "\nUse Simplified Chinese for replies by default, unless the user specifies otherwise.",
            Self::TraditionalChinese => "\nUse Traditional Chinese for replies by default, unless the user specifies otherwise.",
            Self::English => "\nUse English for replies by default, unless the user specifies otherwise.",
        }
    }
}

fn default_spending_limit() -> f64 {
    2.0
}
fn new_step_limit() -> usize {
    60
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HarnessConfig {
    pub active_profile_id: String,
    #[serde(default)]
    pub model_preference: ModelPreference,
    #[serde(default)]
    pub manual_autonomy: bool,
    #[serde(default)]
    pub reply_language: ReplyLanguage,
    #[serde(default)]
    pub reopen_recent: bool,
    #[serde(default = "new_step_limit")]
    pub max_steps: usize,
    #[serde(default = "default_spending_limit")]
    pub max_cost_usd: f64,
    #[serde(default)]
    pub autonomy: serde_json::Value,
    #[serde(default)]
    pub model_policies: HashMap<String, ModelPolicy>,
    #[serde(default)]
    pub reasoning_effort: ReasoningEffort,
    #[serde(default)]
    pub execution_mode: ExecutionMode,
    #[serde(default)]
    pub sandbox_mode: SandboxMode,
    #[serde(default)]
    pub auto_verify_command: String,
    /// Checks are keyed by the user-selected project. They never follow the active tab.
    #[serde(default)]
    pub browser_checks: HashMap<String, serde_json::Value>,
    #[serde(default = "default_theme")]
    pub theme: String,
    #[serde(default)]
    pub output_detail: OutputDetail,
    /// Include a repository map in project context.
    #[serde(default = "default_true")]
    pub repo_map_enabled: bool,
    pub profiles: Vec<ModelProfile>,
    #[serde(default)]
    pub projects: Vec<ProjectEntry>,
    #[serde(default)]
    pub active_project_id: Option<String>,
    #[serde(default)]
    pub mcp_servers: Vec<McpServerConfig>,
}

fn default_theme() -> String {
    "light".into()
}

impl Default for HarnessConfig {
    fn default() -> Self {
        Self {
            active_profile_id: "mock".into(),
            model_preference: ModelPreference::Auto,
            manual_autonomy: false,
            reply_language: ReplyLanguage::Auto,
            reopen_recent: false,
            max_steps: new_step_limit(),
            max_cost_usd: default_spending_limit(),
            autonomy: serde_json::Value::Null,
            model_policies: HashMap::new(),
            reasoning_effort: ReasoningEffort::Off,
            execution_mode: ExecutionMode::Ask,
            sandbox_mode: SandboxMode::OsNative,
            auto_verify_command: String::new(),
            browser_checks: HashMap::new(),
            theme: "light".into(),
            output_detail: OutputDetail::Balanced,
            repo_map_enabled: true,
            projects: Vec::new(),
            active_project_id: None,
            mcp_servers: Vec::new(),
            profiles: vec![
                ModelProfile {
                    id: "deepseek".into(),
                    label: "DeepSeek".into(),
                    provider: "openai".into(),
                    api_base: "https://api.deepseek.com/v1".into(),
                    api_key: "".into(),
                    model: "".into(),
                    available_models: vec![],
                    visible_models: vec![],
                },
                ModelProfile {
                    id: "dashscope".into(),
                    label: "阿里云百炼 (Qwen)".into(),
                    provider: "openai".into(),
                    api_base: "https://dashscope.aliyuncs.com/compatible-mode/v1".into(),
                    api_key: "".into(),
                    model: "".into(),
                    available_models: vec![],
                    visible_models: vec![],
                },
                ModelProfile {
                    id: "volcengine".into(),
                    label: "火山引擎（豆包 / 方舟）".into(),
                    provider: "openai".into(),
                    api_base: "https://ark.cn-beijing.volces.com/api/v3".into(),
                    api_key: "".into(),
                    model: "".into(),
                    available_models: vec![],
                    visible_models: vec![],
                },
                ModelProfile {
                    id: "siliconflow".into(),
                    label: "硅基流动（SiliconFlow）".into(),
                    provider: "openai".into(),
                    api_base: "https://api.siliconflow.cn/v1".into(),
                    api_key: "".into(),
                    model: "".into(),
                    available_models: vec![],
                    visible_models: vec![],
                },
                ModelProfile {
                    id: "moonshot".into(),
                    label: "月之暗面（Kimi）".into(),
                    provider: "openai".into(),
                    api_base: "https://api.moonshot.cn/v1".into(),
                    api_key: "".into(),
                    model: "".into(),
                    available_models: vec![],
                    visible_models: vec![],
                },
                ModelProfile {
                    id: "zhipu".into(),
                    label: "智谱 AI（GLM）".into(),
                    provider: "openai".into(),
                    api_base: "https://open.bigmodel.cn/api/paas/v4".into(),
                    api_key: "".into(),
                    model: "".into(),
                    available_models: vec![],
                    visible_models: vec![],
                },
                ModelProfile {
                    id: "openai".into(),
                    label: "OpenAI".into(),
                    provider: "openai".into(),
                    api_base: "https://api.openai.com/v1".into(),
                    api_key: "".into(),
                    model: "".into(),
                    available_models: vec![],
                    visible_models: vec![],
                },
                ModelProfile {
                    id: "anthropic".into(),
                    label: "Anthropic Claude".into(),
                    provider: "anthropic".into(),
                    api_base: "https://api.anthropic.com".into(),
                    api_key: "".into(),
                    model: "".into(),
                    available_models: vec![],
                    visible_models: vec![],
                },
                ModelProfile {
                    id: "gemini".into(),
                    label: "Google Gemini".into(),
                    provider: "openai".into(),
                    api_base: "https://generativelanguage.googleapis.com/v1beta/openai".into(),
                    api_key: "".into(),
                    model: "".into(),
                    available_models: vec![],
                    visible_models: vec![],
                },
                ModelProfile {
                    id: "openrouter".into(),
                    label: "OpenRouter".into(),
                    provider: "openai".into(),
                    api_base: "https://openrouter.ai/api/v1".into(),
                    api_key: "".into(),
                    model: "".into(),
                    available_models: vec![],
                    visible_models: vec![],
                },
                ModelProfile {
                    id: "ollama".into(),
                    label: "Ollama 本地模型".into(),
                    provider: "openai".into(),
                    api_base: "http://127.0.0.1:11434/v1".into(),
                    api_key: "ollama".into(),
                    model: "".into(),
                    available_models: vec![],
                    visible_models: vec![],
                },
                ModelProfile {
                    id: "mock".into(),
                    label: "离线演示模式".into(),
                    provider: "mock".into(),
                    api_base: "".into(),
                    api_key: "".into(),
                    model: "demo-mock".into(),
                    available_models: vec!["demo-mock".into()],
                    visible_models: vec![],
                },
            ],
        }
    }
}

impl HarnessConfig {
    pub fn active_profile(&self) -> ModelProfile {
        self.profiles
            .iter()
            .find(|p| p.id == self.active_profile_id)
            .cloned()
            .or_else(|| self.profiles.first().cloned())
            .unwrap_or_else(|| HarnessConfig::default().profiles.remove(0))
    }

    /// Clean up legacy stale labels & outdated hardcoded model placeholders from pre-v1.0 configs
    /// while strictly preserving user API keys and user-configured models.
    /// Also make new domestic presets available in existing configurations.
    pub fn hydrate_defaults(&mut self) {
        const NEW_DOMESTIC_PROFILE_IDS: &[&str] = &["volcengine", "siliconflow", "moonshot", "zhipu"];
        const LEGACY_PLACEHOLDER_MODELS: &[&str] = &[
            "gpt-4o",
            "gpt-4o-mini",
            "claude-sonnet-4-20250514",
            "claude-3-5-sonnet-20241022",
            "anthropic/claude-sonnet-4",
            "anthropic/claude-3.5-sonnet",
            "gemini-2.5-pro",
            "gemini-2.0-flash",
            "qwen2.5-coder:14b",
            "deepseek-chat",
            "deepseek-reasoner",
        ];

        let defaults = HarnessConfig::default();
        for p in &mut self.profiles {
            // Newly added IDs may already be assigned to a user's custom profile.
            if let Some(d) = defaults
                .profiles
                .iter()
                .find(|dp| dp.id == p.id && !NEW_DOMESTIC_PROFILE_IDS.contains(&dp.id.as_str()))
            {
                // Upgrade outdated hardcoded model tags/descriptions in built-in labels
                if p.label.contains("GPT-4o")
                    || p.label.contains("Sonnet 4")
                    || p.label.contains("Mock")
                    || p.label.contains("Chat / Reasoner")
                    || p.label.contains("OpenAI 兼容")
                    || p.label.contains("多模型聚合")
                    || p.label.contains("本地模型免 Key")
                {
                    p.label = d.label.clone();
                }

                // Scrub outdated hardcoded placeholder models on unconfigured built-in profiles
                let is_unconfigured = p.api_key.trim().is_empty()
                    || (p.id == "ollama" && p.api_key.trim() == "ollama");
                if is_unconfigured && p.id != "mock" {
                    if LEGACY_PLACEHOLDER_MODELS
                        .iter()
                        .any(|m| p.model.eq_ignore_ascii_case(m))
                    {
                        p.model.clear();
                    }
                    p.available_models.retain(|m| {
                        !LEGACY_PLACEHOLDER_MODELS
                            .iter()
                            .any(|old| m.eq_ignore_ascii_case(old))
                    });
                    p.visible_models.retain(|m| {
                        !LEGACY_PLACEHOLDER_MODELS
                            .iter()
                            .any(|old| m.eq_ignore_ascii_case(old))
                    });
                }

                if p.available_models.is_empty() && !d.available_models.is_empty() {
                    p.available_models = d.available_models.clone();
                }
            }
            let mut seen_visible = HashSet::new();
            p.visible_models = p
                .visible_models
                .drain(..)
                .map(|m| m.trim().to_string())
                .filter(|m| !m.is_empty() && seen_visible.insert(m.clone()))
                .collect();
            if !p.model.is_empty() && !p.available_models.contains(&p.model) {
                p.available_models.insert(0, p.model.clone());
            }
        }
        // Normalize mock profile cleanly
        if let Some(m) = self.profiles.iter_mut().find(|p| p.id == "mock") {
            m.api_key.clear();
            m.model = "demo-mock".into();
            m.available_models = vec!["demo-mock".into()];
            m.visible_models.clear();
        }
        // Preserve existing profiles and their order, including custom ID conflicts.
        for preset in defaults
            .profiles
            .into_iter()
            .filter(|p| NEW_DOMESTIC_PROFILE_IDS.contains(&p.id.as_str()))
        {
            if !self.profiles.iter().any(|p| p.id == preset.id) {
                self.profiles.push(preset);
            }
        }
    }
}

/// Own the turn lock until the caller finishes, including error and cancellation
/// paths. A concurrent process launch can temporarily hold a duplicate of a Unix
/// file description, so closing our handle alone is not a reliable turn boundary.
#[derive(Debug)]
#[must_use = "keep the lease for the entire session operation"]
pub struct TurnLease(fs::File);

impl Drop for TurnLease {
    fn drop(&mut self) {
        // Release our own lock, never remove the file or unlock another lease.
        // Closing the handle remains a fallback on process exit.
        let _ = self.0.unlock();
    }
}

/// Append-only Event Store + ACI Artifact Store + Session Tree Forking + Session Lifecycle Management.
#[derive(Debug, Clone)]
pub struct EventStore {
    root_dir: PathBuf,
}

impl EventStore {
    pub fn new(root_dir: impl AsRef<Path>) -> Result<Self> {
        let root_dir = root_dir.as_ref().to_path_buf();
        fs::create_dir_all(root_dir.join("sessions"))
            .with_context(|| format!("failed to create store dir {:?}", root_dir))?;
        Ok(Self { root_dir })
    }

    pub fn default_in_workspace(workspace: impl AsRef<Path>) -> Result<Self> {
        Self::new(workspace.as_ref().join(".lizi"))
    }

    /// The file handle is the lease. It is released on drop or process exit.
    /// No stale lock files need to be deleted and readers never acquire it.
    pub fn try_writer(&self) -> Result<fs::File> {
        let path = self.root_dir.join("writer.lock");
        let handle = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        handle.try_lock().map_err(|e| {
            anyhow!("工作区写入通道暂不可用，请等待当前写入结束或改用只读规划。{e}")
        })?;
        Ok(handle)
    }

    /// Non-blocking workspace writer acquisition that distinguishes lock contention
    /// (`Ok(None)`) from real I/O errors (`Err`).
    pub fn try_writer_if_free(&self) -> Result<Option<fs::File>> {
        let path = self.root_dir.join("writer.lock");
        let handle = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(path)?;
        match handle.try_lock() {
            Ok(()) => Ok(Some(handle)),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(e) => Err(anyhow!(
                "工作区写入通道暂不可用，请等待当前写入结束或改用只读规划。{e}"
            )),
        }
    }

    pub fn try_turn_writer(&self, session_id: &str) -> Result<TurnLease> {
        Self::validate_session_id(session_id)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(self.session_dir(session_id).join("turn.lock"))?;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(TurnLease(file)),
                Err(fs::TryLockError::WouldBlock) => {
                    return Err(anyhow!("当前会话已在执行，请勿重复启动。"));
                }
                Err(fs::TryLockError::Error(e)) if e.kind() == std::io::ErrorKind::Interrupted => {
                    continue
                }
                Err(fs::TryLockError::Error(e)) => return Err(e).context("无法锁定当前会话"),
            }
        }
    }

    pub fn session_dir(&self, session_id: &str) -> PathBuf {
        self.root_dir.join("sessions").join(session_id)
    }

    pub fn trace_path(&self, session_id: &str) -> PathBuf {
        self.session_dir(session_id).join("trace.jsonl")
    }

    pub fn meta_path(&self, session_id: &str) -> PathBuf {
        self.session_dir(session_id).join("meta.json")
    }

    pub fn artifacts_dir(&self, session_id: &str) -> PathBuf {
        self.session_dir(session_id).join("artifacts")
    }

    pub fn checkpoints_dir(&self, session_id: &str) -> PathBuf {
        self.session_dir(session_id).join("checkpoints")
    }

    pub fn config_path(&self) -> PathBuf {
        self.root_dir.join("config.json")
    }

    pub fn memories_path(&self) -> PathBuf {
        self.root_dir.join("memories.json")
    }

    pub fn load_memories(&self) -> Vec<MemoryEntry> {
        if let Ok(raw) = fs::read_to_string(self.memories_path()) {
            if let Ok(list) = serde_json::from_str::<Vec<MemoryEntry>>(&raw) {
                return list;
            }
        }
        Vec::new()
    }

    pub fn load_config(&self) -> HarnessConfig {
        let path = self.config_path();
        if let Ok(raw) = fs::read_to_string(&path) {
            if let Ok(mut cfg) = serde_json::from_str::<HarnessConfig>(&raw) {
                // 2.0 saved no preference flags. Retain previous explicit effort,
                // nonstandard tuning and Basic mode without rewriting the file.
                let legacy: serde_json::Value = serde_json::from_str(&raw).unwrap_or_default();
                if legacy.get("model_preference").is_none()
                    && cfg.reasoning_effort != ReasoningEffort::Off
                {
                    cfg.model_preference = ModelPreference::Manual;
                }
                if legacy.get("manual_autonomy").is_none() {
                    let defaults = serde_json::json!({"mode":"adaptive","initial_steps":8,"step_extension":4,
                        "max_repeated_failures":4,"max_verification_attempts":5,"max_parallel_workers":8,
                        "max_subagent_depth":2,"planning_enabled":true,"semantic_compaction":true});
                    cfg.manual_autonomy = cfg
                        .autonomy
                        .as_object()
                        .is_some_and(|o| o.iter().any(|(k, v)| defaults.get(k) != Some(v)));
                }
                cfg.hydrate_defaults();
                return cfg;
            }
        }
        HarnessConfig::default()
    }

    pub fn save_config(&self, cfg: &HarnessConfig) -> Result<()> {
        fs::create_dir_all(&self.root_dir)?;
        let path = self.config_path();
        // A fallback returned by load_config must never replace a damaged or
        // unrecognized configuration. Preserve extension fields in older files.
        let previous = match fs::read(&path) {
            Ok(bytes) => {
                let value: serde_json::Value =
                    serde_json::from_slice(&bytes).context("现有配置无法读取，已保留原文件")?;
                serde_json::from_value::<HarnessConfig>(value.clone())
                    .context("现有配置格式无法识别，已保留原文件")?;
                value
            }
            Err(error) if error.kind() == ErrorKind::NotFound => serde_json::json!({}),
            Err(error) => return Err(error).context("无法读取原配置，未写入设置"),
        };
        let mut copy = cfg.clone();
        copy.hydrate_defaults();
        let mut result = previous;
        let updated = serde_json::to_value(&copy)?;
        result
            .as_object_mut()
            .context("现有配置应为 JSON 对象")?
            .extend(updated.as_object().context("新配置应为 JSON 对象")?.clone());
        trace_recovery::replace_bytes(&path, &serde_json::to_vec_pretty(&result)?)?;
        Ok(())
    }

    fn validate_session_id(session_id: &str) -> Result<()> {
        if session_id.is_empty()
            || session_id == "."
            || session_id.contains('/')
            || session_id.contains('\\')
            || session_id.contains("..")
            || session_id.ends_with(['.', ' '])
            || session_id
                .chars()
                .any(|c| c.is_control() || "<>:\"|?*".contains(c))
        {
            return Err(anyhow!("invalid session_id '{}'", session_id));
        }
        Ok(())
    }

    pub fn load_events(&self, session_id: &str) -> Result<Vec<TraceEvent>> {
        let mut events = self.read_trace_with_recovery(session_id)?;
        Self::normalize_events(&mut events);
        Ok(events)
    }

    fn load_events_strict(&self, session_id: &str) -> Result<Vec<TraceEvent>> {
        let mut events = self.read_trace_strict(session_id)?;
        Self::normalize_events(&mut events);
        Ok(events)
    }

    fn normalize_events(events: &mut [TraceEvent]) {
        let provider = events.iter().find_map(|event| match &event.kind {
            EventKind::SessionStarted { provider, .. } => Some(provider.clone()),
            _ => None,
        });
        if let Some(provider) = provider {
            for event in events {
                match &mut event.kind {
                    EventKind::LlmResponse { usage, .. }
                    | EventKind::TurnCompleted {
                        total_usage: usage, ..
                    } => normalize_legacy_usage(usage, &provider),
                    _ => {}
                }
            }
        }
    }

    /// Walk `parent_id` chain to reconstruct the exact linear history up to `target_event_id`.
    pub fn lineage_up_to(
        &self,
        session_id: &str,
        target_event_id: &str,
    ) -> Result<Vec<TraceEvent>> {
        let events = self.load_events(session_id)?;
        Self::trace_lineage(&events, session_id, target_event_id)
    }

    fn trace_lineage(
        events: &[TraceEvent],
        session_id: &str,
        target_event_id: &str,
    ) -> Result<Vec<TraceEvent>> {
        let mut by_id: HashMap<&str, &TraceEvent> = HashMap::new();
        for event in events {
            anyhow::ensure!(
                event.session_id == session_id,
                "foreign event in session '{session_id}'"
            );
            anyhow::ensure!(
                by_id.insert(event.event_id.as_str(), event).is_none(),
                "duplicate event ID in session '{session_id}'"
            );
        }

        if !by_id.contains_key(target_event_id) {
            return Err(anyhow!(
                "event '{}' not found in session '{}'",
                target_event_id,
                session_id
            ));
        }

        let mut chain = Vec::new();
        let mut visited = HashSet::new();
        let mut cur = Some(target_event_id);
        while let Some(id) = cur {
            anyhow::ensure!(
                visited.insert(id),
                "cyclic event lineage in session '{session_id}'"
            );
            let ev = by_id.get(id).with_context(|| {
                format!("missing parent event '{id}' in session '{session_id}'")
            })?;
            chain.push((*ev).clone());
            cur = ev.parent_id.as_deref();
        }
        chain.reverse();
        Ok(chain)
    }

    /// Git-like Time-Travel Fork: copy lineage up to `from_event_id` into a brand-new session.
    pub fn fork_session(
        &self,
        from_session_id: &str,
        from_event_id: Option<&str>,
    ) -> Result<(SessionId, Option<EventId>)> {
        // Repair an interrupted append before getting the index lease. Once
        // leased, use the strict reader to avoid reentering that same lock.
        self.load_events(from_session_id)?;
        let _lease = self.lock_session_index()?;
        let events = self.load_events_strict(from_session_id)?;
        anyhow::ensure!(
            self.load_meta(from_session_id)
                .is_none_or(|meta| meta.kind == SessionKind::Chat),
            "内部任务记录不能转换为用户对话"
        );
        if events.is_empty() {
            return Err(anyhow!("cannot fork empty session '{}'", from_session_id));
        }
        let target_id = match from_event_id {
            Some(id) => id.to_string(),
            None => events.last().unwrap().event_id.clone(),
        };
        let mut lineage = Self::trace_lineage(&events, from_session_id, &target_id)?;
        let new_session_id = new_id("ses");
        fs::create_dir(self.session_dir(&new_session_id))?;

        let mut write_fork = || -> Result<Option<EventId>> {
            self.copy_session_attachments(from_session_id, &new_session_id, &lineage)?;
            self.copy_fork_resources(from_session_id, &new_session_id, &lineage)?;
            let mut last_new_id: Option<EventId> = None;
            for ev in &mut lineage {
                ev.session_id = new_session_id.clone();
                ev.parent_id = last_new_id.clone();
                if let EventKind::SessionStarted {
                    ref mut forked_from,
                    ..
                } = ev.kind
                {
                    *forked_from = Some(format!("{}@{}", from_session_id, target_id));
                }
                let new_ev_id = new_id("evt");
                ev.event_id = new_ev_id.clone();
                last_new_id = Some(new_ev_id);
            }

            let orig_title = self
                .load_meta(from_session_id)
                .map(|m| m.title)
                .unwrap_or_else(|| from_session_id.to_string());
            self.write_fork_trace(
                &new_session_id,
                &lineage,
                SessionMeta {
                    title: format!("⑂ {}", orig_title),
                    kind: SessionKind::Chat,
                    archived: false,
                    pinned: false,
                    updated_at: Utc::now(),
                },
            )?;
            Ok(last_new_id)
        };
        match write_fork() {
            Ok(head) => Ok((new_session_id, head)),
            Err(error) => match self.delete_session_locked(&new_session_id) {
                Ok(()) => Err(error),
                Err(cleanup) => {
                    Err(error).context(format!("could not clean up incomplete fork: {cleanup}"))
                }
            },
        }
    }

    pub fn save_artifact(&self, session_id: &str, content: &str) -> Result<String> {
        Self::validate_session_id(session_id)?;
        let dir = self.artifacts_dir(session_id);
        fs::create_dir_all(&dir)?;
        let artifact_id = new_id("art");
        let path = dir.join(format!("{}.txt", artifact_id));
        fs::write(&path, content)?;
        Ok(artifact_id)
    }

    pub fn read_artifact(&self, session_id: &str, artifact_id: &str) -> Result<String> {
        Self::validate_session_id(session_id)?;
        self.read_physical_artifact(session_id, artifact_id)
    }

    /// List user chat sessions, including archived chats.
    pub fn list_sessions(&self) -> Result<Vec<SessionSummary>> {
        let sessions_dir = self.root_dir.join("sessions");
        if !sessions_dir.exists() {
            return Ok(Vec::new());
        }
        let mut summaries = Vec::new();
        for entry in fs::read_dir(sessions_dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let sid = entry.file_name().to_string_lossy().to_string();
            if let Ok(summary) = self.summarize_session(&sid) {
                if summary.kind == SessionKind::Chat {
                    summaries.push(summary);
                }
            }
        }
        summaries.sort_by(|a, b| {
            b.pinned
                .cmp(&a.pinned)
                .then(b.updated_at.cmp(&a.updated_at))
                .then(b.created_at.cmp(&a.created_at))
        });
        Ok(summaries)
    }
}

fn normalize_legacy_usage(usage: &mut Usage, provider: &str) {
    if usage.price_table_version.is_none()
        && usage.raw_input_tokens == 0
        && (usage.input_tokens != 0 || usage.cache_read_tokens != 0)
    {
        usage.normalize_legacy(provider);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lizi_protocol::TurnStatus;
    use std::env;

    #[test]
    fn turn_lease_releases_immediately_without_admitting_concurrent_writers() {
        let tmp = env::temp_dir().join(new_id("lizi_lock_boundary"));
        let store = EventStore::new(&tmp).unwrap();
        let sid = "consecutive";
        fs::create_dir_all(store.session_dir(sid)).unwrap();
        let first = store.try_turn_writer(sid).unwrap();
        // On Unix this models the duplicate description between fork and exec.
        #[cfg(unix)]
        let inherited = first.0.try_clone().unwrap();
        assert!(store
            .try_turn_writer(sid)
            .unwrap_err()
            .to_string()
            .contains("当前会话已在执行"));
        drop(first);
        let second = store
            .try_turn_writer(sid)
            .expect("the next turn must not wait for a child");
        #[cfg(unix)]
        drop(inherited);
        assert!(
            store.try_turn_writer(sid).is_err(),
            "closing a previous descriptor must not release this turn"
        );
        drop(second);
        for _ in 0..32 {
            let lease = store.try_turn_writer(sid).unwrap();
            assert!(store.try_turn_writer(sid).is_err());
            drop(lease);
        }
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn studio_21_legacy_preferences_are_migrated_without_touching_the_source() {
        let tmp = env::temp_dir().join(new_id("lizi_old"));
        let store = EventStore::new(&tmp).unwrap();
        let mut legacy = serde_json::to_value(HarnessConfig::default()).unwrap();
        for field in [
            "model_preference",
            "manual_autonomy",
            "reply_language",
            "reopen_recent",
        ] {
            legacy.as_object_mut().unwrap().remove(field);
        }
        legacy["extra_field"] = serde_json::json!({"custom":true});
        let path = store.config_path();
        fs::write(&path, serde_json::to_vec(&legacy).unwrap()).unwrap();
        let initial = store.load_config();
        assert_eq!(initial.model_preference, ModelPreference::Auto);
        assert!(!initial.manual_autonomy && !initial.reopen_recent);
        legacy["reasoning_effort"] = serde_json::json!("high");
        legacy["max_cost_usd"] = serde_json::json!(0.75);
        legacy["autonomy"] = serde_json::json!({"max_parallel_workers":2,"planning_enabled":false});
        let bytes = serde_json::to_vec(&legacy).unwrap();
        fs::write(&path, &bytes).unwrap();
        let mut old = store.load_config();
        assert_eq!(old.model_preference, ModelPreference::Manual);
        assert!(old.manual_autonomy);
        assert_eq!(old.reasoning_effort, ReasoningEffort::High);
        assert_eq!(old.max_cost_usd, 0.75);
        assert_eq!(fs::read(&path).unwrap(), bytes);
        old.model_preference = ModelPreference::Auto;
        old.manual_autonomy = false;
        old.reopen_recent = true;
        old.reply_language = ReplyLanguage::English;
        store.save_config(&old).unwrap();
        let saved = store.load_config();
        assert_eq!(saved.model_preference, ModelPreference::Auto);
        assert!(!saved.manual_autonomy && saved.reopen_recent);
        assert_eq!(saved.reply_language, ReplyLanguage::English);
        assert_eq!(saved.autonomy, old.autonomy);
        let raw: serde_json::Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
        assert_eq!(raw["extra_field"], legacy["extra_field"]);
        fs::remove_dir_all(tmp).unwrap();
    }

    #[test]
    fn append_load_and_fork_session() {
        let tmp = env::temp_dir().join(format!("lizi_store_test_{}", new_id("t")));
        let store = EventStore::new(&tmp).unwrap();
        let sid = new_id("ses");

        let e1 = TraceEvent::new(
            &sid,
            None,
            EventKind::SessionStarted {
                provider: "mock".into(),
                model: "mock-v1".into(),
                workspace: ".".into(),
                forked_from: None,
            },
        );
        store.append(&e1).unwrap();

        let e2 = TraceEvent::new(
            &sid,
            Some(e1.event_id.clone()),
            EventKind::UserMessage {
                content: "hello world".into(),
                attachments: Vec::new(),
            },
        );
        store.append(&e2).unwrap();

        let sum = store.summarize_session(&sid).unwrap();
        assert_eq!(sum.title, "hello world");

        store
            .update_meta(&sid, Some("Custom Title".into()), Some(true), Some(true))
            .unwrap();
        let sum2 = store.summarize_session(&sid).unwrap();
        assert_eq!(sum2.title, "Custom Title");
        assert!(sum2.archived && sum2.pinned);

        let (forked_sid, _) = store.fork_session(&sid, Some(&e2.event_id)).unwrap();
        let forked_events = store.load_events(&forked_sid).unwrap();
        assert_eq!(forked_events.len(), 2);

        store.delete_session(&forked_sid).unwrap();
        assert!(store.load_events(&forked_sid).is_err());

        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn loads_old_messages_and_normalizes_legacy_usage_without_rewriting_history() {
        let tmp = env::temp_dir().join(new_id("lizi_store_legacy"));
        let store = EventStore::new(&tmp).unwrap();
        for (provider, expected_input, expected_total_input) in
            [("openai_compat", 400, 1000), ("anthropic", 1000, 1600)]
        {
            let sid = new_id("ses");
            let first = TraceEvent::new(
                &sid,
                None,
                EventKind::SessionStarted {
                    provider: provider.into(),
                    model: "historical-model".into(),
                    workspace: ".".into(),
                    forked_from: None,
                },
            );
            let mut next = serde_json::to_value(TraceEvent::new(
                &sid,
                Some(first.event_id.clone()),
                EventKind::UserMessage {
                    content: "old plain chat".into(),
                    attachments: Vec::new(),
                },
            ))
            .unwrap();
            next["kind"].as_object_mut().unwrap().remove("attachments");
            let old_usage = serde_json::json!({
                "input_tokens": 1000,
                "output_tokens": 4,
                "cache_read_tokens": 600,
                "cache_write_tokens": 0,
                "estimated_cost_usd": 0.003,
            });
            let response = serde_json::json!({
                "event_id": "response",
                "parent_id": next["event_id"],
                "session_id": sid,
                "timestamp": first.timestamp,
                "kind": {
                    "type": "llm_response", "step": 1, "content": "old answer",
                    "tool_calls": [], "usage": old_usage, "latency_ms": 0,
                },
            });
            let completed = serde_json::json!({
                "event_id": "turn",
                "parent_id": "response",
                "session_id": sid,
                "timestamp": first.timestamp,
                "kind": {
                    "type": "turn_completed", "steps": 1, "final_answer": "old answer",
                    "total_usage": old_usage,
                },
            });
            let original = format!(
                "{}\n{next}\n{response}\n{completed}\n",
                serde_json::to_string(&first).unwrap()
            );
            fs::create_dir(store.session_dir(&sid)).unwrap();
            fs::write(store.trace_path(&sid), &original).unwrap();

            let loaded = store.load_events(&sid).unwrap();
            assert!(
                matches!(&loaded[1].kind, EventKind::UserMessage { attachments, .. } if attachments.is_empty())
            );
            assert!(
                matches!(&loaded[2].kind, EventKind::LlmResponse { usage, .. }
                if usage.input_tokens == expected_input && usage.raw_input_tokens == 1000)
            );
            assert!(
                matches!(&loaded[3].kind, EventKind::TurnCompleted { status: TurnStatus::Unverified, total_usage, .. }
                if total_usage.total_input() == expected_total_input)
            );
            let summary = store.summarize_session(&sid).unwrap();
            assert_eq!(summary.total_usage.estimated_cost_usd, 0.003);
            assert_eq!(
                fs::read_to_string(store.trace_path(&sid)).unwrap(),
                original
            );
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn session_summary_includes_auxiliary_usage_without_double_counting_turn_snapshots() {
        let tmp = env::temp_dir().join(new_id("lizi_store_usage"));
        let store = EventStore::new(&tmp).unwrap();
        let sid = new_id("ses");
        let usage = Usage {
            raw_input_tokens: 1_000,
            input_tokens: 400,
            cache_read_tokens: 600,
            output_tokens: 42,
            estimated_cost_usd: 0.02,
            price_table_version: Some("main-v1".into()),
            ..Usage::default()
        };
        let auxiliary = Usage {
            raw_input_tokens: 200,
            input_tokens: 200,
            cache_write_tokens: 100,
            output_tokens: 5,
            estimated_cost_usd: 0.004,
            price_table_version: Some("auxiliary-v1".into()),
            estimated: true,
            ..Usage::default()
        };
        let mut total_usage = usage.clone();
        total_usage.add(&auxiliary);
        total_usage.add(&auxiliary);
        let kinds = [
            EventKind::LlmResponse {
                step: 1,
                content: "done".into(),
                reasoning: None,
                tool_calls: Vec::new(),
                usage,
                latency_ms: 1,
            },
            EventKind::AuxiliaryUsageRecorded {
                source: "compaction".into(),
                usage: auxiliary.clone(),
            },
            EventKind::AuxiliaryUsageRecorded {
                source: "subagent".into(),
                usage: auxiliary,
            },
            EventKind::TurnCompleted {
                status: TurnStatus::Unverified,
                verification_failure: None,
                steps: 1,
                final_answer: "done".into(),
                total_usage: total_usage.clone(),
            },
        ];
        let mut parent = None;
        for kind in kinds {
            let event = TraceEvent::new(&sid, parent, kind);
            store.append(&event).unwrap();
            parent = Some(event.event_id);
        }

        let reopened = EventStore::new(&tmp).unwrap();
        let summary = reopened.summarize_session(&sid).unwrap();
        assert_eq!(summary.total_usage.raw_input_tokens, 1400);
        assert_eq!(summary.total_usage.total_input(), 1600);
        assert_eq!(summary.total_usage.cache_read_tokens, 600);
        assert_eq!(summary.total_usage.cache_write_tokens, 200);
        assert_eq!(summary.total_usage.output_tokens, 52);
        assert_eq!(
            summary.total_usage.estimated_cost_usd,
            total_usage.estimated_cost_usd
        );
        assert_eq!(
            summary.total_usage.price_table_version.as_deref(),
            Some("mixed")
        );
        assert!(summary.total_usage.estimated);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn hydrate_defaults_scrubs_legacy_ancient_models_without_touching_configured_profiles() {
        let mut cfg = HarnessConfig::default();
        if let Some(oai) = cfg.profiles.iter_mut().find(|p| p.id == "openai") {
            oai.model = "gpt-4o".into();
            oai.available_models = vec!["gpt-4o".into()];
        }
        if let Some(ant) = cfg.profiles.iter_mut().find(|p| p.id == "anthropic") {
            ant.model = "claude-sonnet-4-20250514".into();
            ant.available_models = vec!["claude-sonnet-4-20250514".into()];
        }
        if let Some(oll) = cfg.profiles.iter_mut().find(|p| p.id == "ollama") {
            oll.label = "Ollama (本地模型免 Key)".into();
            oll.model = "qwen2.5-coder:14b".into();
            oll.available_models = vec!["qwen2.5-coder:14b".into()];
        }
        if let Some(ds) = cfg.profiles.iter_mut().find(|p| p.id == "deepseek") {
            ds.label = "DeepSeek (Chat / Reasoner)".into();
            ds.api_key = "sk-user-real-key".into();
            ds.model = "deepseek-flash".into();
            ds.available_models = vec!["deepseek-flash".into(), "deepseek-v4-pro".into()];
        }

        cfg.hydrate_defaults();

        let oai = cfg.profiles.iter().find(|p| p.id == "openai").unwrap();
        assert!(oai.model.is_empty());
        assert!(oai.available_models.is_empty());

        let ant = cfg.profiles.iter().find(|p| p.id == "anthropic").unwrap();
        assert!(ant.model.is_empty());
        assert!(ant.available_models.is_empty());

        let oll = cfg.profiles.iter().find(|p| p.id == "ollama").unwrap();
        assert_eq!(oll.label, "Ollama 本地模型");
        assert!(oll.model.is_empty());
        assert!(oll.available_models.is_empty());

        let ds = cfg.profiles.iter().find(|p| p.id == "deepseek").unwrap();
        assert_eq!(ds.label, "DeepSeek");
        assert_eq!(ds.api_key, "sk-user-real-key");
        assert_eq!(ds.model, "deepseek-flash");
        assert_eq!(
            ds.available_models,
            vec!["deepseek-flash", "deepseek-v4-pro"]
        );
    }
}

#[cfg(test)]
mod config_defaults {
    use super::*;

    #[test]
    fn default_profiles_group_domestic_before_overseas_and_local() {
        let cfg = HarnessConfig::default();
        assert_eq!(cfg.active_profile_id, "mock");
        assert_eq!(
            cfg.profiles.iter().map(|p| p.id.as_str()).collect::<Vec<_>>(),
            vec![
                "deepseek",
                "dashscope",
                "volcengine",
                "siliconflow",
                "moonshot",
                "zhipu",
                "openai",
                "anthropic",
                "gemini",
                "openrouter",
                "ollama",
                "mock",
            ]
        );
        for (id, label, url) in [
            (
                "volcengine",
                "火山引擎（豆包 / 方舟）",
                "https://ark.cn-beijing.volces.com/api/v3",
            ),
            (
                "siliconflow",
                "硅基流动（SiliconFlow）",
                "https://api.siliconflow.cn/v1",
            ),
            (
                "moonshot",
                "月之暗面（Kimi）",
                "https://api.moonshot.cn/v1",
            ),
            (
                "zhipu",
                "智谱 AI（GLM）",
                "https://open.bigmodel.cn/api/paas/v4",
            ),
        ] {
            let preset = cfg.profiles.iter().find(|p| p.id == id).unwrap();
            assert_eq!(preset.label, label);
            assert_eq!(preset.provider, "openai");
            assert_eq!(preset.api_base, url);
            assert!(preset.api_key.is_empty());
            assert!(preset.model.is_empty());
            assert!(preset.available_models.is_empty());
            assert!(preset.visible_models.is_empty());
        }
    }

    #[test]
    fn hydrate_defaults_adds_missing_domestic_presets_idempotently_without_overwrite() {
        let defaults = HarnessConfig::default();
        for has_conflict in [false, true] {
            let mut cfg = defaults.clone();
            cfg.profiles = [
                "deepseek",
                "openai",
                "anthropic",
                "gemini",
                "dashscope",
                "openrouter",
                "ollama",
                "mock",
            ]
            .into_iter()
            .map(|id| defaults.profiles.iter().find(|p| p.id == id).unwrap().clone())
            .collect();
            let openai = cfg.profiles.iter_mut().find(|p| p.id == "openai").unwrap();
            openai.label = "My gateway".into();
            openai.api_base = "https://gateway.invalid/v1".into();
            openai.api_key = "synthetic-key".into();
            openai.model = "custom-model".into();
            openai.available_models = vec![openai.model.clone()];
            openai.visible_models = vec![openai.model.clone()];
            cfg.active_profile_id = openai.id.clone();

            if has_conflict {
                cfg.profiles.push(ModelProfile {
                    id: "moonshot".into(),
                    label: "My OpenAI 兼容 gateway".into(),
                    provider: "anthropic".into(),
                    api_base: "http://127.0.0.1:12000".into(),
                    api_key: "".into(),
                    model: "gpt-4o".into(),
                    available_models: vec!["gpt-4o".into()],
                    visible_models: vec!["gpt-4o".into()],
                });
                cfg.active_profile_id = "moonshot".into();
            }
            cfg.model_policies.insert(
                cfg.active_profile_id.clone(),
                ModelPolicy {
                    credential_revision: "synthetic-revision".into(),
                    ..ModelPolicy::default()
                },
            );

            let before = serde_json::to_value(&cfg).unwrap();
            let existing = before["profiles"].as_array().unwrap();
            cfg.hydrate_defaults();
            let hydrated = serde_json::to_value(&cfg).unwrap();
            let profiles = hydrated["profiles"].as_array().unwrap();
            assert_eq!(&profiles[..existing.len()], existing.as_slice());
            assert_eq!(hydrated["active_profile_id"], before["active_profile_id"]);
            assert_eq!(hydrated["model_policies"], before["model_policies"]);
            assert_eq!(profiles.len(), 12);
            for id in ["volcengine", "siliconflow", "moonshot", "zhipu"] {
                let matches: Vec<_> = cfg.profiles.iter().filter(|p| p.id == id).collect();
                assert_eq!(matches.len(), 1);
                if !(has_conflict && id == "moonshot") {
                    let preset = defaults.profiles.iter().find(|p| p.id == id).unwrap();
                    assert_eq!(
                        serde_json::to_value(matches[0]).unwrap(),
                        serde_json::to_value(preset).unwrap()
                    );
                }
            }
            cfg.hydrate_defaults();
            assert_eq!(serde_json::to_value(cfg).unwrap(), hydrated);
        }
    }

    #[test]
    fn legacy_sandbox_config_loads_and_serializes_as_os_native() {
        let mut saved = serde_json::to_value(HarnessConfig::default()).unwrap();
        saved["sandbox_mode"] = serde_json::json!("docker");
        saved["docker_image"] = serde_json::json!("old-image:latest");
        saved["max_steps"] = serde_json::json!(40);

        let config: HarnessConfig = serde_json::from_value(saved).unwrap();
        assert_eq!(config.sandbox_mode, SandboxMode::OsNative);
        assert_eq!(config.max_steps, 40);

        let current = serde_json::to_value(config).unwrap();
        assert_eq!(current["sandbox_mode"], "os_native");
        assert!(current.get("docker_image").is_none());
    }

    #[test]
    fn new_and_missing_modes_ask_but_explicit_choices_survive() {
        let cfg = HarnessConfig::default();
        assert_eq!(cfg.execution_mode, ExecutionMode::Ask);
        let mut saved = serde_json::to_value(cfg).unwrap();
        saved.as_object_mut().unwrap().remove("execution_mode");
        assert_eq!(
            serde_json::from_value::<HarnessConfig>(saved.clone())
                .unwrap()
                .execution_mode,
            ExecutionMode::Ask
        );
        for mode in [ExecutionMode::Auto, ExecutionMode::Ask, ExecutionMode::Plan] {
            saved["execution_mode"] = serde_json::to_value(mode).unwrap();
            let parsed: HarnessConfig = serde_json::from_value(saved.clone()).unwrap();
            assert_eq!(parsed.execution_mode, mode);
        }
    }
}

#[cfg(test)]
mod v11_settings {
    use super::*;

    #[test]
    fn repo_map_defaults_on_for_existing_profiles_and_respects_opt_out() {
        let mut old = serde_json::to_value(HarnessConfig::default()).unwrap();
        old.as_object_mut().unwrap().remove("repo_map_enabled");
        let mut cfg: HarnessConfig = serde_json::from_value(old).unwrap();
        assert!(cfg.repo_map_enabled);
        cfg.repo_map_enabled = false;
        let restored: HarnessConfig =
            serde_json::from_slice(&serde_json::to_vec(&cfg).unwrap()).unwrap();
        assert!(!restored.repo_map_enabled);
    }

    #[test]
    fn visible_models_defaults_empty_and_round_trips_deduped() {
        let mut old = serde_json::to_value(HarnessConfig::default()).unwrap();
        for p in old["profiles"].as_array_mut().unwrap() {
            p.as_object_mut().unwrap().remove("visible_models");
        }
        let mut cfg: HarnessConfig = serde_json::from_value(old).unwrap();
        assert!(cfg.profiles.iter().all(|p| p.visible_models.is_empty()));
        let serialized = serde_json::to_value(&cfg).unwrap();
        assert!(serialized["profiles"][0].get("visible_models").is_none());

        let openai = cfg.profiles.iter_mut().find(|p| p.id == "openai").unwrap();
        openai.visible_models = vec![
            " gpt-5.4 ".into(),
            "gpt-5-mini".into(),
            "".into(),
            "gpt-5.4".into(),
        ];
        cfg.hydrate_defaults();
        let openai = cfg.profiles.iter().find(|p| p.id == "openai").unwrap();
        assert_eq!(openai.visible_models, vec!["gpt-5.4", "gpt-5-mini"]);

        let round_trip: HarnessConfig =
            serde_json::from_slice(&serde_json::to_vec(&cfg).unwrap()).unwrap();
        let openai = round_trip
            .profiles
            .iter()
            .find(|p| p.id == "openai")
            .unwrap();
        assert_eq!(openai.visible_models, vec!["gpt-5.4", "gpt-5-mini"]);
    }
}

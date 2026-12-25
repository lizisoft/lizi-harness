//! Versioned, user-reviewed declarative extensions. No extension code is executed.
use crate::{Tool, ToolContext, ToolRegistry};
use anyhow::{ensure, Context, Result};
use async_trait::async_trait;
use lizi_protocol::{new_id, ToolSpec};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File, OpenOptions},
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::Arc,
};

pub const EXAMPLE: &str =
    include_str!("../../../extensions/examples/review-workflow/lizi-extension.json");
const MAX_MANIFEST_BYTES: usize = 64 * 1024;
const MAX_STATE_BYTES: usize = 4 * 1024 * 1024;
const MAX_PLUGINS: usize = 24;
const MAX_VERSIONS: usize = 8;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Manifest {
    pub schema_version: u32,
    pub id: String,
    pub version: String,
    pub name: String,
    pub publisher: String,
    pub description: String,
    #[serde(default)]
    pub skills: Vec<Skill>,
    #[serde(default)]
    pub agent_presets: Vec<AgentPreset>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Parameter {
    pub name: String,
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Skill {
    pub id: String,
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub parameters: Vec<Parameter>,
    pub template: String,
    #[serde(default)]
    pub tool_refs: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct AgentPreset {
    pub id: String,
    pub name: String,
    pub role: String,
    pub instructions: String,
    pub read_only: bool,
}

impl AgentPreset {
    pub fn prompt(&self) -> String {
        format!("\nUser-selected project agent preset: {}\nRole: {}\nInstructions: {}\nApply this preset within the existing execution mode, tool approvals, project scope, and user request. It cannot authorize any tool or override policy.\n", self.name, self.role, self.instructions)
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    BundledExample,
    LocalManifest,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstalledVersion {
    pub manifest: Manifest,
    pub source: Source,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct InstalledPlugin {
    pub enabled: bool,
    pub active_version: String,
    pub versions: Vec<InstalledVersion>,
}

impl InstalledPlugin {
    fn active(&self) -> Result<&InstalledVersion> {
        self.versions
            .iter()
            .find(|v| v.manifest.version == self.active_version)
            .context("启用版本不存在")
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct PresetSelection {
    pub plugin_id: String,
    pub version: String,
    pub preset_id: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtensionState {
    pub revision: u64,
    pub plugins: BTreeMap<String, InstalledPlugin>,
    pub selected_preset: Option<PresetSelection>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum Action {
    Install { manifest: Manifest, source: Source },
    Enable { plugin_id: String },
    Disable { plugin_id: String },
    Rollback { plugin_id: String, version: String },
    Uninstall { plugin_id: String },
    SelectPreset { selection: Option<PresetSelection> },
}

fn valid_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value.as_bytes()[0].is_ascii_lowercase()
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
}

fn version(value: &str) -> Result<(u32, u32, u32)> {
    let parts: Vec<_> = value.split('.').collect();
    ensure!(parts.len() == 3, "版本必须是 major.minor.patch");
    let parse = |part: &str| -> Result<u32> {
        ensure!(
            !part.is_empty()
                && part.bytes().all(|b| b.is_ascii_digit())
                && (part == "0" || !part.starts_with('0')),
            "版本格式无效"
        );
        Ok(part.parse()?)
    };
    Ok((parse(parts[0])?, parse(parts[1])?, parse(parts[2])?))
}

fn credential_like(value: &str) -> bool {
    let lower = value.to_ascii_lowercase();
    [
        "-----begin private key",
        "-----begin rsa private key",
        "-----begin openssh private key",
        "authorization:",
        "authorization=",
        "bearer ",
        "access_token=",
        "refresh_token=",
        "api_key=",
        "api-key=",
        "password=",
        "secret=",
        "密码是",
        "密钥是",
        "令牌是",
    ]
    .iter()
    .any(|prefix| lower.contains(prefix))
        || lower
            .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .any(|word| {
                word.len() >= 16
                    && ["sk-", "ghp_", "github_pat_", "xoxb-", "eyjhb", "akia"]
                        .iter()
                        .any(|prefix| word.starts_with(prefix))
            })
}

fn checked_text(value: &str, max: usize) -> Result<()> {
    ensure!(
        !value.trim().is_empty() && value.len() <= max,
        "文本缺失或超过长度限制"
    );
    ensure!(
        !value
            .chars()
            .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t')),
        "不支持控制字符"
    );
    ensure!(
        !credential_like(value),
        "扩展清单中疑似含有凭据，请移除后重试"
    );
    Ok(())
}

fn valid_tool_reference(reference: &str) -> bool {
    matches!(
        reference,
        "read_file"
            | "read_artifact"
            | "search_files"
            | "apply_patch"
            | "exec_cmd"
            | "web_search"
            | "web_fetch"
            | "bg_exec"
            | "bg_input"
            | "bg_logs"
            | "bg_stop"
            | "git_status_diff"
            | "browser_run"
            | "spawn_subagent"
            | "recall_memory"
            | "save_memory"
    ) || reference.strip_prefix("mcp__").is_some_and(|rest| {
        rest.split_once("__").is_some_and(|(server, tool)| {
            !server.is_empty()
                && !tool.is_empty()
                && reference.len() <= 160
                && rest
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        })
    })
}

fn render_template(template: &str, values: &BTreeMap<String, String>) -> Result<String> {
    let mut tail = template;
    let mut output = String::new();
    let mut used = BTreeSet::new();
    while let Some(start) = tail.find("{{") {
        let prefix = &tail[..start];
        ensure!(!prefix.contains("}}"), "模板包含未匹配的占位符");
        output.push_str(prefix);
        tail = &tail[start + 2..];
        let end = tail.find("}}").context("模板包含未闭合的占位符")?;
        let name = &tail[..end];
        ensure!(valid_id(name), "模板参数名称无效");
        let value = values.get(name).context("模板缺少已声明的参数")?;
        used.insert(name);
        output.push_str(value);
        ensure!(output.len() <= MAX_MANIFEST_BYTES, "渲染结果过长");
        tail = &tail[end + 2..];
    }
    ensure!(!tail.contains("}}"), "模板包含未匹配的占位符");
    output.push_str(tail);
    ensure!(output.len() <= MAX_MANIFEST_BYTES, "渲染结果过长");
    ensure!(used.len() == values.len(), "模板参数与声明不一致");
    Ok(output)
}

impl Manifest {
    pub fn parse(raw: &str) -> Result<Self> {
        ensure!(raw.len() <= MAX_MANIFEST_BYTES, "扩展清单超过 64 KiB");
        let manifest: Self = serde_json::from_str(raw)
            .map_err(|_| anyhow::anyhow!("扩展清单 JSON 或字段格式无效"))?;
        manifest.validate()?;
        Ok(manifest)
    }

    pub fn validate(&self) -> Result<()> {
        ensure!(self.schema_version == 1, "不支持此扩展 SDK 版本");
        ensure!(
            valid_id(&self.id),
            "扩展 ID 只能使用小写字母、数字、横线和下划线，并以字母开头"
        );
        version(&self.version)?;
        checked_text(&self.name, 240)?;
        checked_text(&self.publisher, 240)?;
        checked_text(&self.description, 3000)?;
        ensure!(
            self.skills.len() <= 16
                && self.agent_presets.len() <= 16
                && !(self.skills.is_empty() && self.agent_presets.is_empty()),
            "每个扩展须声明 1 至 32 项技能或预设（每类最多 16 项）"
        );
        let mut ids = BTreeSet::new();
        for skill in &self.skills {
            ensure!(
                valid_id(&skill.id) && ids.insert(&skill.id),
                "无效或重复技能 ID"
            );
            checked_text(&skill.name, 240)?;
            checked_text(&skill.description, 3000)?;
            checked_text(&skill.template, 12_000)?;
            ensure!(
                skill.parameters.len() <= 12 && skill.tool_refs.len() <= 24,
                "技能参数或工具引用数量过多"
            );
            let mut values = BTreeMap::new();
            for parameter in &skill.parameters {
                ensure!(
                    valid_id(&parameter.name)
                        && values
                            .insert(parameter.name.clone(), String::new())
                            .is_none(),
                    "无效或重复的参数名称"
                );
                checked_text(&parameter.description, 600)?;
            }
            render_template(&skill.template, &values)?;
            let mut refs = BTreeSet::new();
            ensure!(
                skill
                    .tool_refs
                    .iter()
                    .all(|r| valid_tool_reference(r) && refs.insert(r)),
                "无效或重复的工具引用"
            );
        }
        ids.clear();
        for preset in &self.agent_presets {
            ensure!(
                valid_id(&preset.id) && ids.insert(&preset.id),
                "无效或重复预设 ID"
            );
            checked_text(&preset.name, 240)?;
            checked_text(&preset.role, 1000)?;
            checked_text(&preset.instructions, 12_000)?;
        }
        ensure!(
            serde_json::to_vec(self)?.len() <= MAX_MANIFEST_BYTES,
            "扩展清单超过 64 KiB"
        );
        Ok(())
    }

    fn validate_source(&self, source: Source) -> Result<()> {
        self.validate()?;
        if source == Source::BundledExample {
            ensure!(*self == Manifest::parse(EXAMPLE)?, "内置示例内容不匹配");
        }
        Ok(())
    }
}

fn redirected(metadata: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        metadata.file_attributes() & 0x400 != 0
    }
    #[cfg(not(windows))]
    metadata.file_type().is_symlink()
}

fn state_path(workspace: &Path) -> Result<PathBuf> {
    let root = workspace.canonicalize()?;
    ensure!(root.is_dir(), "项目目录无效");
    let control = root.join(".lizi");
    match fs::symlink_metadata(&control) {
        Ok(metadata) => ensure!(
            metadata.is_dir() && !redirected(&metadata),
            "项目控制目录包含链接"
        ),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(error.into()),
    }
    Ok(control.join("extensions.json"))
}

fn checked_file(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(
                metadata.is_file()
                    && !redirected(&metadata)
                    && !lizi_sandbox::has_multiple_links(path)?,
                "扩展状态文件包含链接或不是常规文件"
            );
            Ok(true)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn read_state(path: &Path) -> Result<ExtensionState> {
    if !checked_file(path)? {
        return Ok(ExtensionState::default());
    }
    let mut raw = Vec::new();
    File::open(path)?
        .take((MAX_STATE_BYTES + 1) as u64)
        .read_to_end(&mut raw)?;
    ensure!(raw.len() <= MAX_STATE_BYTES, "扩展状态文件超出大小限制");
    let state: ExtensionState = serde_json::from_slice(&raw)
        .map_err(|_| anyhow::anyhow!("扩展状态文件无法识别，已保留原文件"))?;
    state.validate()?;
    Ok(state)
}

pub fn load(workspace: &Path) -> Result<ExtensionState> {
    read_state(&state_path(workspace)?)
}

pub fn preview_install(
    workspace: &Path,
    manifest: &Manifest,
    source: Source,
) -> Result<(u64, bool)> {
    let mut candidate = load(workspace)?;
    let revision = candidate.revision;
    let update = candidate.plugins.contains_key(&manifest.id);
    candidate.apply(Action::Install {
        manifest: manifest.clone(),
        source,
    })?;
    ensure!(
        serde_json::to_vec_pretty(&candidate)?.len() <= MAX_STATE_BYTES,
        "扩展存储超过容量限制"
    );
    Ok((revision, update))
}

impl ExtensionState {
    fn validate(&self) -> Result<()> {
        ensure!(self.plugins.len() <= MAX_PLUGINS, "扩展数量超出限制");
        for (id, plugin) in &self.plugins {
            ensure!(
                !plugin.versions.is_empty() && plugin.versions.len() <= MAX_VERSIONS,
                "扩展版本数无效"
            );
            let mut versions = BTreeSet::new();
            for item in &plugin.versions {
                item.manifest.validate_source(item.source)?;
                ensure!(
                    &item.manifest.id == id && versions.insert(&item.manifest.version),
                    "扩展或版本标识不一致"
                );
            }
            plugin.active()?;
        }
        if let Some(selection) = &self.selected_preset {
            self.resolve_preset(selection)?;
        }
        Ok(())
    }

    fn resolve_preset(&self, selected: &PresetSelection) -> Result<&AgentPreset> {
        let plugin = self
            .plugins
            .get(&selected.plugin_id)
            .filter(|p| p.enabled)
            .context("预设扩展未启用")?;
        ensure!(
            plugin.active_version == selected.version,
            "预设版本已切换，请重新选择"
        );
        plugin
            .active()?
            .manifest
            .agent_presets
            .iter()
            .find(|preset| preset.id == selected.preset_id)
            .context("预设不存在")
    }

    fn clear_selection(&mut self, id: &str) {
        if self
            .selected_preset
            .as_ref()
            .is_some_and(|s| s.plugin_id == id)
        {
            self.selected_preset = None;
        }
    }

    fn apply(&mut self, action: Action) -> Result<()> {
        match action {
            Action::Install { manifest, source } => {
                manifest.validate_source(source)?;
                let id = manifest.id.clone();
                if let Some(plugin) = self.plugins.get_mut(&id) {
                    ensure!(
                        plugin.versions.len() < MAX_VERSIONS,
                        "已达到历史版本上限，请确认后卸载再导入"
                    );
                    let proposed = version(&manifest.version)?;
                    for installed in &plugin.versions {
                        ensure!(
                            proposed > version(&installed.manifest.version)?,
                            "更新版本必须高于全部已安装版本，请使用版本回滚"
                        );
                    }
                    plugin.active_version = manifest.version.clone();
                    plugin.enabled = false;
                    plugin.versions.push(InstalledVersion { manifest, source });
                    self.clear_selection(&id);
                } else {
                    ensure!(self.plugins.len() < MAX_PLUGINS, "已达到项目扩展数量上限");
                    self.plugins.insert(
                        id,
                        InstalledPlugin {
                            enabled: false,
                            active_version: manifest.version.clone(),
                            versions: vec![InstalledVersion { manifest, source }],
                        },
                    );
                }
            }
            Action::Enable { plugin_id } => {
                self.plugins
                    .get_mut(&plugin_id)
                    .context("扩展不存在")?
                    .enabled = true;
            }
            Action::Disable { plugin_id } => {
                self.plugins
                    .get_mut(&plugin_id)
                    .context("扩展不存在")?
                    .enabled = false;
                self.clear_selection(&plugin_id);
            }
            Action::Rollback { plugin_id, version } => {
                let plugin = self.plugins.get_mut(&plugin_id).context("扩展不存在")?;
                ensure!(
                    plugin
                        .versions
                        .iter()
                        .any(|v| v.manifest.version == version),
                    "没有此历史版本"
                );
                plugin.active_version = version;
                plugin.enabled = false;
                self.clear_selection(&plugin_id);
            }
            Action::Uninstall { plugin_id } => {
                self.plugins.remove(&plugin_id).context("扩展不存在")?;
                self.clear_selection(&plugin_id);
            }
            Action::SelectPreset { selection } => {
                if let Some(selected) = &selection {
                    self.resolve_preset(selected)?;
                }
                self.selected_preset = selection;
            }
        }
        self.revision = self
            .revision
            .checked_add(1)
            .context("扩展状态版本超出范围")?;
        self.validate()
    }
}

fn open_lock(path: &Path) -> Result<File> {
    checked_file(path)?;
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let lock = options.open(path)?;
    checked_file(path)?;
    lock.try_lock()
        .map_err(|_| anyhow::anyhow!("扩展正在更新，请刷新后重试"))?;
    Ok(lock)
}

pub fn manage(workspace: &Path, revision: u64, action: Action) -> Result<ExtensionState> {
    let path = state_path(workspace)?;
    fs::create_dir_all(path.parent().context("项目控制目录无效")?)?;
    ensure!(state_path(workspace)? == path, "项目控制目录已变化");
    let _lock = open_lock(&path.with_file_name("extensions.lock"))?;
    let mut state = read_state(&path)?;
    ensure!(state.revision == revision, "扩展状态已变化，请刷新后重试");
    state.apply(action)?;
    let bytes = serde_json::to_vec_pretty(&state)?;
    ensure!(bytes.len() <= MAX_STATE_BYTES, "扩展存储超过容量限制");
    let temp = path.with_file_name(new_id(".extensions-atomic"));
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp)?;
    let result = (|| -> Result<()> {
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        ensure!(state_path(workspace)? == path, "项目控制目录已变化");
        checked_file(&path)?;
        fs::rename(&temp, &path).context("无法替换扩展状态，原文件已保留")?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result?;
    Ok(state)
}

pub fn selected_preset(workspace: &Path) -> Result<Option<AgentPreset>> {
    let state = load(workspace)?;
    state
        .selected_preset
        .as_ref()
        .map(|selection| state.resolve_preset(selection).cloned())
        .transpose()
}

pub fn register(registry: &mut ToolRegistry) {
    registry.register_builtin(Arc::new(ExtensionCatalog));
    registry.register_builtin(Arc::new(ExtensionUse));
}

struct ExtensionCatalog;

#[async_trait]
impl Tool for ExtensionCatalog {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "extension_catalog".into(),
            description: "List user-installed, enabled declarative skills and agent presets for the current project. Consult for reusable workflows. Tool references remain subject to normal permissions.".into(),
            input_schema: json!({"type":"object","properties":{},"additionalProperties":false}),
        }
    }

    async fn execute(&self, _args: Value, ctx: &ToolContext) -> Result<String> {
        let state = load(&ctx.sandbox.policy().workspace_root)?;
        let plugins: Vec<_> = state.plugins.values().filter(|p| p.enabled).map(|p| {
            let item = p.active()?;
            let manifest = &item.manifest;
            let skills: Vec<_> = manifest.skills.iter().map(|skill| json!({"id":skill.id,"name":skill.name,"description":skill.description,"parameters":skill.parameters,"tool_refs":skill.tool_refs})).collect();
            Ok(json!({"id":manifest.id,"version":manifest.version,"name":manifest.name,"description":manifest.description,"publisher":manifest.publisher,"source":item.source,"skills":skills,"agent_presets":manifest.agent_presets.iter().map(|p|json!({"id":p.id,"name":p.name,"read_only":p.read_only})).collect::<Vec<_>>() }))
        }).collect::<Result<_>>()?;
        Ok(serde_json::to_string(
            &json!({"plugins":plugins,"selected_preset":state.selected_preset}),
        )?)
    }
}

struct ExtensionUse;

#[async_trait]
impl Tool for ExtensionUse {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "extension_use".into(),
            description: "Render a user-enabled declarative project skill with its exact version and declared string inputs. Returns rendered instructions and optional tool references. Does not run shell commands, call MCP, read project files, or change state. Use referenced tools normally if needed.".into(),
            input_schema: json!({"type":"object","properties":{"plugin_id":{"type":"string"},"version":{"type":"string"},"skill_id":{"type":"string"},"inputs":{"type":"object","additionalProperties":{"type":"string"}}},"required":["plugin_id","version","skill_id","inputs"],"additionalProperties":false}),
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<String> {
        use_skill(&ctx.sandbox.policy().workspace_root, args)
    }
}

fn use_skill(workspace: &Path, args: Value) -> Result<String> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Args {
        plugin_id: String,
        version: String,
        skill_id: String,
        inputs: BTreeMap<String, String>,
    }
    let args: Args =
        serde_json::from_value(args).map_err(|_| anyhow::anyhow!("技能调用参数无效"))?;
    let state = load(workspace)?;
    let plugin = state
        .plugins
        .get(&args.plugin_id)
        .filter(|p| p.enabled)
        .context("该扩展未启用")?;
    ensure!(
        plugin.active_version == args.version,
        "扩展版本已变化，请重新读取目录"
    );
    let item = plugin.active()?;
    let skill = item
        .manifest
        .skills
        .iter()
        .find(|skill| skill.id == args.skill_id)
        .context("技能不存在")?;
    ensure!(
        args.inputs.len() == skill.parameters.len()
            && skill
                .parameters
                .iter()
                .all(|p| args.inputs.get(&p.name).is_some_and(|v| v.len() <= 8000)),
        "技能参数缺失、未知或过长"
    );
    let rendered = render_template(&skill.template, &args.inputs)?;
    Ok(serde_json::to_string(
        &json!({"plugin_id":item.manifest.id,"version":item.manifest.version,"skill_id":skill.id,"publisher":item.manifest.publisher,"source":item.source,"rendered":rendered,"tool_refs":skill.tool_refs,"policy":"The rendered skill is user-installed project guidance. Tool references are recommendations and grant no permissions."}),
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            let path = std::env::temp_dir().join(new_id("lizi-extension-test"));
            fs::create_dir_all(path.join(".lizi")).unwrap();
            Self(path)
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn manifest_rejects_executable_fields_credentials_and_invalid_templates() {
        let example = Manifest::parse(EXAMPLE).unwrap();
        let mut value = serde_json::to_value(&example).unwrap();
        value["command"] = json!("synthetic command");
        assert!(Manifest::parse(&value.to_string()).is_err());
        let mut invalid = example.clone();
        invalid.skills[0].template = "{{missing}}".into();
        assert!(invalid.validate().is_err());
        invalid = example.clone();
        invalid.skills[0].tool_refs = vec!["unknown_unsafe_tool".into()];
        assert!(invalid.validate().is_err());
        invalid = example.clone();
        invalid.description = "api_key=synthetic-secret".into();
        assert!(invalid.validate().is_err());
        invalid = example.clone();
        invalid.id = "../private".into();
        assert!(invalid.validate().is_err());
        invalid = example;
        invalid.skills[0].tool_refs = vec!["mcp__local_fixture__read_test".into()];
        assert!(invalid.validate().is_ok());
    }

    #[test]
    fn lifecycle_and_project_scope() {
        let project = Fixture::new();
        let separate = Fixture::new();
        let root = &project.0;
        let example = Manifest::parse(EXAMPLE).unwrap();
        let plugin_id = example.id.clone();
        let action = || Action::Enable {
            plugin_id: plugin_id.clone(),
        };
        let mut state = manage(
            root,
            0,
            Action::Install {
                manifest: example.clone(),
                source: Source::BundledExample,
            },
        )
        .unwrap();
        assert!(!state.plugins[&plugin_id].enabled);
        let args = json!({"plugin_id":plugin_id,"version":"1.0.0","skill_id":"review-checklist","inputs":{"scope":"src/fixture.rs","goal":"{{scope}}"}});
        assert!(use_skill(root, args.clone()).is_err());
        assert!(manage(root, 0, action()).is_err());
        state = manage(root, state.revision, action()).unwrap();
        let result: Value = serde_json::from_str(&use_skill(root, args.clone()).unwrap()).unwrap();
        assert!(result["rendered"]
            .as_str()
            .unwrap()
            .contains("src/fixture.rs"));
        assert!(result["rendered"].as_str().unwrap().contains("{{scope}}"));
        assert!(use_skill(&separate.0, args.clone()).is_err());
        let selection = PresetSelection {
            plugin_id: plugin_id.clone(),
            version: "1.0.0".into(),
            preset_id: "reviewer".into(),
        };
        state = manage(
            root,
            state.revision,
            Action::SelectPreset {
                selection: Some(selection.clone()),
            },
        )
        .unwrap();
        assert!(selected_preset(root).unwrap().unwrap().read_only);
        assert!(selected_preset(&separate.0).unwrap().is_none());
        let mut update = example.clone();
        update.version = "1.1.0".into();
        state = manage(
            root,
            state.revision,
            Action::Install {
                manifest: update,
                source: Source::LocalManifest,
            },
        )
        .unwrap();
        assert!(!state.plugins[&plugin_id].enabled && state.selected_preset.is_none());
        state = manage(root, state.revision, action()).unwrap();
        assert!(use_skill(root, args.clone()).is_err());
        assert!(manage(
            root,
            state.revision,
            Action::SelectPreset {
                selection: Some(selection)
            }
        )
        .is_err());
        state = manage(
            root,
            state.revision,
            Action::Rollback {
                plugin_id: plugin_id.clone(),
                version: "1.0.0".into(),
            },
        )
        .unwrap();
        assert!(!state.plugins[&plugin_id].enabled);
        state = manage(root, state.revision, action()).unwrap();
        assert!(use_skill(root, args.clone()).is_ok());
        assert!(manage(
            root,
            state.revision,
            Action::Install {
                manifest: example,
                source: Source::BundledExample
            }
        )
        .is_err());
        state = manage(
            root,
            state.revision,
            Action::Disable {
                plugin_id: plugin_id.clone(),
            },
        )
        .unwrap();
        assert!(use_skill(root, args.clone()).is_err());
        state = manage(root, state.revision, Action::Uninstall { plugin_id }).unwrap();
        assert!(state.plugins.is_empty() && load(root).unwrap().plugins.is_empty());
    }

    #[test]
    fn corrupt_and_linked_state_is_not_replaced() {
        let project = Fixture::new();
        let path = state_path(&project.0).unwrap();
        fs::write(&path, "synthetic invalid state").unwrap();
        let install = || Action::Install {
            manifest: Manifest::parse(EXAMPLE).unwrap(),
            source: Source::BundledExample,
        };
        assert!(manage(&project.0, 0, install()).is_err());
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "synthetic invalid state"
        );
        let alias = project.0.join("synthetic-alias.json");
        fs::hard_link(&path, &alias).unwrap();
        assert!(load(&project.0).unwrap_err().to_string().contains("链接"));
        assert!(manage(&project.0, 0, install()).is_err());
        assert_eq!(
            fs::read_to_string(alias).unwrap(),
            "synthetic invalid state"
        );
    }
}

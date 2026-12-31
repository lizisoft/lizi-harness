//! Per-model hints are scoped to one saved provider. Selection never changes a
//! server address or silently transfers the conversation to a second provider.
use anyhow::{bail, ensure, Result};
use base64::{engine::general_purpose::STANDARD, Engine};
use lizi_context::ContextCompiler;
use lizi_llm::{model_capabilities, CapabilitySource, ModelApi, ModelCapabilities};
use lizi_protocol::ReasoningEffort;
use lizi_runtime::{AutonomyConfig, AutonomyMode};
use lizi_store::{HarnessConfig, ModelPreference, ModelProfile};
use serde_json::{json, Value};
use std::collections::HashSet;

pub(crate) fn autonomy(cfg: &HarnessConfig) -> AutonomyConfig {
    serde_json::from_value(cfg.autonomy.clone()).unwrap_or_default()
}

/// Public routing snapshot for a Studio tab. Never include a key or key digest.
pub(super) fn binding(cfg: &HarnessConfig, profile: &ModelProfile) -> String {
    let policy = cfg.model_policies.get(&profile.id);
    let input = json!([
        cfg.active_profile_id,
        profile.id,
        profile.provider,
        profile.api_base,
        profile.model,
        cfg.model_preference,
        policy.map(|p| &p.credential_revision),
        policy.map(|p| &p.routing),
        policy.map(|p| &p.auto_models)
    ])
    .to_string();
    STANDARD.encode(ring::digest::digest(
        &ring::digest::SHA256,
        input.as_bytes(),
    ))
}

fn checked_hint(value: &Value) -> Result<ModelCapabilities> {
    let caps: ModelCapabilities = serde_json::from_value(value.clone())?;
    ensure!(
        caps.context_window
            .is_none_or(|n| (1..=1_000_000_000).contains(&n)),
        "请填写有效的上下文窗口。"
    );
    ensure!(
        caps.max_output_tokens
            .is_none_or(|n| (1..=1_000_000_000).contains(&n)),
        "请填写有效的最大输出量。"
    );
    ensure!(
        caps.output_token_parameter
            .as_deref()
            .is_none_or(|name| matches!(name, "max_tokens" | "max_completion_tokens")),
        "无法识别输出参数。"
    );
    ensure!(
        caps.reasoning_levels
            .as_ref()
            .is_none_or(|list| list.len() <= 8),
        "推理强度档位过多。"
    );
    Ok(caps)
}

pub(super) fn validate(cfg: &mut HarnessConfig, existing: &HarnessConfig) -> Result<()> {
    ensure!(
        (1..=1_000_000).contains(&cfg.max_steps),
        "最大步数须在 1 到 1000000 之间。"
    );
    ensure!(
        cfg.max_cost_usd.is_finite() && cfg.max_cost_usd > 0.,
        "费用上限应大于零。"
    );
    if !cfg.autonomy.is_null() {
        let a: AutonomyConfig = serde_json::from_value(cfg.autonomy.clone())?;
        ensure!(
            (1..=1_000_000).contains(&a.initial_steps)
                && (1..=1_000_000).contains(&a.step_extension)
                && (2..=8).contains(&a.max_repeated_failures)
                && (1..=10).contains(&a.max_verification_attempts)
                && (1..=8).contains(&a.max_parallel_workers)
                && (1..=3).contains(&a.max_subagent_depth),
            "自主执行参数超出允许范围，请检查设置。"
        );
        cfg.autonomy = serde_json::to_value(a)?;
    }
    cfg.model_policies
        .retain(|id, _| cfg.profiles.iter().any(|p| p.id == *id));
    // Never trust a revision supplied by the browser. Rotate even when a provider
    // previously had no routing policy, so a stale tab cannot send to a new account.
    for p in &cfg.profiles {
        let previous = existing.model_policies.get(&p.id);
        let changed = existing
            .profiles
            .iter()
            .find(|old| old.id == p.id)
            .is_some_and(|old| {
                old.api_key.trim() != p.api_key.trim()
                    || old.provider != p.provider
                    || old.api_base.trim_end_matches('/') != p.api_base.trim_end_matches('/')
            });
        if changed || previous.is_some() || cfg.model_policies.contains_key(&p.id) {
            cfg.model_policies
                .entry(p.id.clone())
                .or_default()
                .credential_revision = if changed {
                lizi_protocol::new_id("account")
            } else {
                previous
                    .map(|s| s.credential_revision.clone())
                    .unwrap_or_default()
            };
        }
    }
    for (id, settings) in &mut cfg.model_policies {
        let p = cfg.profiles.iter().find(|p| p.id == *id).unwrap();
        if let Some(prior) = existing.profiles.iter().find(|profile| profile.id == *id) {
            if prior.provider != p.provider
                || prior.api_base.trim_end_matches('/') != p.api_base.trim_end_matches('/')
            {
                *settings = lizi_store::ModelPolicy {
                    credential_revision: settings.credential_revision.clone(),
                    ..Default::default()
                };
                continue;
            }
            // Candidate authorization belongs to these exact credentials, even if a new
            // credential points at the same endpoint. Explicit routes retain their old behavior.
            if prior.api_key.trim() != p.api_key.trim() {
                settings.auto_models.clear();
            }
        }
        ensure!(settings.auto_models.len() <= 1000, "授权候选模型过多。");
        let mut seen = HashSet::new();
        for model in &mut settings.auto_models {
            ensure!(valid_id(model), "授权候选模型名称不合法。");
            *model = model.trim().to_owned();
        }
        settings.auto_models.retain(|m| seen.insert(m.clone()));
        ensure!(
            settings.discovered.len() <= 5000 && settings.overrides.len() <= 1000,
            "模型能力记录过多。"
        );
        for (model, val) in settings
            .discovered
            .iter_mut()
            .chain(settings.overrides.iter_mut())
        {
            ensure!(valid_id(model), "模型名称不合法。");
            let hints = checked_hint(val)?;
            let mut out = serde_json::to_value(hints)?;
            if let Some(obj) = out.as_object_mut() {
                obj.retain(|k, v| !v.is_null() && k != "api" && k != "provenance");
            }
            *val = out;
        }
        let r = &settings.routing;
        ensure!(
            r.long_threshold
                .is_none_or(|n| (1..=100_000_000).contains(&n)),
            "长输入阈值超出允许范围。"
        );
        for target in [
            &r.image,
            &r.long_context,
            &r.project,
            &r.worker,
            &r.short_chat,
        ] {
            if !target.is_empty() && !valid_id(target) {
                bail!("路由模型名称不合法。")
            }
        }
    }
    Ok(())
}
fn valid_id(model: &str) -> bool {
    !model.trim().is_empty() && model.len() <= 1024 && !model.chars().any(char::is_control)
}

pub(super) fn capabilities(
    cfg: &HarnessConfig,
    p: &ModelProfile,
    model: &str,
) -> Result<ModelCapabilities> {
    let mut caps = model_capabilities(&p.provider, &p.api_base, model);
    if let Some(settings) = cfg.model_policies.get(&p.id) {
        for (index, map) in [&settings.discovered, &settings.overrides]
            .into_iter()
            .enumerate()
        {
            let Some(val) = map.get(model) else { continue };
            let hints = checked_hint(val)?;
            let mut fields = serde_json::to_value(&caps)?;
            for (key, v) in serde_json::to_value(hints)?.as_object().unwrap() {
                if !v.is_null() && key != "api" && key != "provenance" {
                    fields[key] = v.clone();
                }
            }
            if index == 0 && val.as_object().is_some_and(|o| !o.is_empty()) {
                fields["provenance"] = json!("provider_metadata");
            }
            caps = serde_json::from_value(fields)?;
        }
    }
    if caps.provenance == CapabilitySource::ProviderMetadata
        && !known_compatibility(model)
        && !declared_reasoning(cfg, p, model)
    {
        // Non-reasoning metadata does not confirm the legacy generic effort scale.
        caps.reasoning_levels = None;
    }
    Ok(caps)
}

/// Only an actual declaration of reasoning levels establishes explicit Off
/// support. Field precedence must match capabilities(): override, discovery,
/// then the legacy estimate. The estimate alone cannot authorize wire "none".
pub(super) fn declared_off_support(
    cfg: &HarnessConfig,
    p: &ModelProfile,
    model: &str,
) -> Result<bool> {
    if let Some(settings) = cfg.model_policies.get(&p.id) {
        for map in [&settings.overrides, &settings.discovered] {
            if let Some(hint) = map.get(model) {
                if let Some(levels) = checked_hint(hint)?.reasoning_levels {
                    return Ok(levels.contains(&ReasoningEffort::Off));
                }
            }
        }
    }
    Ok(false)
}

/// Initial document transport, determined before constructing or calling a provider.
#[derive(Debug, Clone, Copy, serde::Serialize)]
pub(super) struct DocTransport {
    pub api: ModelApi,
    pub reason: &'static str,
    pub effort: ReasoningEffort,
}

fn official_openai_endpoint(profile: &ModelProfile) -> bool {
    if !matches!(
        profile.provider.to_ascii_lowercase().as_str(),
        "openai" | "openai_compat"
    ) {
        return false;
    }
    // Mirror configured_provider's effective base; do not infer identity from a
    // profile label, the model name, a substring of the host, or a proxy.
    let base = match profile.api_base.trim() {
        "" => "https://api.openai.com/v1",
        base => base,
    };
    reqwest::Url::parse(base).is_ok_and(|url| {
        url.scheme() == "https"
            && url.host_str() == Some("api.openai.com")
            && url.port_or_known_default() == Some(443)
            && url.path().trim_end_matches('/') == "/v1"
            && url.username().is_empty()
            && url.password().is_none()
            && url.query().is_none()
            && url.fragment().is_none()
    })
}

fn official_native_reasoning_model(profile: &ModelProfile) -> bool {
    let model = profile.model.to_ascii_lowercase();
    let mut parts = model.split(['-', '.']);
    let family = match parts.next() {
        Some("gpt") => matches!(parts.next(), Some("5" | "6")),
        Some("o1" | "o3" | "o4" | "codex") => true,
        _ => false,
    };
    // The legacy native provider recognizes several incompatible vendor families
    // plus generic aliases. Restrict automatic selection to known OpenAI reasoning
    // families, and leave specialised models and unknown IDs in their saved mode.
    if model.trim() != model
        || model.contains(['/', ':'])
        || !known_compatibility(&model)
        || !family
        || model.split('-').any(|part| {
            matches!(
                part,
                "chat"
                    | "audio"
                    | "realtime"
                    | "search"
                    | "transcribe"
                    | "tts"
                    | "image"
                    | "instruct"
            )
        })
        || model.starts_with("o1-preview")
        || model.starts_with("o1-mini")
    {
        return false;
    }
    let native = model_capabilities("openai_responses", &profile.api_base, &profile.model);
    native.provenance == CapabilitySource::LegacyCompatibility
        && native
            .reasoning_levels
            .is_some_and(|levels| levels.iter().any(|level| *level != ReasoningEffort::Off))
}

pub(super) fn doc_transport(cfg: &HarnessConfig, profile: &ModelProfile) -> Result<DocTransport> {
    let caps = capabilities(cfg, profile, &profile.model)?;
    let mut selection = DocTransport {
        api: caps.api,
        reason: "configured_api",
        effort: effort(&caps, cfg.reasoning_effort),
    };
    // Tool calls on these official reasoning models require native Responses in
    // cases where Chat Completions rejects reasoning_effort, even when omitted.
    // Model declarations and a known native transport establish this locally.
    if caps.api == ModelApi::ChatCompletions
        && caps.tools != Some(false)
        && official_openai_endpoint(profile)
        && official_native_reasoning_model(profile)
    {
        let mut native = profile.clone();
        native.provider = "openai_responses".to_owned();
        let caps = capabilities(cfg, &native, &native.model)?;
        if effort(&caps, cfg.reasoning_effort) == selection.effort {
            selection.api = ModelApi::Responses;
            selection.reason = "official_tool_reasoning";
        }
    }
    Ok(selection)
}

pub(super) struct Selection {
    pub model: String,
    pub reason: &'static str,
    pub worker: Option<String>,
    pub reasoning_effort: ReasoningEffort,
    pub recovery_effort: Option<ReasoningEffort>,
    pub effort_reason: &'static str,
    pub tuning: AutonomyConfig,
    pub tuning_reason: &'static str,
    pub preference: ModelPreference,
    pub task_kind: &'static str,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TaskKind {
    Simple,
    Standard,
    Complex,
}

impl TaskKind {
    fn name(self) -> &'static str {
        match self {
            Self::Simple => "simple",
            Self::Standard => "standard",
            Self::Complex => "complex",
        }
    }
}

struct TaskShape {
    kind: TaskKind,
    chars: usize,
    estimated_tokens: usize,
    has_images: bool,
    needs_tools: bool,
    parallel: bool,
}

fn task_shape(
    request: &super::chat::ChatStreamReq,
    project: bool,
    history_has_images: bool,
) -> TaskShape {
    let mut chars = request.prompt.chars().count();
    let mut estimated_tokens = ContextCompiler::estimate_tokens(&request.prompt);
    for body in request
        .attachments
        .iter()
        .filter_map(|a| a.content.as_ref())
    {
        chars = chars.saturating_add(body.chars().count());
        estimated_tokens = estimated_tokens.saturating_add(ContextCompiler::estimate_tokens(body));
    }
    let parallel = !request.parallel_tasks.is_empty();
    let has_images = !request.images.is_empty() || history_has_images;
    let prompt = request.prompt.trim().to_lowercase();
    let contains_complex_intent = [
        "分析",
        "排查",
        "架构",
        "设计",
        "评估",
        "比较",
        "证明",
        "调试",
        "重构",
        "研究",
        "implement",
        "analyze",
        "analyse",
        "compare",
        "debug",
        "design",
        "prove",
        "research",
        "refactor",
        "troubleshoot",
        "review",
        "audit",
    ]
    .iter()
    .any(|word| prompt.contains(word));
    let simple_text = [
        "你好",
        "您好",
        "在吗",
        "早上好",
        "谢谢",
        "hi",
        "hello",
        "thanks",
    ]
    .contains(&prompt.trim_end_matches(['。', '！', '!', '?', '？', '.']))
        || ["翻译", "润色", "translate ", "rewrite "]
            .iter()
            .any(|prefix| prompt.starts_with(prefix));
    let short_standalone = !parallel
        && !has_images
        && request.attachments.is_empty()
        && request.continue_from.is_none()
        && chars <= 120
        && request.session_id.is_none()
        && !contains_complex_intent;
    // A project being open does not by itself make a short explanatory question
    // complex. Keep the regular tools and adaptive recovery available to the model.
    let explanatory_question = prompt.ends_with(['?', '？'])
        && ["什么是", "怎样理解", "如何理解", "what is ", "what does "]
            .iter()
            .any(|prefix| prompt.starts_with(prefix));
    let kind = if simple_text && short_standalone {
        TaskKind::Simple
    } else if explanatory_question && short_standalone {
        TaskKind::Standard
    } else if project
        || parallel
        || has_images
        || !request.attachments.is_empty()
        || request.continue_from.is_some()
        || chars >= 800
        || contains_complex_intent
    {
        TaskKind::Complex
    } else {
        // Unknown intent, including follow-ups, gets the regular reasoning level.
        TaskKind::Standard
    };
    TaskShape {
        kind,
        chars,
        estimated_tokens,
        has_images,
        needs_tools: project || parallel,
        parallel,
    }
}

fn rank(effort: ReasoningEffort) -> u8 {
    match effort {
        ReasoningEffort::Off => 0,
        ReasoningEffort::Low => 1,
        ReasoningEffort::Medium => 2,
        ReasoningEffort::High => 3,
        ReasoningEffort::XHigh => 4,
        ReasoningEffort::Max => 5,
    }
}

/// Old transports expose a generic effort scale for arbitrary aliases. A compatible
/// wire format alone is insufficient evidence of optional reasoning controls.
fn declared_reasoning(cfg: &HarnessConfig, p: &ModelProfile, model: &str) -> bool {
    cfg.model_policies.get(&p.id).is_some_and(|settings| {
        [&settings.discovered, &settings.overrides]
            .iter()
            .any(|map| {
                map.get(model)
                    .is_some_and(|hint| hint["reasoning_levels"].is_array())
            })
    })
}

fn known_compatibility(model: &str) -> bool {
    let lower = model.to_ascii_lowercase();
    let tail = lower.rsplit('/').next().unwrap_or(&lower);
    // These families already have dedicated transport compatibility rules in lizi-llm.
    [
        "gpt-3.5",
        "gpt-4",
        "gpt-5",
        "gpt-6",
        "o1",
        "o3",
        "o4",
        "deepseek",
        "claude-3",
        "claude-4",
        "claude-5",
        "claude-opus-4",
        "claude-sonnet-4",
        "claude-haiku-4",
        "gemini",
        "qwen",
        "qwq",
        "llama-3",
        "mistral",
        "gemma-2",
    ]
    .iter()
    .any(|prefix| tail.starts_with(prefix))
        || tail.contains("codex")
}

fn established_efforts<'a>(
    cfg: &HarnessConfig,
    p: &ModelProfile,
    model: &str,
    caps: &'a ModelCapabilities,
) -> Option<&'a [ReasoningEffort]> {
    if declared_reasoning(cfg, p, model)
        || caps.provenance == CapabilitySource::Mock
        || known_compatibility(model)
    {
        caps.reasoning_levels.as_deref()
    } else {
        None
    }
}

fn select_effort(
    cfg: &HarnessConfig,
    p: &ModelProfile,
    model: &str,
    caps: &ModelCapabilities,
    request: &super::chat::ChatStreamReq,
    preference: ModelPreference,
    task: &TaskShape,
) -> (ReasoningEffort, &'static str) {
    if let Some(explicit) = request.reasoning_effort {
        return (effort(caps, explicit), "本次手动指定");
    }
    if preference == ModelPreference::Manual || autonomy(cfg).mode == AutonomyMode::Basic {
        return (effort(caps, cfg.reasoning_effort), "沿用保存的推理强度");
    }
    let Some(levels) = established_efforts(cfg, p, model, caps) else {
        return (ReasoningEffort::Off, "推理档位未知，使用接口默认");
    };
    if levels.is_empty() {
        return (ReasoningEffort::Off, "模型未开放可调推理档位");
    }
    let (selected, why) = match preference {
        ModelPreference::Fast => (
            levels.iter().copied().min_by_key(|level| rank(*level)),
            "快速优先，使用最低可用推理档位",
        ),
        ModelPreference::Deep => (
            levels.iter().copied().max_by_key(|level| rank(*level)),
            "深入优先，使用最高可用推理档位",
        ),
        ModelPreference::Auto => match task.kind {
            TaskKind::Simple => (
                levels.iter().copied().min_by_key(|level| rank(*level)),
                "简单请求，使用最低可用推理档位",
            ),
            TaskKind::Standard => (
                lizi_llm::clamp_reasoning_effort(ReasoningEffort::Medium, levels),
                "常规请求，使用适中的推理档位",
            ),
            TaskKind::Complex => (
                lizi_llm::clamp_reasoning_effort(ReasoningEffort::High, levels),
                "复杂任务，使用较高推理档位",
            ),
        },
        ModelPreference::Manual => unreachable!("handled above"),
    };
    (selected.unwrap_or(ReasoningEffort::Off), why)
}

fn recovery_effort(
    cfg: &HarnessConfig,
    p: &ModelProfile,
    caps: &ModelCapabilities,
    request: &super::chat::ChatStreamReq,
    choice: &Selection,
) -> Option<ReasoningEffort> {
    if choice.preference != ModelPreference::Auto
        || choice.tuning.mode == AutonomyMode::Basic
        || request.reasoning_effort.is_some()
        || request
            .model_override
            .as_deref()
            .is_some_and(|model| !model.trim().is_empty())
        || caps.reasoning_fixed_on == Some(true)
    {
        return None;
    }
    // Recovery stays on the selected model and can spend at most one additional
    // declared level. A compatible transport alone cannot establish a new level.
    established_efforts(cfg, p, &choice.model, caps)?
        .iter()
        .copied()
        .filter(|level| rank(*level) > rank(choice.reasoning_effort))
        .min_by_key(|level| rank(*level))
}

fn select_tuning(
    cfg: &HarnessConfig,
    caps: &ModelCapabilities,
    task: &TaskShape,
) -> (AutonomyConfig, &'static str) {
    let saved = autonomy(cfg);
    if saved.mode == AutonomyMode::Basic {
        return (saved, "Basic 对照模式");
    }
    if cfg.manual_autonomy {
        return (saved, "沿用保存的执行参数");
    }
    // Only progress-based soft allowances vary. Leave planning, compaction, parallel
    // work, verification and depth available to the model and preserve hard budgets.
    // The saved manual values are retained for whenever the user switches back to manual.
    let mut tuning = AutonomyConfig::default();
    tuning.mode = saved.mode;
    let roomy = caps.prompt_budget(64_000) >= 64_000;
    let (initial, extension) = match task.kind {
        TaskKind::Simple => (6, 4),
        TaskKind::Standard => (8, 4),
        TaskKind::Complex if roomy => (16, 8),
        TaskKind::Complex => (12, 6),
    };
    tuning.initial_steps = initial.min(cfg.max_steps).max(1);
    tuning.step_extension = extension.min(cfg.max_steps).max(1);
    (tuning, "根据任务和可用空间分配步数，有进展时可继续追加")
}

fn automatic_candidate(
    cfg: &HarnessConfig,
    p: &ModelProfile,
    caps: &ModelCapabilities,
    task: &TaskShape,
    preference: ModelPreference,
) -> Result<Option<(String, &'static str)>> {
    let Some(settings) = cfg.model_policies.get(&p.id) else {
        return Ok(None);
    };
    let need_image = task.has_images && caps.vision != Some(true);
    let need_tools = (task.parallel && caps.tools != Some(true))
        || (task.needs_tools && caps.tools == Some(false));
    // The compiler uses the same approximate token counter. Keep headroom for the
    // system prompt and tools; this is a routing hint, never a hard input rejection.
    let target_tokens = task.estimated_tokens.saturating_add(4_096);
    let need_context = target_tokens > caps.prompt_budget(64_000);
    let need_deep = preference == ModelPreference::Deep
        && caps.reasoning_fixed_on != Some(true)
        && established_efforts(cfg, p, &p.model, caps).is_some_and(|levels| {
            levels
                .iter()
                .all(|level| rank(*level) < rank(ReasoningEffort::High))
        });
    let reason = if need_image {
        "自动匹配：授权候选明确支持图片"
    } else if need_tools {
        "自动匹配：授权候选明确支持工具"
    } else if need_context {
        "自动匹配：授权候选的上下文容纳空间更合适"
    } else if need_deep {
        "深入优先：授权候选提供更高的可调推理档位"
    } else {
        return Ok(None);
    };
    let deep_only = need_deep && !(need_image || need_tools || need_context);
    for model in &settings.auto_models {
        if model == &p.model || !valid_id(model) {
            continue;
        }
        let candidate = capabilities(cfg, p, model)?;
        let context_fits = candidate.prompt_budget(64_000) >= target_tokens;
        if task.has_images && candidate.vision != Some(true)
            || task.needs_tools && candidate.tools != Some(true)
            || need_context && candidate.context_window.is_none()
            || !context_fits
            || deep_only && !declared_reasoning(cfg, p, model)
            || deep_only
                && !candidate.reasoning_levels.as_ref().is_some_and(|levels| {
                    levels
                        .iter()
                        .any(|level| rank(*level) >= rank(ReasoningEffort::High))
                })
        {
            continue;
        }
        return Ok(Some((model.clone(), reason)));
    }
    Ok(None)
}

pub(super) fn choose(
    cfg: &HarnessConfig,
    p: &ModelProfile,
    request: &super::chat::ChatStreamReq,
    project: bool,
    previous: Option<&str>,
    history_has_images: bool,
) -> Result<Selection> {
    let preference = request.model_preference.unwrap_or(cfg.model_preference);
    let task = task_shape(request, project, history_has_images);
    let routing = cfg
        .model_policies
        .get(&p.id)
        .map(|s| &s.routing)
        .filter(|r| r.enabled && p.provider != "mock" && preference != ModelPreference::Manual);
    let mut choice = Selection {
        model: p.model.clone(),
        reason: "当前模型",
        worker: None,
        reasoning_effort: ReasoningEffort::Off,
        recovery_effort: None,
        effort_reason: "",
        tuning: autonomy(cfg),
        tuning_reason: "",
        preference,
        task_kind: task.kind.name(),
    };
    if let Some(r) = routing {
        if project && !r.worker.trim().is_empty() {
            choice.worker = Some(r.worker.trim().into());
        }
    }
    if let Some(force) = request
        .model_override
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        choice.model = force.into();
        choice.reason = "手动指定";
    } else if preference == ModelPreference::Manual {
        choice.reason = "手动固定当前模型";
    } else if request.continue_from.is_some() && previous.is_some() {
        choice.model = previous.unwrap_or_default().trim().into();
        choice.reason = "延续上次任务";
    } else if let Some(r) = routing {
        let route = if task.has_images && !r.image.trim().is_empty() {
            Some((r.image.as_str(), "图片输入"))
        } else if task.chars >= r.long_threshold.unwrap_or(8000)
            && !r.long_context.trim().is_empty()
        {
            Some((r.long_context.as_str(), "长输入"))
        } else if project && !r.project.trim().is_empty() {
            Some((r.project.as_str(), "项目开发"))
        } else if !project
            && !task.has_images
            && request.attachments.is_empty()
            && task.chars <= 240
            && request.session_id.is_none()
            && !r.short_chat.trim().is_empty()
        {
            Some((r.short_chat.as_str(), "简短新对话"))
        } else {
            None
        };
        if let Some((model, why)) = route {
            choice.model = model.trim().to_owned();
            choice.reason = why;
        }
    }
    ensure!(valid_id(&choice.model), "请先选择模型。");
    let mut caps = capabilities(cfg, p, &choice.model)?;
    if choice.reason == "当前模型"
        && request.continue_from.is_none()
        && preference != ModelPreference::Manual
        && choice.tuning.mode != AutonomyMode::Basic
        && p.provider != "mock"
    {
        let candidate_preference = if request.reasoning_effort.is_some() {
            ModelPreference::Auto
        } else {
            preference
        };
        if let Some((model, why)) = automatic_candidate(cfg, p, &caps, &task, candidate_preference)?
        {
            choice.model = model;
            choice.reason = why;
            caps = capabilities(cfg, p, &choice.model)?;
        }
    }
    if task.has_images && caps.vision == Some(false) {
        bail!("所选模型不支持图片，请指定可接收图片的模型。")
    }
    if !request.parallel_tasks.is_empty() && caps.tools == Some(false) {
        bail!("当前模型未开放工具调用，无法并行开发。")
    }
    (choice.reasoning_effort, choice.effort_reason) =
        select_effort(cfg, p, &choice.model, &caps, request, preference, &task);
    (choice.tuning, choice.tuning_reason) = select_tuning(cfg, &caps, &task);
    choice.recovery_effort = recovery_effort(cfg, p, &caps, request, &choice);
    Ok(choice)
}

pub(super) fn effort(caps: &ModelCapabilities, requested: ReasoningEffort) -> ReasoningEffort {
    match caps.reasoning_levels.as_deref() {
        Some(levels) => {
            lizi_llm::clamp_reasoning_effort(requested, levels).unwrap_or(ReasoningEffort::Off)
        }
        None => requested,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn manual_fields_merge_with_metadata_but_do_not_change_provider() {
        let mut cfg = HarnessConfig::default();
        let p = cfg.profiles[0].clone();
        let s = cfg.model_policies.entry(p.id.clone()).or_default();
        s.discovered.insert("new".into(),json!({"api":"responses","context_window":500000,"vision":false,"max_output_tokens":16000}));
        s.overrides
            .insert("new".into(), json!({"context_window":200000,"tools":true}));
        validate(&mut cfg, &HarnessConfig::default()).unwrap();
        let c = capabilities(&cfg, &p, "new").unwrap();
        assert_eq!(c.api, lizi_llm::ModelApi::ChatCompletions);
        assert_eq!(c.context_window, Some(200000));
        assert_eq!(c.vision, Some(false));
        assert_eq!(c.prompt_budget(64000), 184000);
        assert_eq!(c.tools, Some(true));
        assert_eq!(capabilities(&cfg, &p, "other").unwrap().vision, None);
        let old = cfg.clone();
        cfg.profiles[0].api_base = "http://127.0.0.1:11000".into();
        validate(&mut cfg, &old).unwrap();
        assert!(cfg.model_policies[&p.id].overrides.is_empty());
    }
    #[test]
    fn routes_are_opt_in_and_explicit_requests_take_priority() {
        let mut cfg = HarnessConfig::default();
        let mut p = cfg.profiles[0].clone();
        p.model = "ordinary".into();
        let mut req: super::super::chat::ChatStreamReq =
            serde_json::from_value(json!({"prompt":"small"})).unwrap();
        let r = &mut cfg.model_policies.entry(p.id.clone()).or_default().routing;
        r.project = "code".into();
        r.long_context = "long".into();
        r.image = "vision".into();
        r.worker = "helper".into();
        r.short_chat = "brief".into();
        r.long_threshold = Some(25);
        assert_eq!(
            choose(&cfg, &p, &req, true, None, false).unwrap().model,
            "ordinary"
        );
        cfg.model_policies.get_mut(&p.id).unwrap().routing.enabled = true;
        let select = |req: &super::super::chat::ChatStreamReq, project, images| {
            choose(&cfg, &p, req, project, Some("prior"), images).unwrap()
        };
        assert_eq!(select(&req, false, false).model, "brief");
        let code = select(&req, true, false);
        assert_eq!(code.model, "code");
        assert_eq!(code.worker.as_deref(), Some("helper"));
        req.model_preference = Some(ModelPreference::Manual);
        let manual = select(&req, true, false);
        assert_eq!(manual.model, "ordinary");
        assert_eq!(manual.worker, None);
        req.model_preference = None;
        req.prompt = "large".repeat(50);
        assert_eq!(select(&req, true, false).model, "long");
        assert_eq!(select(&req, true, true).model, "vision");
        req.continue_from = Some("evt".into());
        assert_eq!(select(&req, true, true).model, "prior");
        req.model_override = Some("explicit".into());
        assert_eq!(select(&req, true, true).model, "explicit");
    }
    #[test]
    fn invalid_hard_limits_cannot_be_saved() {
        let old = HarnessConfig::default();
        let mut cfg = old.clone();
        cfg.autonomy = json!({"max_subagent_depth":10});
        assert!(validate(&mut cfg, &old).is_err());
        cfg.autonomy = Value::Null;
        cfg.max_cost_usd = 0.;
        assert!(validate(&mut cfg, &old).is_err());
    }

    #[test]
    fn auto_reasoning_follows_the_task_and_explicit_settings_win() {
        let mut cfg = HarnessConfig::default();
        let mut p = cfg
            .profiles
            .iter()
            .find(|profile| profile.id == "openai")
            .unwrap()
            .clone();
        p.model = "fixture".into();
        cfg.model_policies.entry(p.id.clone()).or_default().discovered.insert(
            p.model.clone(),
            json!({"reasoning_levels":["off","low","medium","high","max"],"context_window":200000}),
        );
        let mut req: super::super::chat::ChatStreamReq =
            serde_json::from_value(json!({"prompt":"你好"})).unwrap();
        let simple = choose(&cfg, &p, &req, false, None, false).unwrap();
        assert_eq!(simple.task_kind, "simple");
        assert_eq!(
            choose(&cfg, &p, &req, true, None, false).unwrap().task_kind,
            "simple"
        );
        assert_eq!(simple.reasoning_effort, ReasoningEffort::Off);
        assert_eq!(simple.tuning.initial_steps, 6);
        req.prompt = "排查故障，分析原因，并复测修复结果。".into();
        let complex = choose(&cfg, &p, &req, false, None, false).unwrap();
        assert_eq!(complex.task_kind, "complex");
        assert_eq!(complex.reasoning_effort, ReasoningEffort::High);
        assert_eq!(complex.recovery_effort, Some(ReasoningEffort::Max));
        assert_eq!(complex.tuning.initial_steps, 16);
        assert_eq!(
            complex.tuning.max_parallel_workers,
            AutonomyConfig::default().max_parallel_workers
        );
        req.model_preference = Some(ModelPreference::Deep);
        assert_eq!(
            choose(&cfg, &p, &req, false, None, false)
                .unwrap()
                .reasoning_effort,
            ReasoningEffort::Max
        );
        req.model_preference = Some(ModelPreference::Fast);
        assert_eq!(
            choose(&cfg, &p, &req, false, None, false)
                .unwrap()
                .reasoning_effort,
            ReasoningEffort::Off
        );
        req.reasoning_effort = Some(ReasoningEffort::Low);
        assert_eq!(
            choose(&cfg, &p, &req, false, None, false)
                .unwrap()
                .reasoning_effort,
            ReasoningEffort::Low
        );
        req.reasoning_effort = None;
        req.model_preference = Some(ModelPreference::Manual);
        cfg.reasoning_effort = ReasoningEffort::Max;
        cfg.autonomy = json!({"initial_steps":3,"max_parallel_workers":2});
        let manual = choose(&cfg, &p, &req, false, None, false).unwrap();
        assert_eq!(manual.reasoning_effort, ReasoningEffort::Max);
        assert_eq!(manual.tuning.initial_steps, 16);
        assert_eq!(
            manual.tuning.max_parallel_workers,
            AutonomyConfig::default().max_parallel_workers
        );
        cfg.manual_autonomy = true;
        let fixed_tuning = choose(&cfg, &p, &req, false, None, false).unwrap();
        assert_eq!(fixed_tuning.tuning.initial_steps, 3);
        assert_eq!(fixed_tuning.tuning.max_parallel_workers, 2);
        req.model_preference = Some(ModelPreference::Auto);
        assert_eq!(
            choose(&cfg, &p, &req, false, None, false)
                .unwrap()
                .tuning
                .max_parallel_workers,
            2
        );
        cfg.autonomy = json!({"mode":"basic","initial_steps":5});
        assert_eq!(
            choose(&cfg, &p, &req, false, None, false).unwrap().tuning,
            autonomy(&cfg)
        );
        assert_eq!(
            choose(&cfg, &p, &req, false, None, false)
                .unwrap()
                .reasoning_effort,
            ReasoningEffort::Max
        );
    }

    #[test]
    fn automatic_recovery_effort_uses_only_the_next_established_level() {
        let mut cfg = HarnessConfig::default();
        let mut p = cfg
            .profiles
            .iter()
            .find(|profile| profile.id == "openai")
            .unwrap()
            .clone();
        p.model = "fixture".into();
        cfg.model_policies
            .entry(p.id.clone())
            .or_default()
            .discovered
            .insert(
                p.model.clone(),
                json!({"reasoning_levels":["max","medium","xhigh","high"]}),
            );
        let mut req: super::super::chat::ChatStreamReq =
            serde_json::from_value(json!({"prompt":"分析并验证恢复步骤。"})).unwrap();
        let select = |cfg: &HarnessConfig, req: &super::super::chat::ChatStreamReq| {
            choose(cfg, &p, req, true, None, false).unwrap()
        };
        let automatic = select(&cfg, &req);
        assert_eq!(automatic.reasoning_effort, ReasoningEffort::High);
        assert_eq!(automatic.recovery_effort, Some(ReasoningEffort::XHigh));
        for preference in [
            ModelPreference::Manual,
            ModelPreference::Fast,
            ModelPreference::Deep,
        ] {
            req.model_preference = Some(preference);
            assert_eq!(select(&cfg, &req).recovery_effort, None);
        }
        req.model_preference = Some(ModelPreference::Auto);
        req.reasoning_effort = Some(ReasoningEffort::Medium);
        assert_eq!(select(&cfg, &req).recovery_effort, None);
        req.reasoning_effort = None;
        req.model_override = Some(p.model.clone());
        assert_eq!(select(&cfg, &req).recovery_effort, None);
        req.model_override = None;
        cfg.autonomy = json!({"mode":"basic"});
        assert_eq!(select(&cfg, &req).recovery_effort, None);
        cfg.autonomy = Value::Null;
        for metadata in [
            json!({"reasoning_levels":["medium","high"]}),
            json!({"reasoning_levels":["high","max"],"reasoning_fixed_on":true}),
            json!({"context_window":64000}),
            json!({"reasoning_levels":[]}),
        ] {
            cfg.model_policies
                .get_mut(&p.id)
                .unwrap()
                .discovered
                .insert(p.model.clone(), metadata);
            assert_eq!(select(&cfg, &req).recovery_effort, None);
        }
    }

    #[test]
    fn opening_a_project_does_not_make_short_explanations_complex() {
        let mut cfg = HarnessConfig::default();
        let mut p = cfg
            .profiles
            .iter()
            .find(|profile| profile.id == "openai")
            .unwrap()
            .clone();
        p.model = "fixture".into();
        cfg.model_policies
            .entry(p.id.clone())
            .or_default()
            .discovered
            .insert(
                p.model.clone(),
                json!({"reasoning_levels":["off","medium","high"]}),
            );
        let mut req: super::super::chat::ChatStreamReq =
            serde_json::from_value(json!({"prompt":"什么是依赖注入？"})).unwrap();
        let direct = choose(&cfg, &p, &req, true, None, false).unwrap();
        assert_eq!(direct.task_kind, "standard");
        assert_eq!(direct.reasoning_effort, ReasoningEffort::Medium);
        assert_eq!(direct.recovery_effort, Some(ReasoningEffort::High));
        req.prompt = "排查依赖注入失败的原因。".into();
        let fix = choose(&cfg, &p, &req, true, None, false).unwrap();
        assert_eq!(fix.task_kind, "complex");
        assert_eq!(fix.reasoning_effort, ReasoningEffort::High);
    }

    #[test]
    fn candidate_authorization_is_scoped_and_prior_routes_remain_authoritative() {
        let mut cfg = HarnessConfig::default();
        let mut p = cfg
            .profiles
            .iter()
            .find(|profile| profile.id == "openai")
            .unwrap()
            .clone();
        p.model = "base".into();
        let s = cfg.model_policies.entry(p.id.clone()).or_default();
        s.discovered.insert(
            "base".into(),
            json!({"vision":false,"tools":true,"context_window":8000,"reasoning_levels":[]}),
        );
        s.discovered.insert("allowed".into(), json!({"vision":true,"tools":true,"context_window":200000,"reasoning_levels":["off","high"]}));
        s.discovered.insert("discovered-only".into(), json!({"vision":true,"tools":true,"context_window":300000,"reasoning_levels":["off","high","max"]}));
        let mut req: super::super::chat::ChatStreamReq =
            serde_json::from_value(json!({"prompt":"查看这张图片"})).unwrap();
        assert!(choose(&cfg, &p, &req, false, None, true).is_err());
        cfg.model_policies.get_mut(&p.id).unwrap().auto_models = vec!["allowed".into()];
        assert_eq!(
            choose(&cfg, &p, &req, false, None, true).unwrap().model,
            "allowed"
        );
        req.prompt = "文本".repeat(20_000);
        assert_eq!(
            choose(&cfg, &p, &req, false, None, false).unwrap().model,
            "allowed"
        );
        req.prompt = "深入分析".into();
        req.model_preference = Some(ModelPreference::Deep);
        assert_eq!(
            choose(&cfg, &p, &req, false, None, false).unwrap().model,
            "allowed"
        );
        req.model_preference = Some(ModelPreference::Manual);
        assert_eq!(
            choose(&cfg, &p, &req, false, None, false).unwrap().model,
            "base"
        );
        req.model_preference = Some(ModelPreference::Auto);
        let route = &mut cfg.model_policies.get_mut(&p.id).unwrap().routing;
        route.enabled = true;
        route.image = "discovered-only".into();
        assert_eq!(
            choose(&cfg, &p, &req, false, None, true).unwrap().model,
            "discovered-only"
        );
        req.model_override = Some("allowed".into());
        assert_eq!(
            choose(&cfg, &p, &req, false, None, true).unwrap().model,
            "allowed"
        );
        let prior = cfg.clone();
        cfg
            .profiles
            .iter_mut()
            .find(|profile| profile.id == "openai")
            .unwrap()
            .api_key = "synthetic-rotated".into();
        validate(&mut cfg, &prior).unwrap();
        assert!(cfg.model_policies[&p.id].auto_models.is_empty());
        assert_eq!(cfg.model_policies[&p.id].routing.image, "discovered-only");
        let prior = cfg.clone();
        cfg.model_policies
            .get_mut(&p.id)
            .unwrap()
            .auto_models
            .push("allowed".into());
        cfg
            .profiles
            .iter_mut()
            .find(|profile| profile.id == "openai")
            .unwrap()
            .api_base = "http://127.0.0.1:22000/v1".into();
        validate(&mut cfg, &prior).unwrap();
        assert!(cfg.model_policies[&p.id].auto_models.is_empty());
        assert!(!cfg.model_policies[&p.id].routing.enabled);
    }

    #[test]
    fn unknown_and_non_reasoning_models_are_not_given_guessed_effort_levels() {
        let mut cfg = HarnessConfig::default();
        let mut p = cfg
            .profiles
            .iter()
            .find(|profile| profile.id == "openai")
            .unwrap()
            .clone();
        p.model = "opaque-alias".into();
        let s = cfg.model_policies.entry(p.id.clone()).or_default();
        s.discovered
            .insert("opaque-alias".into(), json!({"context_window":32000}));
        s.discovered
            .insert("plain".into(), json!({"reasoning_levels":[]}));
        let mut req: super::super::chat::ChatStreamReq =
            serde_json::from_value(json!({"prompt":"分析", "model_preference":"deep"})).unwrap();
        assert_eq!(
            capabilities(&cfg, &p, &p.model).unwrap().reasoning_levels,
            None
        );
        let selected = choose(&cfg, &p, &req, false, None, false).unwrap();
        assert_eq!(selected.model, p.model);
        assert_eq!(selected.reasoning_effort, ReasoningEffort::Off);
        req.model_override = Some("plain".into());
        assert_eq!(
            choose(&cfg, &p, &req, false, None, false)
                .unwrap()
                .reasoning_effort,
            ReasoningEffort::Off
        );
    }
}

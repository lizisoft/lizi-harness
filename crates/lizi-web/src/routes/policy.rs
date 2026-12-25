//! Per-model hints are scoped to one saved provider. Selection never changes a
//! server address or silently transfers the conversation to a second provider.
use anyhow::{bail, ensure, Result};
use lizi_llm::{model_capabilities, ModelCapabilities};
use lizi_protocol::ReasoningEffort;
use lizi_runtime::AutonomyConfig;
use lizi_store::{HarnessConfig, ModelProfile};
use serde_json::{json, Value};

pub(crate) fn autonomy(cfg: &HarnessConfig) -> AutonomyConfig {
    serde_json::from_value(cfg.autonomy.clone()).unwrap_or_default()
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
    for (id, settings) in &mut cfg.model_policies {
        let p = cfg.profiles.iter().find(|p| p.id == *id).unwrap();
        if let Some(prior) = existing.profiles.iter().find(|profile| profile.id == *id) {
            if prior.provider != p.provider
                || prior.api_base.trim_end_matches('/') != p.api_base.trim_end_matches('/')
            {
                *settings = Default::default();
                continue;
            }
        }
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
    Ok(caps)
}

pub(super) struct Selection {
    pub model: String,
    pub reason: &'static str,
    pub worker: Option<String>,
}

pub(super) fn choose(
    cfg: &HarnessConfig,
    p: &ModelProfile,
    request: &super::chat::ChatStreamReq,
    project: bool,
    previous: Option<&str>,
    history_has_images: bool,
) -> Result<Selection> {
    let routing = cfg
        .model_policies
        .get(&p.id)
        .map(|s| &s.routing)
        .filter(|r| r.enabled && p.provider != "mock");
    let mut choice = Selection {
        model: p.model.clone(),
        reason: "当前模型",
        worker: None,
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
    } else if let Some(r) = routing {
        let size = request.prompt.chars().count()
            + request
                .attachments
                .iter()
                .filter_map(|a| a.content.as_ref())
                .map(|s| s.chars().count())
                .sum::<usize>();
        let has_images = !request.images.is_empty() || history_has_images;
        let route = if request.continue_from.is_some() && previous.is_some() {
            Some((previous.unwrap_or_default(), "延续上次任务"))
        } else if has_images && !r.image.trim().is_empty() {
            Some((r.image.as_str(), "图片输入"))
        } else if size >= r.long_threshold.unwrap_or(8000) && !r.long_context.trim().is_empty() {
            Some((r.long_context.as_str(), "长输入"))
        } else if project && !r.project.trim().is_empty() {
            Some((r.project.as_str(), "项目开发"))
        } else if !project
            && !has_images
            && request.attachments.is_empty()
            && size <= 240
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
    let caps = capabilities(cfg, p, &choice.model)?;
    if (!request.images.is_empty() || history_has_images) && caps.vision == Some(false) {
        bail!("所选模型不支持图片，请指定可接收图片的模型。")
    }
    if !request.parallel_tasks.is_empty() && caps.tools == Some(false) {
        bail!("当前模型未开放工具调用，无法并行开发。")
    }
    Ok(choice)
}

pub(super) fn effort(caps: &ModelCapabilities, requested: ReasoningEffort) -> ReasoningEffort {
    caps.reasoning_levels
        .as_ref()
        .and_then(|levels| lizi_llm::clamp_reasoning_effort(requested, levels))
        .unwrap_or(requested)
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
}

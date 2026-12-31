//! HTTP transport for document tasks. Language understanding and all model
//! calls are owned by lizi-runtime. A request never points at a local path.
use crate::{api_error, state::AppState};
use anyhow::{ensure, Context, Result};
use axum::{
    extract::{DefaultBodyLimit, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD, Engine};
use lizi_llm::ModelApi;
use lizi_protocol::{ExecutionMode, TurnStatus};
use lizi_runtime::{
    revision::{self, RevisionOutcome},
    BudgetConfig, RunControl,
};
use lizi_sandbox::file_digest;
use lizi_tools::office::revision_doc as doc;
use serde::Deserialize;
use serde_json::{json, Value};
use std::{path::PathBuf, time::Duration};
use tokio::sync::Semaphore;
use uuid::Uuid;

const MAX_FILE: usize = 16 * 1024 * 1024;
static REVISION_SLOTS: Semaphore = Semaphore::const_new(2);

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/revision/preview", post(preview))
        .layer(DefaultBodyLimit::max(22 * 1024 * 1024))
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RevisionRequest {
    project_id: String,
    name: String,
    content_base64: String,
    instruction: String,
    #[serde(default)]
    sample: bool,
    #[serde(default)]
    assist: bool,
    #[serde(default)]
    binding: String,
}

struct Prepared {
    bytes: Vec<u8>,
    sample: bool,
    instruction: String,
}
fn prepare(req: RevisionRequest) -> Result<Prepared> {
    let instruction = req.instruction.trim().to_owned();
    ensure!(
        !instruction.is_empty()
            && instruction.chars().count() <= 4000
            && instruction.len() <= 16 * 1024,
        "请填写本次修改要求，最多 4000 个字符。"
    );
    ensure!(
        req.name.len() <= 1024
            && req.name.chars().count() <= 255
            && req.name.trim().len() > 5
            && req.name.to_ascii_lowercase().ends_with(".docx")
            && !req
                .name
                .chars()
                .any(|c| c.is_control() || matches!(c, '/' | '\\' | ':')),
        "请选择普通的 .docx 原稿，不接收文件路径。"
    );
    let bytes = if req.sample {
        ensure!(
            req.content_base64.is_empty(),
            "示例和用户原稿不能同时提交。"
        );
        doc::sample()?
    } else {
        ensure!(
            req.content_base64.len() <= MAX_FILE.div_ceil(3) * 4,
            "请选择不超过 16 MiB 的原稿。"
        );
        STANDARD
            .decode(req.content_base64)
            .context("文件传输不完整，请重新选择。")?
    };
    ensure!(
        !bytes.is_empty() && bytes.len() <= MAX_FILE,
        "原稿为空或大于 16 MiB。"
    );
    let paragraphs =
        doc::inspect(&bytes).context("无法读取原稿，请选择未加密的普通 Word 文档。")?;
    ensure!(
        paragraphs.len() <= 4096 && paragraphs.iter().map(String::len).sum::<usize>() <= 512 * 1024,
        "正文过长，请将原稿拆分为较小的章节再试。"
    );
    ensure!(
        paragraphs.iter().any(|p| !p.trim().is_empty()),
        "未找到可以核对的正文文字。"
    );
    Ok(Prepared {
        bytes,
        sample: req.sample,
        instruction,
    })
}
fn question(reason: &str) -> Value {
    json!({"kind":"question","label":"需要确认","status":"blocked","reason":reason,
        "paragraphs":[],"before":"","after":""})
}

// Traces may contain source text. Use a fresh private root for each invocation,
// and release it on completion, errors, cancellation or an HTTP disconnect.
struct PrivateRun {
    path: PathBuf,
    control: RunControl,
}
impl PrivateRun {
    fn new() -> Result<Self> {
        let path = std::env::temp_dir().join(format!("lizi-doc-{}", Uuid::new_v4().simple()));
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            std::fs::DirBuilder::new().mode(0o700).create(&path)?;
        }
        #[cfg(not(unix))]
        std::fs::create_dir(&path)?;
        Ok(Self {
            path,
            control: RunControl::new(),
        })
    }
}
impl Drop for PrivateRun {
    fn drop(&mut self) {
        self.control.abort();
        // The non-recursive creation above must have succeeded. This path is
        // generated solely by the host and the revision tools have no FS access.
        if self.path.parent() == Some(std::env::temp_dir().as_path())
            && self
                .path
                .file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.starts_with("lizi-doc-"))
            && std::fs::symlink_metadata(&self.path).is_ok_and(|m| m.file_type().is_dir())
        {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }
}

fn report(outcome: RevisionOutcome, hash: String, sample: Option<String>) -> Result<Value> {
    let turn = &outcome.turn;
    let mut items = Vec::new();
    let ready = turn.status == TurnStatus::Verified
        && !turn.budget_stopped
        && !turn.aborted
        && outcome.question.is_none()
        && outcome.checks["ok"] == true
        && outcome.output.is_some();
    let mut report = json!({
        "ready":ready, "assisted":true,"source_sha256":hash, "sample_base64":sample,
        "status":turn.status,"checks":outcome.checks, "usage":turn.total_usage,
        "steps":turn.steps,"events":outcome.events,"question":outcome.question,
        "output_base64":null,"output_sha256":null,"notice":null,
        "limitations":["已核对正文、表格及已登记的修改条件。请复核语义、遗漏及分页显示。"]
    });
    if ready {
        let output = outcome.output.as_deref().context("缺少可核对的副本。")?;
        ensure!(
            output.len() <= MAX_FILE && !output.is_empty(),
            "副本大小不符合要求，请分段处理。"
        );
        let digest = file_digest(output);
        ensure!(digest != report["source_sha256"], "副本与原稿完全相同。");
        let diff = outcome.diff.as_array().context("未能回读修改差异。")?;
        ensure!(!diff.is_empty(), "没有实际改动。");
        let affected: std::collections::BTreeSet<_> = diff
            .iter()
            .chain(outcome.guards.as_array().into_iter().flatten())
            .filter_map(|r| r["id"].as_str())
            .collect();
        let fixed: std::collections::BTreeSet<_> = doc::blocks(output)?
            .into_iter()
            .filter(|block| {
                block["fixed_row_height"] == true
                    && block["id"].as_str().is_some_and(|id| affected.contains(id))
            })
            .filter_map(|block| Some((block["table"].as_u64()?, block["row"].as_u64()?)))
            .collect();
        if !fixed.is_empty() {
            let mut where_ = fixed
                .iter()
                .take(6)
                .map(|(table, row)| format!("表 {table} 第 {row} 行"))
                .collect::<Vec<_>>()
                .join("、");
            if fixed.len() > 6 {
                where_.push_str("等");
            }
            if let Some(limits) = report["limitations"].as_array_mut() {
                limits.push(json!(format!("{where_}采用固定行高。已保留原布局，较长的内容可能显示不全，请在 Word 或 WPS 中复核。")));
            }
        }
        for row in diff {
            items.push(json!({"kind":"change","status":"ready","label":format!("修改 {}",row["id"].as_str().unwrap_or_default()),
                "before":row["before"],"after":row["after"],"paragraphs":[row["paragraph"]],"id":row["id"],
                "reason":"已回读生成的 Word 副本。"}));
        }
        for guard in outcome.guards.as_array().into_iter().flatten() {
            items.push(json!({"kind":"protect","status":"unchanged","label":format!("保留 {}",guard["id"].as_str().unwrap_or_default()),
                "before":guard["quote"],"after":guard["quote"],"paragraphs":[guard["paragraph"]],"id":guard["id"],
                "reason":"已核对原稿保护内容。"}));
        }
        if let Some(text) = outcome.notice {
            items.push(
                json!({"kind":"notice","status":"ready","label":"通知草稿","before":"","after":text,
                "paragraphs":[],"reason":"模型生成的草稿，未发送。"}),
            );
            report["notice"] = json!(text);
        }
        report["summary"] = json!(turn.final_answer);
        report["output_sha256"] = json!(digest);
        report["output_base64"] = json!(STANDARD.encode(output));
    } else {
        let hint = match turn.status {
            TurnStatus::BudgetExhausted => "已达到本次预算或步数限制，暂未交付。",
            TurnStatus::Aborted => "任务已取消，原件不变。",
            TurnStatus::Error => "模型连接或工具调用未完成，未生成可用副本。",
            _ => "本轮尚未通过核对，原稿不变。",
        };
        let reason = outcome
            .question
            .as_deref()
            .or_else(|| report["checks"]["detail"].as_str())
            .unwrap_or(hint);
        items.push(question(reason));
    }
    report["items"] = Value::Array(items);
    Ok(report)
}
async fn preview(State(state): State<AppState>, Json(req): Json<RevisionRequest>) -> Response {
    let mut response = match preview_inner(state, req).await {
        Ok(data) => Json(data).into_response(),
        Err((status, reason)) => api_error(status, reason),
    };
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("no-store"),
    );
    response
}

type Failure = (StatusCode, String);
fn invalid(e: anyhow::Error) -> Failure {
    (
        StatusCode::BAD_REQUEST,
        format!("未生成副本。{e:#}").chars().take(520).collect(),
    )
}
fn interrupted(_: tokio::task::JoinError) -> Failure {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        "本次核对已中断，原件未改动。".into(),
    )
}

async fn preview_inner(state: AppState, req: RevisionRequest) -> Result<Value, Failure> {
    let permit = REVISION_SLOTS.try_acquire().map_err(|_| {
        (
            StatusCode::TOO_MANY_REQUESTS,
            "正在核对其他文件，请稍后再试。".to_string(),
        )
    })?;
    let project = req.project_id.clone();
    if !req.assist {
        return Err((
            StatusCode::PRECONDITION_REQUIRED,
            "自然语言改稿需要当前模型。请先确认本轮修改要求及按需读取的文档内容可交给该模型。"
                .into(),
        ));
    }
    let binding = req.binding.clone();
    let check_scope = || {
        if !state.project_id_matches(Some(&project)) {
            return Err((
                StatusCode::CONFLICT,
                "工作区已切换，请重新选择原稿。".into(),
            ));
        }
        let cfg = state.root_store.load_config();
        if binding.is_empty() || binding != super::policy::binding(&cfg, &cfg.active_profile()) {
            return Err((
                StatusCode::CONFLICT,
                "所选模型或账号已改变，请重新确认。".into(),
            ));
        }
        if cfg.execution_mode == ExecutionMode::Plan
            || state.current_project_workspace().is_some_and(|root| {
                lizi_tools::extensions::selected_preset(&root)
                    .map_or(true, |p| p.is_some_and(|x| x.read_only))
            })
        {
            return Err((
                StatusCode::FORBIDDEN,
                "当前为只读模式，不能生成修订副本。".into(),
            ));
        }
        Ok(cfg)
    };
    // Never hold an interactive project lock while waiting for a remote model.
    {
        let _read = state.project_lease.read().await;
        check_scope()?;
    }
    let (input, _slot) = tokio::task::spawn_blocking(move || prepare(req).map(|v| (v, permit)))
        .await
        .map_err(interrupted)?
        .map_err(invalid)?;
    let cfg = {
        let _read = state.project_lease.read().await;
        check_scope()?
    };
    let profile = cfg.active_profile();
    if profile.provider.eq_ignore_ascii_case("mock") || profile.model.trim().is_empty() {
        return Err((
            StatusCode::PRECONDITION_FAILED,
            "请连接支持工具调用的模型后再改稿。".into(),
        ));
    }
    // Cache only an endpoint capability, never a provider with a previous
    // document's native reasoning history. Credentials stay in the same profile.
    let transport_key = format!("{}:{:?}", binding, cfg.reasoning_effort);
    let originally_chat = ModelApi::for_provider(&profile.provider) == ModelApi::ChatCompletions;
    let mut transport = super::policy::doc_transport(&cfg, &profile)
        .map_err(|_| (StatusCode::BAD_REQUEST, "当前模型配置不可用。".to_string()))?;
    let prefer_native = transport.api == ModelApi::ChatCompletions
        && state.revision_transport.lock().is_ok_and(|cache| {
            cache.as_ref().is_some_and(|(key, created)| {
                key == &transport_key && created.elapsed() < Duration::from_secs(900)
            })
        });
    if prefer_native {
        transport.api = ModelApi::Responses;
        transport.reason = "negotiated_cache";
    }
    let mut selected = profile.clone();
    if originally_chat && transport.api == ModelApi::Responses {
        selected.provider = "openai_responses".to_owned();
    }
    // A deterministic choice of official native transport must never downgrade
    // to the known conflicting Chat format. Explicit native settings and cached
    // compatibility on other endpoints retain their original fallback policy.
    let mut provider_cfg = std::borrow::Cow::Borrowed(&cfg);
    if transport.reason == "official_tool_reasoning"
        && cfg
            .model_policies
            .get(&profile.id)
            .is_some_and(|p| p.chat_fallback)
    {
        provider_cfg
            .to_mut()
            .model_policies
            .get_mut(&profile.id)
            .expect("known model policy")
            .chat_fallback = false;
    }
    let provider = super::config::configured_provider(&provider_cfg, &selected, None)
        .map_err(|_| (StatusCode::BAD_REQUEST, "当前模型配置不可用。".to_string()))?;
    let caps = provider.capabilities();
    if caps.tools == Some(false) {
        return Err((
            StatusCode::PRECONDITION_FAILED,
            "当前模型未开放文档工具调用。".into(),
        ));
    }
    let budget = BudgetConfig {
        max_steps: cfg.max_steps.max(1),
        max_cost_usd: cfg.max_cost_usd,
        max_context_tokens: caps.prompt_budget(BudgetConfig::default().max_context_tokens),
        max_inline_tool_bytes: 64 * 1024,
    };
    // Cached compatibility retains its earlier effort calculation. The cold
    // path applies exactly the pure selection also exposed to isolated tests.
    let effort = if prefer_native {
        super::policy::effort(&caps, cfg.reasoning_effort)
    } else {
        transport.effort
    };
    let scratch = PrivateRun::new().map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "无法建立临时改稿空间。".to_string(),
        )
    })?;
    let hash = file_digest(&input.bytes);
    let sample = input.sample.then(|| STANDARD.encode(&input.bytes));
    let task = revision::run(
        scratch.path.clone(),
        provider.clone(),
        budget,
        effort,
        scratch.control.clone(),
        input.bytes,
        input.instruction,
    );
    tokio::pin!(task);
    let mut watch = tokio::time::interval(Duration::from_secs(2));
    watch.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let outcome = loop {
        tokio::select! {
            done=&mut task => break done.map_err(|_|(StatusCode::UNPROCESSABLE_ENTITY,"文档工具无法安全完成本次任务，请确认模型连接及文档结构。".to_string()))?,
            _=watch.tick()=> {
                let _read=state.project_lease.read().await;
                check_scope()?;
            }
        }
    };
    let negotiated_api = provider.negotiated_api();
    let native = negotiated_api == ModelApi::Responses;
    let worked = matches!(
        outcome.turn.status,
        TurnStatus::Verified | TurnStatus::Partial
    ) && outcome.turn.steps > 0;
    let mut data = tokio::task::spawn_blocking(move || report(outcome, hash, sample))
        .await
        .map_err(interrupted)?
        .map_err(invalid)?;
    let _read = state.project_lease.read().await;
    check_scope()?;
    if let Ok(mut cache) = state.revision_transport.lock() {
        if transport.api == ModelApi::ChatCompletions && native && worked {
            *cache = Some((transport_key.clone(), std::time::Instant::now()));
        } else if prefer_native
            && !worked
            && cache.as_ref().is_some_and(|(key, _)| key == &transport_key)
        {
            *cache = None;
        }
    }
    data["protocol"] = json!({
        "responses":native,"reused":prefer_native,
        "selected_api":transport.api,"negotiated_api":negotiated_api,
        "reason":transport.reason,"effort":effort
    });
    Ok(data)
}

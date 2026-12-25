//! Explicit, local document operations. Preview and commit share the exact tool
//! implementation used by chat. Model credentials are unnecessary on this path.
use crate::api_error;
use crate::state::AppState;
use anyhow::{bail, ensure, Context, Result};
use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use lizi_protocol::{
    new_id, EventKind, ExecutionMode, SandboxMode, SessionMeta, ToolCall, TraceEvent, TurnStatus,
};
use lizi_sandbox::{build_sandbox, CheckpointManager, SandboxPolicy};
use lizi_store::EventStore;
use lizi_tools::{FileVersionTracker, ToolContext, ToolRegistry};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/office/read", post(read))
        .route("/api/office/preview", post(preview))
        .route("/api/office/commit", post(commit))
}

struct Candidate {
    instance: String,
    project: String,
    root: PathBuf,
    created: Instant,
    call: ToolCall,
}
type Entries = HashMap<String, Candidate>;
fn pending() -> &'static Mutex<Entries> {
    static CACHE: OnceLock<Mutex<Entries>> = OnceLock::new();
    CACHE.get_or_init(Default::default)
}
const EXPIRY: Duration = Duration::from_secs(300);

fn active(state: &AppState, project: &str, writable: bool) -> Result<PathBuf> {
    let root = state
        .current_project_workspace()
        .context("请先打开项目。")?;
    let cfg = state.root_store.load_config();
    ensure!(
        cfg.active_project_id.as_deref() == Some(project)
            && cfg.projects.iter().any(|p| p.id == project
                && Path::new(&p.path).canonicalize().ok().as_ref() == Some(&root)),
        "活动项目已切换，请重新打开文档面板。"
    );
    if writable {
        ensure!(
            cfg.execution_mode != ExecutionMode::Plan
                && !lizi_tools::extensions::selected_preset(&root)?.is_some_and(|p| p.read_only),
            "当前项目为只读，请先退出只读模式或只读角色。"
        );
    }
    Ok(root)
}

fn context(root: &Path, sid: &str) -> Result<ToolContext> {
    let store = EventStore::default_in_workspace(root)?;
    Ok(ToolContext {
        session_id: sid.into(),
        execution_mode: ExecutionMode::Ask,
        approved_calls: HashSet::new(),
        checkpoints: CheckpointManager::new(store.checkpoints_dir(sid)),
        sandbox: build_sandbox(
            SandboxMode::OsNative,
            SandboxPolicy::default_for_workspace(root)?,
        ),
        versions: FileVersionTracker::default(),
        store,
        max_inline_bytes: 512 * 1024,
        on_checkpoint: None,
        exec_review: None,
    })
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct DirectRead {
    project_id: String,
    path: String,
}

async fn read(State(state): State<AppState>, Json(req): Json<DirectRead>) -> Response {
    let _lease = state.project_lease.read().await;
    let root = match active(&state, &req.project_id, false) {
        Ok(p) => p,
        Err(e) => return api_error(StatusCode::CONFLICT, e.to_string()),
    };
    match tokio::task::spawn_blocking(move || {
        lizi_tools::office::read_document(
            &json!({"path":req.path}),
            &SandboxPolicy::default_for_workspace(root)?,
        )
    })
    .await
    {
        Ok(Ok(value)) => Json(value).into_response(),
        Ok(Err(e)) => api_error(StatusCode::BAD_REQUEST, format!("无法读取文档。{e:#}")),
        Err(_) => api_error(StatusCode::INTERNAL_SERVER_ERROR, "文档解析未完成。"),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Proposal {
    project_id: String,
    operation: String,
    arguments: Value,
}

async fn preview(State(state): State<AppState>, Json(req): Json<Proposal>) -> Response {
    let _lease = state.project_lease.read().await;
    let root = match active(&state, &req.project_id, true) {
        Ok(p) => p,
        Err(e) => return api_error(StatusCode::CONFLICT, e.to_string()),
    };
    let instance = state.instance_id.clone();
    let result = tokio::task::spawn_blocking(move || -> Result<Value> {
        ensure!(
            matches!(
                req.operation.as_str(),
                "office_create" | "office_edit" | "office_compose"
            ),
            "不支持的文档操作。"
        );
        ensure!(
            req.arguments.is_object() && req.arguments.to_string().len() <= 512 * 1024,
            "请将单次文档输入限制在 512 KiB 以内。"
        );
        let mut args = req.arguments;
        let obj = args.as_object_mut().unwrap();
        ensure!(
            !obj.keys().any(|k| k.starts_with("expected_")),
            "请勿提供内部版本字段。"
        );
        obj.insert("overwrite".into(), json!(false));
        let ctx = context(&root, &new_id("draft"))?;
        let mut display = lizi_tools::office::prepare_office_preview(&req.operation, &args, &ctx)?;
        for (binding, key) in [
            ("expected_sha256", "before_sha256"),
            ("expected_after_sha256", "after_sha256"),
            ("expected_resolved_path", "resolved_path"),
            ("expected_source_versions", "source_versions"),
        ] {
            args[binding] = display[key].clone();
        }
        let call = ToolCall {
            id: new_id("action"),
            name: req.operation,
            arguments: args,
        };
        let id = new_id("review");
        {
            let mut cache = pending()
                .lock()
                .map_err(|_| anyhow::anyhow!("预览暂不可用。"))?;
            cache.retain(|_, c| c.created.elapsed() < EXPIRY);
            while cache.len() >= 24 {
                let Some(old) = cache
                    .iter()
                    .min_by_key(|(_, c)| c.created)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                cache.remove(&old);
            }
            cache.insert(
                id.clone(),
                Candidate {
                    instance,
                    project: req.project_id,
                    root,
                    created: Instant::now(),
                    call,
                },
            );
        }
        if let Some(map) = display.as_object_mut() {
            map.remove("resolved_path");
            map.remove("source_versions");
        }
        Ok(json!({"review_id":id,"preview":display}))
    })
    .await;
    match result {
        Ok(Ok(data)) => Json(data).into_response(),
        Ok(Err(e)) => api_error(StatusCode::BAD_REQUEST, format!("无法生成预览。{e:#}")),
        Err(_) => api_error(StatusCode::INTERNAL_SERVER_ERROR, "文档预览失败。"),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Confirmation {
    project_id: String,
    review_id: String,
    confirm: bool,
}

async fn commit(State(state): State<AppState>, Json(req): Json<Confirmation>) -> Response {
    let lease = state.project_lease.clone().read_owned().await;
    let Some(candidate) = pending()
        .lock()
        .ok()
        .and_then(|mut cache| cache.remove(&req.review_id))
    else {
        return api_error(
            StatusCode::CONFLICT,
            "此预览已失效或已处理，请先核对输出文件。",
        );
    };
    if !req.confirm {
        return Json(json!({"cancelled":true})).into_response();
    }
    let same = active(&state, &req.project_id, true).is_ok_and(|r| r == candidate.root)
        && candidate.instance == state.instance_id
        && candidate.project == req.project_id;
    if !same || candidate.created.elapsed() >= EXPIRY {
        return api_error(StatusCode::CONFLICT, "项目、权限或预览已变化，请重新预览。");
    }
    // Finish the receipt even if the browser closes during the disk operation.
    let handle = tokio::runtime::Handle::current();
    let res = tokio::task::spawn_blocking(move || {
        let _lease = lease;
        handle.block_on(save(candidate))
    })
    .await;
    match res {
        Ok(Ok(data)) => Json(data).into_response(),
        Ok(Err(e)) => api_error(StatusCode::CONFLICT, format!("{e:#}")),
        Err(_) => api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            "请先核对文件和记录，避免重复写入。",
        ),
    }
}

async fn save(candidate: Candidate) -> Result<Value> {
    let sid = new_id("ses");
    let mut ctx = context(&candidate.root, &sid)?;
    let _workspace_lock = ctx.store.try_writer()?;
    let path = candidate.call.arguments["path"]
        .as_str()
        .context("缺少输出路径。")?
        .to_owned();
    let title = format!("办公文档  {path}");
    ctx.store.save_meta(
        &sid,
        &SessionMeta {
            title: title.clone(),
            ..Default::default()
        },
    )?;
    let _writer = ctx.store.try_turn_writer(&sid)?;
    let store = ctx.store.clone();
    let mut parent = None;
    let mut emit = |kind| -> Result<()> {
        let event = TraceEvent::new(&sid, parent.clone(), kind);
        store.append(&event)?;
        parent = Some(event.event_id);
        Ok(())
    };
    emit(EventKind::SessionStarted {
        provider: "local".into(),
        model: "office".into(),
        workspace: candidate.root.to_string_lossy().into_owned(),
        forked_from: None,
    })?;
    emit(EventKind::UserMessage {
        content: title,
        attachments: vec![],
    })?;
    emit(EventKind::TurnPolicy {
        mode: ExecutionMode::Ask,
    })?;
    let receipt = Arc::new(Mutex::new(None));
    let out = receipt.clone();
    ctx.on_checkpoint = Some(Arc::new(move |checkpoint, path, _| {
        if let Ok(mut slot) = out.lock() {
            *slot = Some((checkpoint, path));
        }
    }));
    ctx.approved_calls.insert(candidate.call.id.clone());
    let mut registry = ToolRegistry::new();
    lizi_tools::office::register(&mut registry);
    let result = registry.dispatch(&candidate.call, &ctx).await;
    let snapshot = receipt.lock().ok().and_then(|mut slot| slot.take());
    let ok = result.ok && snapshot.is_some();
    if let Some((checkpoint_id, path)) = snapshot {
        emit(EventKind::CheckpointCreated {
            checkpoint_id,
            path,
            reason: "文档写入前".into(),
        })
        .context("文件已写入，但记录保存失败。请勿重复写入。")?;
    }
    let answer = if ok {
        format!("已写入 {path}。源文件保留，撤销请打开历史恢复。")
    } else if !result.ok {
        format!("写入被阻止。{}", result.content)
    } else {
        "未收到文件回执，请先核对实际文件。".into()
    };
    emit(EventKind::TurnCompleted {
        status: if ok {
            TurnStatus::Unverified
        } else {
            TurnStatus::Error
        },
        verification_failure: None,
        steps: 1,
        final_answer: answer.clone(),
        total_usage: Default::default(),
    })?;
    if !ok {
        bail!("{answer}");
    }
    Ok(
        json!({"ok":true,"path":path,"session_id":sid,"sha256":candidate.call.arguments["expected_after_sha256"],"message":answer}),
    )
}

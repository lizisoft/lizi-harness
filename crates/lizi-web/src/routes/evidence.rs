//! Browser checks and proposed worker merges are scoped to the active project.
//! Never serve an arbitrary file or an arbitrary session from a URL.
use crate::{api_error, state::AppState};
use anyhow::{anyhow, bail, Context, Result};
use axum::{
    extract::{Path, State},
    http::{header, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use lizi_protocol::{new_id, EventKind, SessionKind, SessionMeta, TraceEvent};
use lizi_sandbox::SandboxPolicy;
use lizi_store::EventStore;
use lizi_tools::browser::{self, BrowserAction, BrowserRequest};
use serde::Deserialize;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Semaphore;

#[derive(Deserialize)]
pub(super) struct ManualCheck {
    session_id: Option<String>,
    request: BrowserRequest,
    #[serde(default)]
    confirmed_preview: bool,
    #[serde(default)]
    project_id: Option<String>,
}

pub(super) fn automatic_request(value: &Value) -> Result<BrowserRequest> {
    let request: BrowserRequest =
        serde_json::from_value(value.clone()).context("不能解析浏览器验收步骤")?;
    browser::validate_request(&request)?;
    if request.url.is_some() || request.path.as_deref().is_none_or(|p| p.trim().is_empty()) {
        bail!("自动检查只允许当前项目中的 HTML 文件。");
    }
    if !request.steps.iter().any(|s| {
        matches!(
            s.action,
            BrowserAction::AssertText | BrowserAction::AssertVisible
        )
    }) {
        bail!("自动检查至少需要一项文字或可见性断言。");
    }
    let path = std::path::Path::new(request.path.as_deref().unwrap());
    if path.is_absolute()
        || path.components().any(|c| {
            !matches!(
                c,
                std::path::Component::Normal(_) | std::path::Component::CurDir
            )
        })
        || !path
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|s| s.eq_ignore_ascii_case("html") || s.eq_ignore_ascii_case("htm"))
    {
        bail!("请选择项目内的 HTML 文件，例如 index.html。");
    }
    Ok(request)
}

fn project(state: &AppState) -> Result<(PathBuf, EventStore)> {
    let root = state
        .current_project_workspace()
        .context("请先打开项目文件夹。")?;
    let store = EventStore::default_in_workspace(&root)?;
    Ok((root, store))
}

async fn manual(state: &AppState, req: ManualCheck) -> Result<Value> {
    let _scope = state.project_lease.read().await;
    static SLOTS: std::sync::OnceLock<Arc<Semaphore>> = std::sync::OnceLock::new();
    let _permit = SLOTS
        .get_or_init(|| Arc::new(Semaphore::new(2)))
        .clone()
        .try_acquire_owned()
        .context("已有其他浏览器任务运行，请稍后再试。")?;
    let (root, store) = project(state)?;
    if let Some(id) = req.project_id.as_deref() {
        let cfg = state.root_store.load_config();
        if cfg.active_project_id.as_deref() != Some(id)
            || !cfg.projects.iter().any(|p| {
                p.id == id && PathBuf::from(&p.path).canonicalize().ok().as_ref() == Some(&root)
            })
        {
            bail!("活动项目已变化，请重新打开验收面板。")
        }
    }
    if req.request.url.is_some() && !req.confirmed_preview {
        bail!("本地预览服务需要逐次确认。");
    }
    browser::validate_request(&req.request)?;
    let policy = SandboxPolicy::default_for_workspace(&root)?;
    let (sid, parent) = if let Some(id) = req.session_id.filter(|s| !s.is_empty()) {
        let events = store.load_events(&id)?;
        if store
            .load_meta(&id)
            .is_none_or(|m| m.kind != SessionKind::Chat)
            || state
                .active_runs
                .lock()
                .map_err(|_| anyhow!("会话忙"))?
                .contains_key(&id)
        {
            bail!("请选择已停止的项目会话。")
        }
        (id, events.last().map(|e| e.event_id.clone()))
    } else {
        let id = new_id("ses");
        let filename = req
            .request
            .path
            .as_deref()
            .unwrap_or("本地预览")
            .chars()
            .take(54)
            .collect::<String>();
        store.save_meta(
            &id,
            &SessionMeta {
                title: format!("页面验收  {filename}"),
                ..Default::default()
            },
        )?;
        let start = TraceEvent::new(
            &id,
            None,
            EventKind::SessionStarted {
                provider: "local".into(),
                model: "browser".into(),
                workspace: root.to_string_lossy().into_owned(),
                forked_from: None,
            },
        );
        store.append(&start)?;
        (id, Some(start.event_id))
    };
    let _lease = store.try_turn_writer(&sid)?;
    if store.load_events(&sid)?.last().map(|e| &e.event_id) != parent.as_ref() {
        bail!("会话记录已变化，请刷新。");
    }
    let report = browser::run_browser(&policy, &store, &sid, req.request).await?;
    let ev = TraceEvent::new(
        &sid,
        parent,
        EventKind::BrowserChecked {
            report: serde_json::to_value(&report)?,
            automatic: false,
        },
    );
    store.append(&ev)?;
    Ok(json!({"session_id":sid,"report":report}))
}

// Offer only fixed checks and names of regular HTML files in the active root.
// Do not read project scripts or infer permission to run a command from them.
pub(super) async fn check_suggestions(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let _lease = state.project_lease.read().await;
    if state.root_store.load_config().active_project_id.as_ref() != Some(&id) {
        return api_error(StatusCode::CONFLICT, "当前项目已变化，请重新打开面板。");
    }
    let Some(root) = state.current_project_workspace() else {
        return api_error(StatusCode::BAD_REQUEST, "请先打开项目。");
    };
    let result = tokio::task::spawn_blocking(move || -> Result<Value> {
        let mut pages = Vec::new();
        let mut commands = Vec::new();
        for entry in std::fs::read_dir(root)?.take(2000).flatten() {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if name.starts_with('.')
                || name.contains(['%', ':', '\\'])
                || name.chars().any(char::is_control)
            {
                continue;
            }
            let Ok(meta) = std::fs::symlink_metadata(entry.path()) else {
                continue;
            };
            if !meta.is_file()
                || !matches!(lizi_sandbox::has_multiple_links(&entry.path()), Ok(false))
            {
                continue;
            }
            #[cfg(windows)]
            {
                use std::os::windows::fs::MetadataExt;
                if meta.file_attributes() & 0x402 != 0 {
                    continue;
                }
            }
            let lower = name.to_ascii_lowercase();
            if lower.ends_with(".html") || lower.ends_with(".htm") {
                pages.push(name);
            } else {
                match name.as_str() {
                    "Cargo.toml" => commands.push("cargo test --workspace"),
                    "package.json" => commands.push("npm test"),
                    "go.mod" => commands.push("go test ./..."),
                    "pyproject.toml" | "pytest.ini" => commands.push("python -m pytest"),
                    _ => {}
                }
            }
        }
        pages.sort_by_key(|name| {
            (
                !name.eq_ignore_ascii_case("index.html"),
                name.to_lowercase(),
            )
        });
        pages.truncate(20);
        commands.sort_unstable();
        commands.dedup();
        Ok(json!({"project_id":id,"pages":pages,"commands":commands}))
    })
    .await;
    match result {
        Ok(Ok(data)) => Json(data).into_response(),
        _ => api_error(StatusCode::BAD_REQUEST, "无法读取当前项目的可选检查。"),
    }
}

pub(super) async fn run_check(
    State(state): State<AppState>,
    Json(req): Json<ManualCheck>,
) -> Response {
    match manual(&state, req).await {
        Ok(data) => Json(data).into_response(),
        Err(e) => api_error(StatusCode::BAD_REQUEST, format!("{e:#}")),
    }
}

pub(super) async fn screenshot(
    State(state): State<AppState>,
    Path((id, shot)): Path<(String, String)>,
) -> Response {
    let result = (|| -> Result<Vec<u8>> {
        let (_, store) = project(&state)?;
        browser::screenshot_path(&store, &id, &shot)?;
        let events = store.load_events(&id)?;
        let referenced = events.iter().any(|e| match &e.kind {
            EventKind::BrowserChecked { report, .. } => {
                report["screenshot_id"].as_str() == Some(&shot)
                    || report["steps"].as_array().is_some_and(|steps| {
                        steps
                            .iter()
                            .any(|s| s["screenshot_id"].as_str() == Some(&shot))
                    })
            }
            _ => false,
        });
        if !referenced {
            bail!("截图不在当前会话中。");
        }
        let path = lizi_tools::session_resource_path(
            &store,
            &id,
            "browser-evidence",
            &format!("{shot}.png"),
        )?;
        if path.metadata()?.len() > 32 * 1024 * 1024 {
            bail!("截图体积超过限制。");
        }
        let bytes = std::fs::read(path)?;
        if !bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
            bail!("不是有效截图。");
        }
        Ok(bytes)
    })();
    match result {
        Ok(bytes) => (
            [
                (header::CONTENT_TYPE, "image/png"),
                (header::CACHE_CONTROL, "private, no-store"),
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff"),
            ],
            bytes,
        )
            .into_response(),
        Err(_) => api_error(StatusCode::NOT_FOUND, "找不到这份页面截图。"),
    }
}

pub(super) async fn merge_preview(
    State(state): State<AppState>,
    Path((id, artifact)): Path<(String, String)>,
) -> Response {
    let result = (|| -> Result<String> {
        let (_, store) = project(&state)?;
        if !store.load_events(&id)?.iter().any(|e|matches!(&e.kind,EventKind::WorkerMergePreview{artifact_id,..} if artifact_id==&artifact)) {
            bail!("没有对应的合并建议。")
        }
        let path = lizi_tools::session_artifact_path(&store, &id, &artifact)?;
        if path.metadata()?.len() > 64 * 1024 * 1024 {
            bail!("建议体积过大，请在项目内查看。")
        }
        Ok(std::fs::read_to_string(path)?)
    })();
    match result {
        Ok(content) => Json(json!({"content":content})).into_response(),
        Err(_) => api_error(StatusCode::NOT_FOUND, "找不到这份合并建议。"),
    }
}

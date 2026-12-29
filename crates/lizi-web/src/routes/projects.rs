use crate::{
    api_error, folder_picker,
    state::{clean_display_path, same_workspace, AppState},
};
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use lizi_protocol::new_id;
use lizi_sandbox::SandboxPolicy;
use lizi_store::{EventStore, HarnessConfig, ProjectEntry};
use lizi_tools::project_git_review;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::PathBuf;

#[derive(Deserialize)]
pub(super) struct AddProjectReq {
    name: Option<String>,
    path: String,
}

#[derive(Deserialize)]
pub(super) struct SelectProjectReq {
    /// Pass `null` or empty string to exit project mode and return to General Chat.
    #[serde(default)]
    project_id: Option<String>,
}

#[derive(Serialize)]
struct GitFileChange {
    status: String,
    path: String,
}

fn infer_project_name(path: &std::path::Path) -> String {
    path.file_name()
        .and_then(|n| n.to_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("workspace")
        .to_string()
}

fn compact_session_items(sessions: Vec<lizi_protocol::SessionSummary>) -> Vec<Value> {
    sessions
        .into_iter()
        .filter(|s| !s.archived)
        .map(|s| {
            json!({
                "session_id": s.session_id,
                "title": s.title,
                "pinned": s.pinned,
                "updated_at": s.updated_at,
            })
        })
        .collect()
}

async fn build_projects_payload(state: &AppState, cfg: &HarnessConfig) -> (Value, Value) {
    let state_bg = state.clone();
    let projects_cfg = cfg.projects.clone();
    tokio::task::spawn_blocking(move || {
        let general_raw = state_bg.root_store.list_sessions().unwrap_or_default();
        let general_sessions =
            compact_session_items(state_bg.filter_sessions_for_scope(None, general_raw));

        let projects: Vec<Value> = projects_cfg
            .into_iter()
            .map(|p| {
                let pb = PathBuf::from(&p.path);
                let display_path = clean_display_path(&pb);
                let (sessions, total_sessions) = if pb.is_dir() {
                    EventStore::default_in_workspace(&pb)
                        .and_then(|s| s.list_sessions())
                        .map(|list| {
                            let scoped = state_bg.filter_sessions_for_scope(Some(&pb), list);
                            let total = scoped.len();
                            (compact_session_items(scoped), total)
                        })
                        .unwrap_or_else(|_| (Vec::new(), 0))
                } else {
                    (Vec::new(), 0)
                };
                json!({
                    "id": p.id,
                    "name": p.name,
                    "path": p.path,
                    "display_path": display_path,
                    "sessions": sessions,
                    "total_sessions": total_sessions,
                })
            })
            .collect();

        (Value::Array(projects), Value::Array(general_sessions))
    })
    .await
    .unwrap_or_else(|_| (Value::Array(Vec::new()), Value::Array(Vec::new())))
}

pub(super) async fn list_projects(State(state): State<AppState>) -> Json<Value> {
    let _scope = state.project_lease.read().await;
    let cfg = state.root_store.load_config();
    let has_project = state.current_project_workspace().is_some();
    let (projects, general_sessions) = build_projects_payload(&state, &cfg).await;
    Json(json!({
        "has_project": has_project,
        "active_workspace": state.current_workspace_display(),
        "active_project_id": cfg.active_project_id,
        "projects": projects,
        "general_sessions": general_sessions,
    }))
}

async fn register_project_dir(
    state: &AppState,
    raw_path: &str,
    custom_name: Option<&str>,
) -> std::result::Result<(ProjectEntry, HarnessConfig), (StatusCode, String)> {
    let _scope = state.change_scope().await.map_err(|_| {
        (
            StatusCode::CONFLICT,
            "请等待任务结束后再切换项目。".to_owned(),
        )
    })?;
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "请输入本地项目文件夹路径".into()));
    }

    let candidate = PathBuf::from(trimmed);
    if !candidate.exists() || !candidate.is_dir() {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("目录不存在或不是文件夹: {}", trimmed),
        ));
    }

    let canon = candidate.canonicalize().unwrap_or(candidate);
    if let Err(e) = EventStore::default_in_workspace(&canon) {
        return Err((
            StatusCode::BAD_REQUEST,
            format!("无法初始化项目工作区: {}", e),
        ));
    }

    let norm_path = canon.to_string_lossy().to_string();
    let custom_name = custom_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mut cfg = state.root_store.load_config();
    let project = if let Some(existing) = cfg
        .projects
        .iter_mut()
        .find(|p| same_workspace(std::path::Path::new(&p.path), &canon))
    {
        if let Some(name) = custom_name {
            existing.name = name;
        }
        existing.path = norm_path;
        existing.clone()
    } else {
        let entry = ProjectEntry {
            id: new_id("prj"),
            name: custom_name.unwrap_or_else(|| infer_project_name(&canon)),
            path: norm_path,
        };
        cfg.projects.push(entry.clone());
        entry
    };

    cfg.active_project_id = Some(project.id.clone());
    if let Err(e) = state.root_store.save_config(&cfg) {
        return Err((StatusCode::INTERNAL_SERVER_ERROR, e.to_string()));
    }

    state.clear_project_trust();
    if let Ok(mut guard) = state.active_workspace.write() {
        *guard = Some(canon);
    }

    Ok((project, cfg))
}

pub(super) async fn add_project(
    State(state): State<AppState>,
    Json(req): Json<AddProjectReq>,
) -> Response {
    match register_project_dir(&state, &req.path, req.name.as_deref()).await {
        Ok((project, cfg)) => {
            let (projects, general_sessions) = build_projects_payload(&state, &cfg).await;
            Json(json!({
                "ok": true,
                "has_project": true,
                "project": project,
                "active_workspace": clean_display_path(std::path::Path::new(&project.path)),
                "active_project_id": cfg.active_project_id,
                "projects": projects,
                "general_sessions": general_sessions,
            }))
            .into_response()
        }
        Err((status, msg)) => api_error(status, msg),
    }
}

pub(super) async fn pick_project_folder(State(state): State<AppState>) -> Response {
    let initial_dir = state
        .current_project_workspace()
        .and_then(|p| p.parent().map(|pp| pp.to_path_buf()))
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .or_else(|| std::env::var_os("HOME"))
                .map(PathBuf::from)
        });

    let picked =
        tokio::task::spawn_blocking(move || folder_picker::pick_folder(initial_dir.as_deref()))
            .await;

    match picked {
        Ok(Ok(Some(dir))) => {
            let path_str = dir.to_string_lossy().to_string();
            match register_project_dir(&state, &path_str, None).await {
                Ok((project, cfg)) => {
                    let (projects, general_sessions) = build_projects_payload(&state, &cfg).await;
                    Json(json!({
                        "ok": true,
                        "cancelled": false,
                        "has_project": true,
                        "project": project,
                        "active_workspace": clean_display_path(std::path::Path::new(&project.path)),
                        "active_project_id": cfg.active_project_id,
                        "projects": projects,
                        "general_sessions": general_sessions,
                    }))
                    .into_response()
                }
                Err((status, msg)) => api_error(status, msg),
            }
        }
        Ok(Ok(None)) => Json(json!({
            "ok": true,
            "cancelled": true,
        }))
        .into_response(),
        Ok(Err(e)) => (
            StatusCode::NOT_IMPLEMENTED,
            Json(json!({
                "error": e.to_string(),
                "fallback": true,
            })),
        )
            .into_response(),
        Err(e) => api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string()),
    }
}

pub(super) async fn select_project(
    State(state): State<AppState>,
    Json(req): Json<SelectProjectReq>,
) -> Response {
    let scope = match state.change_scope().await {
        Ok(scope) => scope,
        Err(_) => {
            return api_error(StatusCode::CONFLICT, "请先完成或停止当前任务，再切换项目。");
        }
    };
    let mut cfg = state.root_store.load_config();
    let target_id = req
        .project_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    // Deselect project -> return to clean General Chat (no-project) mode
    let Some(pid) = target_id else {
        cfg.active_project_id = None;
        if let Err(e) = state.root_store.save_config(&cfg) {
            return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
        }
        state.clear_project_trust();
        if let Ok(mut guard) = state.active_workspace.write() {
            *guard = None;
        }
        drop(scope);
        let (projects, general_sessions) = build_projects_payload(&state, &cfg).await;
        return Json(json!({
            "ok": true,
            "has_project": false,
            "project": Value::Null,
            "active_workspace": "",
            "active_project_id": Value::Null,
            "projects": projects,
            "general_sessions": general_sessions,
        }))
        .into_response();
    };

    let Some(project) = cfg.projects.iter().find(|p| p.id == pid).cloned() else {
        return api_error(StatusCode::NOT_FOUND, "未找到指定项目");
    };

    let candidate = PathBuf::from(&project.path);
    if !candidate.exists() || !candidate.is_dir() {
        return api_error(
            StatusCode::BAD_REQUEST,
            format!("项目目录已不存在: {}", project.path),
        );
    }

    let canon = candidate.canonicalize().unwrap_or(candidate);
    if let Err(e) = EventStore::default_in_workspace(&canon) {
        return api_error(
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("无法打开项目工作区: {}", e),
        );
    }

    cfg.active_project_id = Some(project.id.clone());
    if let Err(e) = state.root_store.save_config(&cfg) {
        return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }

    let active_workspace = clean_display_path(&canon);
    state.clear_project_trust();
    if let Ok(mut guard) = state.active_workspace.write() {
        *guard = Some(canon);
    }
    drop(scope);
    let (projects, general_sessions) = build_projects_payload(&state, &cfg).await;

    Json(json!({
        "ok": true,
        "has_project": true,
        "project": project,
        "active_workspace": active_workspace,
        "active_project_id": cfg.active_project_id,
        "projects": projects,
        "general_sessions": general_sessions,
    }))
    .into_response()
}

pub(super) async fn delete_project(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let scope = match state.change_scope().await {
        Ok(scope) => scope,
        Err(_) => {
            return api_error(StatusCode::CONFLICT, "请先完成或停止当前任务，再移除项目。");
        }
    };
    let mut cfg = state.root_store.load_config();
    let before = cfg.projects.len();
    cfg.projects.retain(|p| p.id != id);
    if cfg.projects.len() == before {
        return api_error(StatusCode::NOT_FOUND, "未找到指定项目");
    }

    cfg.browser_checks.remove(&id);
    let removed_active = cfg.active_project_id.as_deref() == Some(id.as_str());
    if removed_active {
        cfg.active_project_id = None;
    }

    if let Err(e) = state.root_store.save_config(&cfg) {
        return api_error(StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    }
    if removed_active {
        state.clear_project_trust();
        if let Ok(mut guard) = state.active_workspace.write() {
            *guard = None;
        }
    }
    let has_project = state.current_project_workspace().is_some();
    let active_workspace = state.current_workspace_display();
    drop(scope);
    let (projects, general_sessions) = build_projects_payload(&state, &cfg).await;

    Json(json!({
        "ok": true,
        "has_project": has_project,
        "active_workspace": active_workspace,
        "active_project_id": cfg.active_project_id,
        "projects": projects,
        "general_sessions": general_sessions,
    }))
    .into_response()
}

pub(super) async fn get_git_diff(State(state): State<AppState>) -> Json<Value> {
    let Some(workspace) = state.current_project_workspace() else {
        return Json(json!({
            "is_git_repo": false,
            "files": [],
            "diff": "",
        }));
    };
    let review = async {
        let policy = SandboxPolicy::default_for_workspace(&workspace)?;
        let (status, mut diff) = project_git_review(&policy, false).await?;
        if diff.trim().is_empty() && !status.trim().is_empty() {
            if let Ok((_, staged)) = project_git_review(&policy, true).await {
                diff = staged;
            }
        }
        anyhow::Ok((status, diff))
    }
    .await;

    let Ok((status_text, mut diff_text)) = review else {
        return Json(json!({
            "is_git_repo": false,
            "files": [],
            "diff": "",
        }));
    };

    let mut files = Vec::new();
    for line in status_text.lines() {
        if let (Some(st_raw), Some(path_raw)) = (line.get(..2), line.get(3..)) {
            let path = path_raw.trim().to_string();
            if !path.is_empty() {
                let st = st_raw.trim().to_string();
                files.push(GitFileChange {
                    status: if st.is_empty() { "M".into() } else { st },
                    path,
                });
            }
        }
    }

    if files.is_empty() {
        return Json(json!({
            "is_git_repo": true,
            "files": [],
            "diff": "",
        }));
    }

    const MAX_DIFF_BYTES: usize = 512 * 1024;
    if diff_text.len() > MAX_DIFF_BYTES {
        let mut end = MAX_DIFF_BYTES;
        while end > 0 && !diff_text.is_char_boundary(end) {
            end -= 1;
        }
        diff_text.truncate(end);
        diff_text.push_str("\n\n... [diff truncated at 512KB] ...\n");
    }

    Json(json!({
        "is_git_repo": true,
        "files": files,
        "diff": diff_text,
    }))
}

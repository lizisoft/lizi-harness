//! Local, active-project engineering queries and one-time editor drafts.
use crate::{api_error, state::AppState};
use anyhow::{bail, Context, Result};
use axum::{
    extract::State,
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use lizi_protocol::new_id;
use lizi_sandbox::SandboxPolicy;
use lizi_tools::{
    engineering::{query, IndexQuery},
    project_git_review,
};
use serde::Deserialize;
use serde_json::json;
use std::{
    collections::BTreeMap,
    path::{Component, Path, PathBuf},
    sync::{Mutex, OnceLock},
    time::{Duration, Instant},
};

pub(crate) fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/engineering/project", get(active_project))
        .route("/api/engineering/query", post(symbol_query))
        .route("/api/engineering/check-paths", post(check_paths))
        .route("/api/engineering/diff", post(git_diff))
        .route("/api/engineering/drafts", post(create_draft))
        .route("/api/engineering/drafts/take", post(take_draft))
}

fn bound_project(state: &AppState, expected: Option<&str>) -> Result<(String, PathBuf)> {
    let root = state
        .current_project_workspace()
        .context("请先打开项目文件夹。")?;
    let config = state.root_store.load_config();
    let id = config.active_project_id.context("无活动项目。")?;
    if expected.is_some_and(|value| value.is_empty() || value != id)
        || !config
            .projects
            .iter()
            .any(|p| p.id == id && Path::new(&p.path).canonicalize().ok().as_ref() == Some(&root))
    {
        bail!("活动项目或目录已经变化，请重新连接当前项目。");
    }
    Ok((id, root))
}

async fn active_project(State(state): State<AppState>) -> Response {
    let _lease = state.project_lease.read().await;
    match bound_project(&state, None) {
        Ok((id, _)) => Json(json!({"project_id":id,"workspace":state.current_workspace_display(),"instance_id":state.instance_id})).into_response(),
        Err(error) => api_error(StatusCode::CONFLICT,error.to_string()),
    }
}

#[derive(Deserialize)]
struct QueryRequest {
    project_id: String,
    request: IndexQuery,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CheckPaths {
    project_id: String,
    paths: Vec<String>,
}

async fn check_paths(State(state): State<AppState>, Json(req): Json<CheckPaths>) -> Response {
    let _lease = state.project_lease.read().await;
    let (id, root) = match bound_project(&state, Some(&req.project_id)) {
        Ok(value) => value,
        Err(error) => return api_error(StatusCode::CONFLICT, error.to_string()),
    };
    if req.paths.len() > 200 {
        return api_error(StatusCode::BAD_REQUEST, "一次最多检查 200 个文件。 ");
    }
    match tokio::task::spawn_blocking(move || -> Result<Vec<String>> {
        let policy = SandboxPolicy::default_for_workspace(&root)?;
        let search = policy.workspace_search_policy()?;
        let mut allowed = Vec::new();
        for raw in req.paths {
            let path = Path::new(&raw);
            if !raw.is_empty()
                && raw.len() <= 1024
                && path.components().all(|c| matches!(c, Component::Normal(_)))
                && search.resolve_path(path).is_ok_and(|p| p.is_file())
            {
                allowed.push(raw);
            }
        }
        Ok(allowed)
    })
    .await
    {
        Ok(Ok(paths)) => Json(json!({"project_id":id,"paths":paths})).into_response(),
        Ok(Err(error)) => api_error(StatusCode::BAD_REQUEST, error.to_string()),
        Err(_) => api_error(StatusCode::INTERNAL_SERVER_ERROR, "无法核对项目文件。"),
    }
}

async fn symbol_query(State(state): State<AppState>, Json(req): Json<QueryRequest>) -> Response {
    let _lease = state.project_lease.read().await;
    let (id, root) = match bound_project(&state, Some(&req.project_id)) {
        Ok(value) => value,
        Err(error) => return api_error(StatusCode::CONFLICT, error.to_string()),
    };
    static SLOTS: OnceLock<tokio::sync::Semaphore> = OnceLock::new();
    let Ok(_slot) = SLOTS
        .get_or_init(|| tokio::sync::Semaphore::new(2))
        .try_acquire()
    else {
        return api_error(StatusCode::TOO_MANY_REQUESTS, "索引任务繁忙，请稍后再试。");
    };
    match tokio::task::spawn_blocking(move || {
        let policy = SandboxPolicy::default_for_workspace(&root)?;
        query(&policy, &req.request)
    })
    .await
    {
        Ok(Ok(result)) => Json(json!({"project_id":id,"result":result})).into_response(),
        Ok(Err(error)) => api_error(StatusCode::BAD_REQUEST, error.to_string()),
        Err(_) => api_error(StatusCode::INTERNAL_SERVER_ERROR, "索引任务中断。"),
    }
}

#[derive(Deserialize)]
struct DiffRequest {
    project_id: String,
    #[serde(default)]
    staged: bool,
}

async fn git_diff(State(state): State<AppState>, Json(req): Json<DiffRequest>) -> Response {
    let _lease = state.project_lease.read().await;
    let (id, root) = match bound_project(&state, Some(&req.project_id)) {
        Ok(value) => value,
        Err(error) => return api_error(StatusCode::CONFLICT, error.to_string()),
    };
    let review = async {
        let policy = SandboxPolicy::default_for_workspace(&root)?;
        project_git_review(&policy, req.staged).await
    }
    .await;
    match review {
        Ok((status, mut diff)) => {
            let truncated = diff.len() > 512 * 1024;
            if truncated {
                let mut boundary = 512 * 1024;
                while !diff.is_char_boundary(boundary) {
                    boundary -= 1;
                }
                diff.truncate(boundary);
            }
            Json(json!({"project_id":id,"staged":req.staged,"status":status,"diff":diff,"truncated":truncated})).into_response()
        }
        Err(error) => api_error(StatusCode::BAD_REQUEST, error.to_string()),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CreateDraft {
    project_id: String,
    path: String,
    start_line: usize,
    end_line: usize,
    selection: String,
    task: String,
}

struct Draft {
    project_id: String,
    instance_id: String,
    root: PathBuf,
    path: String,
    prompt: String,
    created: Instant,
}
static DRAFTS: OnceLock<Mutex<BTreeMap<String, Draft>>> = OnceLock::new();
const DRAFT_TTL: Duration = Duration::from_secs(10 * 60);

fn checked_path(root: &Path, relative: &str) -> Result<String> {
    let path = Path::new(relative);
    if relative.is_empty()
        || relative.len() > 1024
        || path
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        bail!("请选择项目内的相对文件路径。");
    }
    let policy = SandboxPolicy::default_for_workspace(root)?;
    let resolved = policy.resolve_workspace_search_path(path)?;
    if !resolved.is_file() {
        bail!("选择的文件不存在。");
    }
    Ok(resolved
        .strip_prefix(root.canonicalize()?)?
        .to_string_lossy()
        .replace('\\', "/"))
}

async fn create_draft(State(state): State<AppState>, Json(req): Json<CreateDraft>) -> Response {
    let _lease = state.project_lease.read().await;
    let (id, root) = match bound_project(&state, Some(&req.project_id)) {
        Ok(value) => value,
        Err(error) => return api_error(StatusCode::CONFLICT, error.to_string()),
    };
    if req.task.trim().is_empty()
        || req.task.len() > 2000
        || req.selection.len() > 16_000
        || req.start_line == 0
        || req.end_line < req.start_line
    {
        return api_error(
            StatusCode::BAD_REQUEST,
            "请提供任务、有效选区行号及不超过 16 KB 的选区内容。",
        );
    }
    let relative = req.path;
    let check_root = root.clone();
    let path = match tokio::task::spawn_blocking(move || checked_path(&check_root, &relative)).await
    {
        Ok(Ok(path)) => path,
        Ok(Err(error)) => return api_error(StatusCode::BAD_REQUEST, error.to_string()),
        Err(_) => return api_error(StatusCode::INTERNAL_SERVER_ERROR, "无法检查选区文件。"),
    };
    let prompt = format!("{}\n\nVS Code 选区：{}，第 {}–{} 行\n（以下为编辑器当前缓冲区中的选区，请结合项目核对。）\n\n{}",req.task.trim(),path,req.start_line,req.end_line,req.selection);
    let Ok(mut drafts) = DRAFTS.get_or_init(|| Mutex::new(BTreeMap::new())).lock() else {
        return api_error(StatusCode::INTERNAL_SERVER_ERROR, "草稿暂不可用。");
    };
    drafts.retain(|_, draft| draft.created.elapsed() < DRAFT_TTL);
    if drafts.len() >= 16 {
        return api_error(
            StatusCode::TOO_MANY_REQUESTS,
            "未领取的草稿过多，请稍后再试。",
        );
    }
    let draft_id = new_id("editor_draft");
    drafts.insert(
        draft_id.clone(),
        Draft {
            project_id: id.clone(),
            instance_id: state.instance_id.clone(),
            root,
            path,
            prompt,
            created: Instant::now(),
        },
    );
    Json(json!({"project_id":id,"draft_id":draft_id,"expires_in_secs":DRAFT_TTL.as_secs()}))
        .into_response()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TakeDraft {
    project_id: String,
    draft_id: String,
}

async fn take_draft(State(state): State<AppState>, Json(req): Json<TakeDraft>) -> Response {
    let _lease = state.project_lease.read().await;
    let (id, root) = match bound_project(&state, Some(&req.project_id)) {
        Ok(value) => value,
        Err(error) => return api_error(StatusCode::CONFLICT, error.to_string()),
    };
    let draft = {
        let Ok(mut drafts) = DRAFTS.get_or_init(|| Mutex::new(BTreeMap::new())).lock() else {
            return api_error(StatusCode::INTERNAL_SERVER_ERROR, "草稿暂不可用。");
        };
        drafts.retain(|_, draft| draft.created.elapsed() < DRAFT_TTL);
        if !drafts.get(&req.draft_id).is_some_and(|d| {
            d.project_id == id && d.instance_id == state.instance_id && d.root == root
        }) {
            return api_error(
                StatusCode::NOT_FOUND,
                "草稿已领取、已过期或不属于当前项目。",
            );
        }
        drafts.remove(&req.draft_id).expect("known draft")
    };
    let path = draft.path;
    match tokio::task::spawn_blocking(move || checked_path(&root, &path)).await {
        Ok(Ok(_)) => Json(json!({"project_id":id,"prompt":draft.prompt})).into_response(),
        _ => api_error(StatusCode::CONFLICT, "草稿文件已变化或无法访问。"),
    }
}

//! Explicitly authorized, pull-only remote mailbox. The local service never listens
//! on a public address. Each inbound task may run only its locally selected job.
use super::{delivery, now_ms, persistence, validate_id};
use crate::{
    jobs::{JobStatus, RunStatus},
    state::AppState,
};
use anyhow::{anyhow, bail, Result};
use lizi_protocol::new_id;
use reqwest::Url;
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::Write,
    path::PathBuf,
    sync::{Arc, Mutex, MutexGuard},
    time::Duration,
};

const MAX_RECORDS: usize = 128;
const MAX_HISTORY: usize = 4096;
const MAX_BATCH: usize = 16;
const MAX_BODY: usize = 4 * 1024 * 1024;
const MAX_LIFETIME: u64 = 7 * 24 * 60 * 60 * 1000;

#[derive(Clone, Serialize, Deserialize)]
struct Binding {
    id: String,
    url: String,
    secret: String,
    job_id: String,
    enabled: bool,
    share_results: bool,
    #[serde(default)]
    allow_requests: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct BindingInput {
    pub(crate) id: String,
    pub(crate) url: String,
    pub(crate) secret: Option<String>,
    pub(crate) job_id: String,
    pub(crate) enabled: bool,
    pub(crate) share_results: bool,
    #[serde(default)]
    pub(crate) allow_requests: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Task,
    Request,
    Message,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Incoming {
    id: String,
    kind: Kind,
    text: String,
    created_at: u64,
    expires_at: u64,
}

#[derive(Clone, Serialize, Deserialize)]
struct Record {
    binding_id: String,
    event: Incoming,
    received_at: u64,
    run_id: Option<String>,
    rejected: Option<String>,
    reply: Option<String>,
    reply_delivered: bool,
}

#[derive(Clone, Default, Serialize, Deserialize)]
struct Data {
    binding: Option<Binding>,
    retired: Vec<String>,
    records: Vec<Record>,
    last_sync_at: Option<u64>,
    sync_error: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct BindingView {
    id: String,
    url: String,
    job_id: String,
    enabled: bool,
    share_results: bool,
    allow_requests: bool,
}
impl From<&Binding> for BindingView {
    fn from(b: &Binding) -> Self {
        Self {
            id: b.id.clone(),
            url: b.url.clone(),
            job_id: b.job_id.clone(),
            enabled: b.enabled,
            share_results: b.share_results,
            allow_requests: b.allow_requests,
        }
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct Status {
    id: String,
    status: String,
    run_id: Option<String>,
    uncertain: bool,
    result: Option<String>,
    reply: Option<String>,
}

#[derive(Serialize)]
pub(crate) struct RecordView {
    binding_id: String,
    event: Incoming,
    received_at: u64,
    status: Status,
    reply_delivered: bool,
}

#[derive(Serialize)]
pub(crate) struct RemoteView {
    binding: Option<BindingView>,
    records: Vec<RecordView>,
    last_sync_at: Option<u64>,
    sync_error: Option<String>,
}

#[derive(Serialize)]
struct SyncRequest {
    nonce: String,
    timestamp_ms: u64,
    statuses: Vec<Status>,
}
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SyncResponse {
    nonce: String,
    timestamp_ms: u64,
    events: Vec<Incoming>,
    acknowledged_replies: Vec<String>,
}

#[derive(Clone)]
pub(crate) struct RemoteStore {
    path: PathBuf,
    data: Arc<Mutex<Option<Data>>>,
}

fn endpoint(raw: &str) -> Result<Url> {
    let url = delivery::validate_url(super::ChannelKind::Webhook, raw)?;
    if url.query().is_some() || url.path() != "/v1/sync" {
        bail!("中继地址须为完整 /v1/sync 地址，不得包含查询参数");
    }
    Ok(url)
}

impl RemoteStore {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self {
            path,
            data: Arc::new(Mutex::new(None)),
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, Option<Data>>> {
        let mut guard = self.data.lock().map_err(|_| anyhow!("远程收件箱不可用"))?;
        if guard.is_none() {
            *guard = Some(match fs::read(&self.path) {
                Ok(bytes) => serde_json::from_slice(&persistence::unprotect(&bytes)?)
                    .map_err(|_| anyhow!("远程收件箱记录无效"))?,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Data::default(),
                Err(_) => bail!("无法读取远程收件箱"),
            });
        }
        Ok(guard)
    }

    fn save(&self, data: &Data) -> Result<()> {
        let parent = self
            .path
            .parent()
            .ok_or_else(|| anyhow!("远程记录缺少数据目录"))?;
        fs::create_dir_all(parent)?;
        let bytes = persistence::protect(&serde_json::to_vec(data)?)?;
        let temp = parent.join(format!(".{}.tmp", new_id("remote")));
        let result = (|| -> Result<()> {
            let mut opts = fs::OpenOptions::new();
            opts.create_new(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let mut f = opts.open(&temp)?;
            f.write_all(&bytes)?;
            f.sync_all()?;
            drop(f);
            fs::rename(&temp, &self.path)?;
            #[cfg(unix)]
            if let Ok(dir) = fs::File::open(parent) {
                let _ = dir.sync_all();
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        result.map_err(|_| anyhow!("无法安全保存远程收件箱"))
    }

    fn change<T>(&self, f: impl FnOnce(&mut Data) -> Result<T>) -> Result<T> {
        let mut guard = self.lock()?;
        let mut draft = guard.as_ref().expect("loaded").clone();
        let value = f(&mut draft)?;
        self.save(&draft)?;
        *guard = Some(draft);
        Ok(value)
    }

    pub(crate) fn configure(&self, state: &AppState, input: BindingInput) -> Result<()> {
        validate_id(&input.id)?;
        validate_id(&input.job_id)?;
        endpoint(&input.url)?;
        let _scope = state
            .project_lease
            .try_read()
            .map_err(|_| anyhow!("正在切换项目"))?;
        let job = state.jobs.get(&input.job_id)?;
        let cfg = state.root_store.load_config();
        if job.project_id != cfg.active_project_id
            || job.workspace.as_deref().map(PathBuf::from) != state.current_project_workspace()
        {
            bail!("只能绑定当前项目（或当前通用对话）的任务");
        }
        self.change(|data| {
            if input.enabled
                && job.status != JobStatus::Enabled
                && !data
                    .binding
                    .as_ref()
                    .is_some_and(|b| b.id == input.id && b.enabled)
            {
                bail!("仅已启用的任务可以接收远程请求");
            }
            if data.retired.contains(&input.id) {
                bail!("已撤销的配对编号不能复用");
            }
            let secret = match &data.binding {
                Some(previous) => {
                    if previous.id != input.id
                        || previous.url != input.url
                        || previous.job_id != input.job_id
                    {
                        bail!("请先撤销原配对，再以新编号绑定");
                    }
                    if input
                        .secret
                        .as_ref()
                        .is_some_and(|s| !s.is_empty() && *s != previous.secret)
                    {
                        bail!("更换密钥需要撤销原配对并使用新编号");
                    }
                    previous.secret.clone()
                }
                None => input.secret.clone().unwrap_or_default(),
            };
            if !(32..=512).contains(&secret.len()) || secret.chars().any(char::is_control) {
                bail!("配对密钥需要 32 至 512 字节");
            }
            data.binding = Some(Binding {
                id: input.id,
                url: input.url,
                secret,
                job_id: input.job_id,
                enabled: input.enabled,
                share_results: input.share_results,
                allow_requests: input.allow_requests,
            });
            data.last_sync_at = None;
            data.sync_error = None;
            Ok(())
        })
    }

    pub(crate) fn pause(&self) -> Result<()> {
        self.change(|data| {
            if let Some(binding) = &mut data.binding {
                binding.enabled = false;
            }
            Ok(())
        })
    }

    pub(crate) fn revoke(&self, state: &AppState) -> Result<()> {
        self.change(|data| {
            if let Some(binding) = data.binding.take() {
                for record in data.records.iter_mut().filter(|r| {
                    r.binding_id == binding.id
                        && r.event.kind == Kind::Request
                        && r.run_id.is_none()
                        && r.rejected.is_none()
                }) {
                    match state.jobs.existing_remote_run(
                        &binding.job_id,
                        &binding.id,
                        &record.event.id,
                        Some(&record.event.text),
                    ) {
                        Ok(Some(run)) => record.run_id = Some(run),
                        Ok(None) => record.rejected = Some("pair_revoked".into()),
                        Err(_) => record.rejected = Some("unknown".into()),
                    }
                }
                data.retired.push(binding.id);
            }
            data.last_sync_at = None;
            data.sync_error = None;
            Ok(())
        })
    }

    pub(crate) fn reply(&self, id: &str, text: String) -> Result<()> {
        let text = text.trim();
        if text.is_empty() || text.chars().count() > 2000 {
            bail!("回复须为 1 至 2000 个字符");
        }
        self.change(|data| {
            let binding = data
                .binding
                .as_ref()
                .filter(|b| b.enabled)
                .ok_or_else(|| anyhow!("请先启用现有配对"))?;
            let record = data
                .records
                .iter_mut()
                .find(|r| r.binding_id == binding.id && r.event.id == id)
                .ok_or_else(|| anyhow!("当前配对内没有该消息"))?;
            if record.event.kind != Kind::Message || record.rejected.is_some() {
                bail!("仅已接收的消息可回复");
            }
            if let Some(previous) = &record.reply {
                if previous == text {
                    return Ok(());
                }
                bail!("此消息已有回复");
            }
            record.reply = Some(text.into());
            Ok(())
        })
    }

    pub(crate) fn review(&self, state: &AppState, id: &str, approve: bool) -> Result<()> {
        let _scope = state
            .project_lease
            .try_read()
            .map_err(|_| anyhow!("正在切换项目"))?;
        self.change(|data| {
            let binding = data.binding.as_ref().ok_or_else(|| anyhow!("配对已撤销"))?;
            let record = data
                .records
                .iter_mut()
                .find(|r| r.binding_id == binding.id && r.event.id == id)
                .ok_or_else(|| anyhow!("当前配对内没有该请求"))?;
            if record.event.kind != Kind::Request {
                bail!("该记录不是待审核的补充要求");
            }
            if record.run_id.is_some() {
                if approve {
                    return Ok(());
                }
                bail!("该补充要求已登记运行");
            }
            if record.rejected.is_some() {
                if !approve && record.rejected.as_deref() == Some("user_rejected") {
                    return Ok(());
                }
                bail!("该补充要求已拒绝或过期");
            }
            // Reconcile a durable run whose mailbox commit was interrupted.
            if let Some(run_id) = state.jobs.existing_remote_run(
                &binding.job_id,
                &binding.id,
                id,
                Some(&record.event.text),
            )? {
                record.run_id = Some(run_id);
                return Ok(());
            }
            if !approve {
                record.rejected = Some("user_rejected".into());
                return Ok(());
            }
            if !binding.enabled || !binding.allow_requests {
                bail!("远程补充要求权限已关闭");
            }
            if record.event.expires_at < now_ms() {
                record.rejected = Some("expired".into());
                return Ok(());
            }
            let job = state.jobs.get(&binding.job_id)?;
            let cfg = state.root_store.load_config();
            if job.project_id != cfg.active_project_id
                || job.workspace.as_deref().map(PathBuf::from) != state.current_project_workspace()
            {
                bail!("请切回原授权项目再审核执行");
            }
            let run_id = state.jobs.trigger_remote_request(
                &binding.job_id,
                &binding.id,
                id,
                &record.event.text,
            )?;
            record.run_id = Some(run_id);
            Ok(())
        })
    }

    fn reconcile(&self, state: &AppState) -> Result<()> {
        let mut guard = self.lock()?;
        let mut draft = guard.as_ref().expect("loaded").clone();
        let Some(binding) = &draft.binding else {
            return Ok(());
        };
        let mut updated = false;
        for record in draft.records.iter_mut().filter(|r| {
            r.binding_id == binding.id
                && r.event.kind == Kind::Request
                && r.run_id.is_none()
                && r.rejected.is_none()
        }) {
            if let Some(run_id) = state.jobs.existing_remote_run(
                &binding.job_id,
                &binding.id,
                &record.event.id,
                Some(&record.event.text),
            )? {
                record.run_id = Some(run_id);
                updated = true;
            } else if record.event.expires_at < now_ms() {
                record.rejected = Some("expired".into());
                updated = true;
            }
        }
        if updated {
            self.save(&draft)?;
            *guard = Some(draft);
        }
        Ok(())
    }

    pub(crate) fn view(&self, state: &AppState) -> Result<RemoteView> {
        self.reconcile(state)?;
        let guard = self.lock()?;
        let data = guard.as_ref().expect("loaded");
        Ok(RemoteView {
            binding: data.binding.as_ref().map(BindingView::from),
            records: data
                .records
                .iter()
                .rev()
                .map(|record| RecordView {
                    binding_id: record.binding_id.clone(),
                    event: record.event.clone(),
                    received_at: record.received_at,
                    status: status(state, data.binding.as_ref(), record, true),
                    reply_delivered: record.reply_delivered,
                })
                .collect(),
            last_sync_at: data.last_sync_at,
            sync_error: data.sync_error.clone(),
        })
    }

    fn prepare(&self, state: &AppState) -> Result<Option<(Binding, SyncRequest)>> {
        self.reconcile(state)?;
        let guard = self.lock()?;
        let data = guard.as_ref().expect("loaded");
        let Some(binding) = data.binding.as_ref().filter(|b| b.enabled) else {
            return Ok(None);
        };
        let statuses = data
            .records
            .iter()
            .filter(|r| r.binding_id == binding.id)
            .map(|r| status(state, Some(binding), r, false))
            .collect();
        Ok(Some((
            binding.clone(),
            SyncRequest {
                nonce: new_id("poll"),
                timestamp_ms: now_ms(),
                statuses,
            },
        )))
    }

    fn accept(&self, state: &AppState, binding: &Binding, response: SyncResponse) -> Result<()> {
        self.change(|data| {
            let Some(current) = data.binding.as_ref() else {
                return Ok(());
            };
            if current.id != binding.id || !current.enabled {
                return Ok(());
            }
            for record in data
                .records
                .iter_mut()
                .filter(|r| r.binding_id == binding.id)
            {
                if record.reply.is_some()
                    && response.acknowledged_replies.contains(&record.event.id)
                {
                    record.reply_delivered = true;
                }
            }
            // Validate the full batch before queueing any job.
            let mut fresh = std::collections::HashSet::new();
            for event in &response.events {
                validate_id(&event.id)?;
                if event.text.chars().count() > 2000
                    || event.expires_at < event.created_at
                    || event.expires_at - event.created_at > MAX_LIFETIME
                    || event.created_at > now_ms() + 60_000
                    || (event.kind != Kind::Task && event.text.trim().is_empty())
                {
                    bail!("中继请求内容无效");
                }
                if let Some(previous) = data
                    .records
                    .iter()
                    .find(|r| r.binding_id == binding.id && r.event.id == event.id)
                {
                    if previous.event != *event {
                        bail!("同一事件编号的内容发生变化");
                    }
                } else if !fresh.insert(event.id.clone()) {
                    bail!("中继请求重复");
                }
            }
            if data.records.len() + fresh.len() > MAX_HISTORY
                || data
                    .records
                    .iter()
                    .filter(|r| r.binding_id == binding.id)
                    .count()
                    + fresh.len()
                    > MAX_RECORDS
            {
                bail!("远程收件箱已达到保留上限");
            }
            // The job ledger deduplicates before validating current status. If this
            // mailbox commit failed after queueing a run, a repeated envelope
            // will recover that same run ID without executing twice.
            for event in response.events {
                if !fresh.contains(&event.id) {
                    continue;
                }
                let mut record = Record {
                    binding_id: binding.id.clone(),
                    received_at: now_ms(),
                    event,
                    run_id: None,
                    rejected: None,
                    reply: None,
                    reply_delivered: false,
                };
                if record.event.kind == Kind::Task {
                    if let Some(run_id) = state.jobs.existing_remote_run(
                        &binding.job_id,
                        &binding.id,
                        &record.event.id,
                        None,
                    )? {
                        record.run_id = Some(run_id);
                    } else if record.event.expires_at < now_ms() {
                        record.rejected = Some("expired".into());
                    } else {
                        match state.jobs.trigger_remote(
                            &binding.job_id,
                            &binding.id,
                            &record.event.id,
                        ) {
                            Ok(id) => record.run_id = Some(id),
                            Err(_) => record.rejected = Some("task_rejected".into()),
                        }
                    }
                } else if record.event.expires_at < now_ms() {
                    record.rejected = Some("expired".into());
                } else if record.event.kind == Kind::Request && !current.allow_requests {
                    record.rejected = Some("requests_disabled".into());
                }
                data.records.push(record);
            }
            data.last_sync_at = Some(now_ms());
            data.sync_error = None;
            Ok(())
        })
    }

    fn report_error(&self, binding: &Binding, message: &str) {
        let _ = self.change(|data| {
            if data
                .binding
                .as_ref()
                .is_some_and(|b| b.enabled && b.id == binding.id)
            {
                data.sync_error = Some(message.into());
            }
            Ok(())
        });
    }
}

fn status(state: &AppState, binding: Option<&Binding>, record: &Record, local: bool) -> Status {
    let mut status = Status {
        id: record.event.id.clone(),
        status: "received".into(),
        run_id: record.run_id.clone(),
        uncertain: false,
        result: None,
        reply: record.reply.clone(),
    };
    if let Some(error) = &record.rejected {
        status.status = error.clone();
        status.uncertain = error == "unknown";
        return status;
    }
    if record.event.kind == Kind::Request && record.run_id.is_none() {
        status.status = if record.event.expires_at < now_ms() {
            "expired"
        } else {
            "awaiting_approval"
        }
        .into();
    }
    if let Some(run_id) = &record.run_id {
        // Binding can be revoked; historical records remain visible on the local machine.
        let job_id = binding
            .filter(|b| b.id == record.binding_id)
            .map(|b| b.job_id.clone());
        let job = if let Some(job_id) = job_id {
            state.jobs.get(&job_id).ok()
        } else if local {
            state
                .jobs
                .jobs()
                .ok()
                .and_then(|jobs| jobs.into_iter().find(|j| j.run(run_id).is_ok()))
        } else {
            None
        };
        if let Some(job) = job {
            if let Ok(run) = job.run(run_id) {
                status.status = match run.status {
                    RunStatus::Queued => "queued",
                    RunStatus::Running => "running",
                    RunStatus::Succeeded => "succeeded",
                    RunStatus::Failed => "failed",
                    RunStatus::Interrupted => "interrupted",
                    RunStatus::Cancelled => "cancelled",
                }
                .into();
                status.uncertain = run.uncertain;
                if local || binding.is_some_and(|b| b.share_results) {
                    status.result = run
                        .result
                        .as_deref()
                        .map(|result| result.chars().take(2000).collect());
                }
                return status;
            }
        }
        status.status = "unknown".into();
        status.uncertain = true;
    }
    status
}

async fn exchange(binding: &Binding, request: &SyncRequest) -> Result<SyncResponse> {
    let url = endpoint(&binding.url)?;
    let client = delivery::client_for(&url)
        .await
        .ok_or_else(|| anyhow!("无法连接中继地址"))?;
    let body = serde_json::to_vec(request)?;
    let context = format!("remote-request:{}", binding.id);
    let result = client
        .post(url)
        .header("content-type", "application/json")
        .header("x-lizi-binding", &binding.id)
        .header(
            delivery::SIGNATURE_HEADER,
            delivery::signature(&binding.secret, &context, &body),
        )
        .body(body)
        .send()
        .await
        .map_err(|_| anyhow!("中继连接失败，稍后对账"))?;
    if !result.status().is_success() {
        bail!("中继拒绝连接或暂不可用");
    }
    let signature = result
        .headers()
        .get(delivery::SIGNATURE_HEADER)
        .and_then(|h| h.to_str().ok())
        .ok_or_else(|| anyhow!("中继响应未签名"))?
        .to_owned();
    let mut result = result;
    let mut bytes = Vec::new();
    while let Some(chunk) = result
        .chunk()
        .await
        .map_err(|_| anyhow!("中继响应读取失败"))?
    {
        if bytes.len() + chunk.len() > MAX_BODY {
            bail!("中继响应过大");
        }
        bytes.extend_from_slice(&chunk);
    }
    let context = format!("remote-response:{}:{}", binding.id, request.nonce);
    if !delivery::verify_signature(&binding.secret, &context, &bytes, &signature) {
        bail!("中继响应签名无效");
    }
    let response: SyncResponse =
        serde_json::from_slice(&bytes).map_err(|_| anyhow!("中继响应字段无效"))?;
    if response.nonce != request.nonce
        || now_ms().abs_diff(response.timestamp_ms) > 300_000
        || response.events.len() > MAX_BATCH
        || response.acknowledged_replies.len() > MAX_RECORDS
    {
        bail!("中继响应已过期或超出限制");
    }
    Ok(response)
}

pub(crate) async fn worker(state: AppState) {
    let store = state.channels.remote.clone();
    loop {
        if let Ok(Some((binding, request))) = store.prepare(&state) {
            let result = exchange(&binding, &request)
                .await
                .and_then(|response| store.accept(&state, &binding, response));
            if let Err(error) = result {
                store.report_error(&binding, &error.to_string());
            }
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jobs::{self, CreateJob, JobSchedule};
    use lizi_store::EventStore;

    #[test]
    fn remote_endpoint_and_signature() {
        assert!(endpoint("http://127.0.0.1:7000/v1/sync").is_ok());
        assert!(endpoint("http://10.1.2.3/v1/sync").is_err());
        assert!(endpoint("https://example.com/v1/sync?secret=x").is_err());
        assert!(endpoint("https://example.com/other").is_err());
        let key = "synthetic-remote-pair-key-never-real";
        let body = b"test";
        let sig = delivery::signature(key, "remote-response:one:nonce", body);
        assert!(delivery::verify_signature(
            key,
            "remote-response:one:nonce",
            body,
            &sig
        ));
        assert!(!delivery::verify_signature(
            key,
            "remote-response:one:other",
            body,
            &sig
        ));
        assert!(!delivery::verify_signature(
            key,
            "remote-request:one",
            body,
            &sig
        ));
    }

    #[test]
    fn remote_reopen_deduplicate_and_revoke() {
        let root = std::env::temp_dir().join(new_id("remote_fixture"));
        fs::create_dir_all(&root).unwrap();
        struct Temp(PathBuf);
        impl Drop for Temp {
            fn drop(&mut self) {
                let _ = fs::remove_dir_all(&self.0);
            }
        }
        let _tmp = Temp(root.clone());
        let state = AppState::from_workspace(
            &root,
            EventStore::default_in_workspace(&root).unwrap(),
            "fixture".into(),
        );
        let job = jobs::create_job(
            &state,
            CreateJob {
                expected_project_id: None,
                name: "fixture".into(),
                prompt: "report test".into(),
                schedule: JobSchedule::Interval { seconds: 3600 },
                profile_id: Some("mock".into()),
                model: Some("demo-mock".into()),
                notification_channel_ids: vec![],
            },
        )
        .unwrap();
        let store = state.channels.remote.clone();
        assert!(store.prepare(&state).unwrap().is_none());
        let input = || BindingInput {
            id: "pair_a".into(),
            url: "http://127.0.0.1:7000/v1/sync".into(),
            secret: Some("synthetic-remote-pair-key-never-real".into()),
            job_id: job.id.clone(),
            enabled: true,
            share_results: false,
            allow_requests: true,
        };
        store.configure(&state, input()).unwrap();
        let (binding, _) = store.prepare(&state).unwrap().unwrap();
        let event = Incoming {
            id: "event_a".into(),
            kind: Kind::Task,
            text: "remote note".into(),
            created_at: now_ms(),
            expires_at: now_ms() + 60_000,
        };
        let response = |event| SyncResponse {
            nonce: "fixture_nonce".into(),
            timestamp_ms: now_ms(),
            events: vec![event],
            acknowledged_replies: vec![],
        };
        store
            .accept(&state, &binding, response(event.clone()))
            .unwrap();
        let reopened = RemoteStore::new(store.path.clone());
        reopened
            .accept(&state, &binding, response(event.clone()))
            .unwrap();
        assert_eq!(state.jobs.get(&job.id).unwrap().runs.len(), 1);
        assert_eq!(reopened.view(&state).unwrap().records.len(), 1);
        let old_run = state.jobs.get(&job.id).unwrap().runs[0].id.clone();
        state.jobs.abort(&job.id, &old_run).unwrap();
        let supplement = Incoming {
            id: "supplement".into(),
            kind: Kind::Request,
            text: "approved local review fixture".into(),
            created_at: now_ms(),
            expires_at: now_ms() + 60_000,
        };
        reopened
            .accept(&state, &binding, response(supplement))
            .unwrap();
        assert_eq!(state.jobs.get(&job.id).unwrap().runs.len(), 1);
        reopened.review(&state, "supplement", true).unwrap();
        reopened.review(&state, "supplement", true).unwrap();
        let job_state = state.jobs.get(&job.id).unwrap();
        assert_eq!(job_state.runs.len(), 2);
        assert_eq!(
            job_state.runs[1].remote_instruction.as_deref(),
            Some("approved local review fixture")
        );
        let mut conflicting = event;
        conflicting.text = "changed".into();
        assert!(reopened
            .accept(&state, &binding, response(conflicting))
            .is_err());
        reopened.revoke(&state).unwrap();
        assert!(reopened.prepare(&state).unwrap().is_none());
        assert!(reopened.configure(&state, input()).is_err());
        assert_eq!(reopened.view(&state).unwrap().records.len(), 2);
    }
}

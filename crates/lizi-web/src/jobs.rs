mod execution;
mod persistence;
mod schedule;

use crate::state::AppState;
use anyhow::{anyhow, bail, Result};
use lizi_protocol::{new_id, ReasoningEffort, TurnStatus};
use lizi_runtime::RunControl;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, MutexGuard,
    },
};
use tokio::sync::Notify;

use schedule::now;
pub(crate) use schedule::JobSchedule;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum JobStatus {
    Enabled,
    Paused,
    Completed,
    Cancelled,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum RunStatus {
    Queued,
    Running,
    Succeeded,
    Failed,
    Interrupted,
    Cancelled,
}

impl RunStatus {
    fn pending(self) -> bool {
        matches!(self, Self::Queued | Self::Running | Self::Interrupted)
    }
    fn notification_status(self) -> Option<&'static str> {
        match self {
            Self::Succeeded => Some("succeeded"),
            Self::Failed => Some("failed"),
            Self::Interrupted => Some("interrupted"),
            Self::Cancelled => Some("cancelled"),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum RunOrigin {
    Schedule,
    Manual,
    Channel {
        channel_id: String,
        event_id: String,
    },
    Remote {
        binding_id: String,
        event_id: String,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct NotificationAttempt {
    channel_id: String,
    status: RunStatus,
    attempted_at: Option<i64>,
    recorded: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct JobRun {
    pub(crate) id: String,
    pub(crate) status: RunStatus,
    pub(crate) origin: RunOrigin,
    pub(crate) due_at: i64,
    pub(crate) queued_at: i64,
    pub(crate) started_at: Option<i64>,
    pub(crate) finished_at: Option<i64>,
    pub(crate) session_id: Option<String>,
    pub(crate) result: Option<String>,
    pub(crate) error: Option<String>,
    pub(crate) steps: usize,
    pub(crate) uncertain: bool,
    pub(crate) completed_tools: usize,
    pub(crate) remaining_calls: usize,
    pub(crate) turn_status: Option<TurnStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) remote_instruction: Option<String>,
    #[serde(default)]
    notifications: Vec<NotificationAttempt>,
}

impl JobRun {
    fn new(origin: RunOrigin, due_at: i64, timestamp: i64) -> Self {
        Self {
            id: new_id("run"),
            status: RunStatus::Queued,
            origin,
            due_at,
            queued_at: timestamp,
            started_at: None,
            finished_at: None,
            session_id: None,
            result: None,
            error: None,
            steps: 0,
            uncertain: false,
            completed_tools: 0,
            remaining_calls: 0,
            turn_status: None,
            remote_instruction: None,
            notifications: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Job {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) prompt: String,
    pub(crate) schedule: JobSchedule,
    pub(crate) status: JobStatus,
    pub(crate) next_run_at: Option<i64>,
    pub(crate) created_at: i64,
    pub(crate) updated_at: i64,
    pub(crate) project_id: Option<String>,
    pub(crate) workspace: Option<String>,
    pub(crate) profile_id: String,
    pub(crate) model: String,
    pub(crate) reasoning_effort: ReasoningEffort,
    #[serde(default)]
    pub(crate) notification_channel_ids: Vec<String>,
    pub(crate) runs: Vec<JobRun>,
}

impl Job {
    fn has_pending_run(&self) -> bool {
        self.runs.iter().any(|run| run.status.pending())
    }

    fn enqueue(&mut self, origin: RunOrigin, due_at: i64, timestamp: i64) -> String {
        let run = JobRun::new(origin, due_at, timestamp);
        let id = run.id.clone();
        self.runs.push(run);
        self.updated_at = timestamp;
        if matches!(self.schedule, JobSchedule::Once { .. }) {
            // A one-time task has one scheduled occurrence. An explicit manual/channel
            // execution consumes it rather than silently executing it again at `at`.
            self.status = JobStatus::Completed;
            self.next_run_at = None;
        }
        id
    }

    pub(crate) fn run(&self, id: &str) -> Result<&JobRun> {
        self.runs
            .iter()
            .find(|run| run.id == id)
            .ok_or_else(|| anyhow!("未找到运行记录。"))
    }

    fn run_mut(&mut self, id: &str) -> Result<&mut JobRun> {
        self.runs
            .iter_mut()
            .find(|run| run.id == id)
            .ok_or_else(|| anyhow!("未找到运行记录。"))
    }
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct CreateJob {
    #[serde(default)]
    pub(crate) expected_project_id: Option<String>,
    pub(crate) name: String,
    pub(crate) prompt: String,
    pub(crate) schedule: JobSchedule,
    pub(crate) profile_id: Option<String>,
    pub(crate) model: Option<String>,
    #[serde(default)]
    pub(crate) notification_channel_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Ledger {
    #[serde(default = "ledger_version")]
    version: u32,
    jobs: Vec<Job>,
}

fn ledger_version() -> u32 {
    1
}

impl Default for Ledger {
    fn default() -> Self {
        Self {
            version: ledger_version(),
            jobs: Vec::new(),
        }
    }
}

impl Ledger {
    fn job(&self, id: &str) -> Result<&Job> {
        self.jobs
            .iter()
            .find(|job| job.id == id)
            .ok_or_else(|| anyhow!("未找到定时任务。"))
    }
    fn job_mut(&mut self, id: &str) -> Result<&mut Job> {
        self.jobs
            .iter_mut()
            .find(|job| job.id == id)
            .ok_or_else(|| anyhow!("未找到定时任务。"))
    }
}

struct StoreState {
    ledger: Result<Ledger, String>,
    controls: HashMap<String, RunControl>,
}

/// A Studio instance holds the workspace lease. Mutations are serialized here and committed
/// atomically before workers can observe them; a failed save never changes the in-memory ledger.
pub(crate) struct JobStore {
    path: PathBuf,
    inner: Mutex<StoreState>,
    wake: Notify,
    closing: AtomicBool,
}

impl JobStore {
    pub(crate) fn open(path: PathBuf) -> Self {
        Self {
            inner: Mutex::new(StoreState {
                ledger: persistence::load(&path)
                    .map_err(|e| format!("无法读取任务数据，委托已停止：{e:#}")),
                controls: HashMap::new(),
            }),
            path,
            wake: Notify::new(),
            closing: AtomicBool::new(false),
        }
    }

    fn lock(&self) -> Result<MutexGuard<'_, StoreState>> {
        self.inner.lock().map_err(|_| anyhow!("任务数据锁不可用。"))
    }

    fn ledger(guard: &StoreState) -> Result<&Ledger> {
        guard.ledger.as_ref().map_err(|e| anyhow!("{e}"))
    }

    fn commit(&self, guard: &mut StoreState, mut ledger: Ledger) -> Result<()> {
        // Persist a notification intent together with the terminal state. A user may
        // immediately resume an interrupted run, but its earlier status still has a receipt.
        for job in &mut ledger.jobs {
            for run in &mut job.runs {
                if run.status.notification_status().is_none() {
                    continue;
                }
                for channel in &job.notification_channel_ids {
                    if !run.notifications.iter().any(|attempt| {
                        attempt.channel_id == *channel && attempt.status == run.status
                    }) {
                        run.notifications.push(NotificationAttempt {
                            channel_id: channel.clone(),
                            status: run.status,
                            attempted_at: None,
                            recorded: None,
                        });
                    }
                }
            }
        }
        persistence::save(&self.path, &ledger)?;
        guard.ledger = Ok(ledger);
        self.wake.notify_one();
        Ok(())
    }

    fn change<T>(&self, f: impl FnOnce(&mut Ledger) -> Result<T>) -> Result<T> {
        let mut guard = self.lock()?;
        let mut ledger = Self::ledger(&guard)?.clone();
        let result = f(&mut ledger)?;
        self.commit(&mut guard, ledger)?;
        Ok(result)
    }

    pub(crate) fn jobs(&self) -> Result<Vec<Job>> {
        let guard = self.lock()?;
        Ok(Self::ledger(&guard)?.jobs.clone())
    }

    pub(crate) fn get(&self, id: &str) -> Result<Job> {
        let guard = self.lock()?;
        Ok(Self::ledger(&guard)?.job(id)?.clone())
    }

    pub(crate) fn create(&self, job: Job) -> Result<Job> {
        self.change(|ledger| {
            ledger.jobs.push(job.clone());
            Ok(job)
        })
    }

    pub(crate) fn action(&self, id: &str, action: &str) -> Result<(Job, Option<String>)> {
        if self.closing.load(Ordering::Acquire) {
            bail!("服务正在关闭。")
        }
        let timestamp = now();
        let mut guard = self.lock()?;
        let mut ledger = Self::ledger(&guard)?.clone();
        let job = ledger.job_mut(id)?;
        if job.status == JobStatus::Cancelled {
            bail!("已取消的任务无法启用或运行。")
        }
        let mut run_id = None;
        let mut aborts = Vec::new();
        match action {
            "run" => {
                if job.has_pending_run() {
                    bail!("该任务已有待运行、运行中或待继续的记录。")
                }
                run_id = Some(job.enqueue(RunOrigin::Manual, timestamp, timestamp));
            }
            "pause" => {
                if job.status != JobStatus::Enabled {
                    bail!("只有已启用的任务可以暂停。")
                }
                job.status = JobStatus::Paused;
                for run in &mut job.runs {
                    if run.status == RunStatus::Queued
                        && run.origin == RunOrigin::Schedule
                        && run.session_id.is_none()
                    {
                        run.status = RunStatus::Cancelled;
                        run.finished_at = Some(timestamp);
                    }
                }
            }
            "enable" => {
                if job.status != JobStatus::Paused {
                    bail!("只有已暂停的任务可以启用。")
                }
                job.status = JobStatus::Enabled;
                job.next_run_at = Some(job.schedule.initial(timestamp));
            }
            "cancel" => {
                job.status = JobStatus::Cancelled;
                job.next_run_at = None;
                for run in &mut job.runs {
                    if run.status == RunStatus::Running {
                        aborts.push(run.id.clone());
                    } else if run.status.pending() {
                        run.status = RunStatus::Cancelled;
                        run.finished_at = Some(timestamp);
                    }
                }
            }
            _ => bail!("未知任务操作。"),
        }
        job.updated_at = timestamp;
        let updated = job.clone();
        self.commit(&mut guard, ledger)?;
        for run in aborts {
            if let Some(control) = guard.controls.get(&run) {
                control.abort();
            }
        }
        Ok((updated, run_id))
    }

    fn channel_trigger_allowed(&self, id: &str) -> Result<()> {
        if self.closing.load(Ordering::Acquire) {
            bail!("服务正在关闭。")
        }
        let job = self.get(id)?;
        if job.status != JobStatus::Enabled {
            bail!("仅已启用任务可接收渠道触发。")
        }
        Ok(())
    }

    fn trigger_channel(&self, id: &str, channel_id: &str, event_id: &str) -> Result<String> {
        if self.closing.load(Ordering::Acquire) {
            bail!("服务正在关闭。")
        }
        self.trigger_bound(
            id,
            RunOrigin::Channel {
                channel_id: channel_id.into(),
                event_id: event_id.into(),
            },
            None,
        )
    }

    pub(crate) fn existing_remote_run(
        &self,
        id: &str,
        binding_id: &str,
        event_id: &str,
        instruction: Option<&str>,
    ) -> Result<Option<String>> {
        let job = self.get(id)?;
        let origin = RunOrigin::Remote {
            binding_id: binding_id.into(),
            event_id: event_id.into(),
        };
        match job.runs.iter().find(|run| run.origin == origin) {
            Some(run) if run.remote_instruction.as_deref() == instruction => {
                Ok(Some(run.id.clone()))
            }
            Some(_) => bail!("远程事件已绑定其他任务内容"),
            None => Ok(None),
        }
    }

    pub(crate) fn trigger_remote(
        &self,
        id: &str,
        binding_id: &str,
        event_id: &str,
    ) -> Result<String> {
        self.trigger_bound(
            id,
            RunOrigin::Remote {
                binding_id: binding_id.into(),
                event_id: event_id.into(),
            },
            None,
        )
    }

    pub(crate) fn trigger_remote_request(
        &self,
        id: &str,
        binding_id: &str,
        event_id: &str,
        instruction: &str,
    ) -> Result<String> {
        if instruction.trim().is_empty() || instruction.chars().count() > 2000 {
            bail!("远程补充要求须为 1 至 2000 字");
        }
        self.trigger_bound(
            id,
            RunOrigin::Remote {
                binding_id: binding_id.into(),
                event_id: event_id.into(),
            },
            Some(instruction),
        )
    }

    fn trigger_bound(
        &self,
        id: &str,
        origin: RunOrigin,
        instruction: Option<&str>,
    ) -> Result<String> {
        if self.closing.load(Ordering::Acquire) {
            bail!("服务正在关闭。")
        }
        let mut guard = self.lock()?;
        let mut ledger = Self::ledger(&guard)?.clone();
        // Receipt recovery must return the original run even if the job was subsequently disabled.
        if let Some((job, run)) = ledger.jobs.iter().find_map(|job| {
            job.runs
                .iter()
                .find(|run| run.origin == origin)
                .map(|run| (job, run))
        }) {
            if job.id != id || run.remote_instruction.as_deref() != instruction {
                bail!("此远程或渠道事件已绑定不同的任务内容。")
            }
            return Ok(run.id.clone());
        }
        let job = ledger.job_mut(id)?;
        if job.status != JobStatus::Enabled {
            bail!("仅已启用任务可接收渠道触发。")
        }
        if job.has_pending_run() {
            bail!("该任务已有未结束的运行，未创建重复运行。")
        }
        let timestamp = now();
        let run_id = job.enqueue(origin, timestamp, timestamp);
        job.run_mut(&run_id)?.remote_instruction = instruction.map(str::to_owned);
        self.commit(&mut guard, ledger)?;
        Ok(run_id)
    }

    pub(crate) fn resume(&self, job_id: &str, run_id: &str) -> Result<()> {
        if self.closing.load(Ordering::Acquire) {
            bail!("服务正在关闭。")
        }
        self.change(|ledger| {
            let job = ledger.job_mut(job_id)?;
            if job.status == JobStatus::Cancelled {
                bail!("已取消的任务无法继续。")
            }
            if job
                .runs
                .iter()
                .any(|run| run.id != run_id && run.status.pending())
            {
                bail!("该任务已有另一个未结束的运行。")
            }
            let run = job.run_mut(run_id)?;
            if !matches!(run.status, RunStatus::Interrupted | RunStatus::Failed) {
                bail!("仅中断或失败的运行可以继续。")
            }
            run.status = RunStatus::Queued;
            run.queued_at = now();
            run.finished_at = None;
            run.error = None;
            job.updated_at = run.queued_at;
            Ok(())
        })
    }

    pub(crate) fn abort(&self, job_id: &str, run_id: &str) -> Result<()> {
        let mut guard = self.lock()?;
        let mut ledger = Self::ledger(&guard)?.clone();
        let run = ledger.job_mut(job_id)?.run_mut(run_id)?;
        match run.status {
            RunStatus::Queued => {
                run.status = if run.session_id.is_some() {
                    RunStatus::Interrupted
                } else {
                    RunStatus::Cancelled
                };
                run.finished_at = Some(now());
                self.commit(&mut guard, ledger)?;
            }
            RunStatus::Running => {
                guard
                    .controls
                    .get(run_id)
                    .ok_or_else(|| anyhow!("等候服务恢复此任务后再中断。"))?
                    .abort();
            }
            RunStatus::Interrupted => {
                run.status = RunStatus::Cancelled;
                run.finished_at = Some(now());
                self.commit(&mut guard, ledger)?;
            }
            _ => bail!("该运行已结束。"),
        }
        Ok(())
    }
}

pub(crate) fn channel_trigger_allowed(state: &AppState, job_id: &str) -> Result<()> {
    state.jobs.channel_trigger_allowed(job_id)
}

pub(crate) fn trigger_channel(
    state: AppState,
    job_id: &str,
    channel_id: &str,
    event_id: &str,
) -> Result<String> {
    state.jobs.trigger_channel(job_id, channel_id, event_id)
}

pub(crate) fn create_job(state: &AppState, req: CreateJob) -> Result<Job> {
    let _scope = state
        .project_lease
        .try_read()
        .map_err(|_| anyhow!("正在切换项目，请刷新后再试。"))?;
    req.schedule.validate()?;
    let name = req.name.trim();
    let prompt = req.prompt.trim();
    if name.is_empty() || name.chars().count() > 160 {
        bail!("任务名称须为 1 至 160 个字符。")
    }
    if prompt.is_empty() || prompt.chars().count() > 100_000 {
        bail!("任务内容须为 1 至 100000 个字符。")
    }
    let cfg = state.root_store.load_config();
    let profile_id = req.profile_id.as_deref().unwrap_or(&cfg.active_profile_id);
    let profile = cfg
        .profiles
        .iter()
        .find(|profile| profile.id == profile_id)
        .ok_or_else(|| anyhow!("任务绑定的模型配置不存在。"))?;
    let model = req.model.as_deref().unwrap_or(&profile.model).trim();
    if model.is_empty() {
        bail!("请先选择任务使用的模型。")
    }
    let (project_id, workspace) = match state.current_project_workspace() {
        Some(project) => {
            let project_id = cfg
                .projects
                .iter()
                .find(|p| {
                    PathBuf::from(&p.path)
                        .canonicalize()
                        .is_ok_and(|path| path == project)
                })
                .ok_or_else(|| anyhow!("当前工作区尚未绑定有效的项目。"))?
                .id
                .clone();
            (
                Some(project_id),
                Some(project.to_string_lossy().into_owned()),
            )
        }
        None => (None, None),
    };
    if project_id != cfg.active_project_id
        || req
            .expected_project_id
            .as_deref()
            .is_some_and(|id| id != project_id.as_deref().unwrap_or(""))
    {
        bail!("当前项目已变化，请重新打开定时任务确认绑定。")
    }
    let mut notification_channel_ids = req.notification_channel_ids;
    notification_channel_ids.sort();
    notification_channel_ids.dedup();
    for channel in &notification_channel_ids {
        state.channels.validate_notification_channel(channel)?;
    }
    let timestamp = now();
    state.jobs.create(Job {
        id: new_id("job"),
        name: name.into(),
        prompt: prompt.into(),
        next_run_at: Some(req.schedule.initial(timestamp)),
        schedule: req.schedule,
        status: JobStatus::Enabled,
        created_at: timestamp,
        updated_at: timestamp,
        project_id,
        workspace,
        profile_id: profile.id.clone(),
        model: model.into(),
        reasoning_effort: cfg.reasoning_effort,
        notification_channel_ids,
        runs: Vec::new(),
    })
}

pub(crate) use execution::{job_store, scheduler, shutdown};

#[cfg(test)]
mod tests;

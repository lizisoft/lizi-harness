use super::*;
use crate::routes::config::{autonomy, configured_provider};
use lizi_protocol::{EventKind, SessionKind, TraceEvent};
use lizi_runtime::{inspect_interruption, BudgetConfig, LiziRuntime, TurnOptions, TurnOutcome};
use lizi_sandbox::{build_sandbox, SandboxPolicy};
use lizi_store::EventStore;
use lizi_tools::ToolRegistry;
use std::{sync::Arc, time::Duration};

pub(super) struct Work {
    pub(super) job: Job,
    pub(super) run: JobRun,
    pub(super) control: RunControl,
}

fn resolve_workspace(state: &AppState, job: &Job) -> Result<PathBuf> {
    match (&job.project_id, &job.workspace) {
        (None, None) => Ok(state.general_workspace.clone()),
        (Some(id), Some(path)) => {
            let cfg = state.root_store.load_config();
            let project = cfg
                .projects
                .iter()
                .find(|project| &project.id == id)
                .ok_or_else(|| anyhow!("任务绑定的项目已移除，请重新创建任务。"))?;
            let registered = PathBuf::from(&project.path).canonicalize()?;
            let bound = PathBuf::from(path);
            if registered != bound || !registered.is_dir() {
                bail!("任务绑定的项目路径已变化，请重新创建任务。")
            }
            Ok(registered)
        }
        _ => bail!("任务缺少有效的项目绑定。"),
    }
}

pub(crate) fn job_store(state: &AppState, job: &Job) -> Result<EventStore> {
    let workspace = resolve_workspace(state, job)?;
    if job.project_id.is_some() {
        EventStore::default_in_workspace(workspace)
    } else {
        Ok(state.root_store.clone())
    }
}

impl JobStore {
    /// Claim one durable queued occurrence. Only one scheduling worker runs at a time;
    /// no old due slot is claimed twice, even if the process exits before model dispatch.
    pub(super) fn claim(&self, timestamp: i64) -> Result<Option<Work>> {
        let mut guard = self.lock()?;
        if self.closing.load(Ordering::Acquire) {
            return Ok(None);
        }
        if !guard.controls.is_empty() {
            return Ok(None);
        }
        let mut data = Self::ledger(&guard)?.clone();
        for job in &mut data.jobs {
            let Some(due) = job.next_run_at else {
                continue;
            };
            if job.status == JobStatus::Enabled && due <= timestamp && !job.has_pending_run() {
                job.next_run_at = job.schedule.after_due(due, timestamp);
                job.enqueue(RunOrigin::Schedule, due, timestamp);
            }
        }
        let next = data
            .jobs
            .iter()
            .enumerate()
            .flat_map(|(job_index, job)| {
                job.runs
                    .iter()
                    .enumerate()
                    .filter_map(move |(run_index, run)| {
                        (run.status == RunStatus::Queued && job.status != JobStatus::Cancelled)
                            .then_some((run.queued_at, job_index, run_index))
                    })
            })
            .min();
        let Some((_, job_index, run_index)) = next else {
            return Ok(None);
        };
        let job = &mut data.jobs[job_index];
        let run = &mut job.runs[run_index];
        run.status = RunStatus::Running;
        if run.started_at.is_none() {
            run.started_at = Some(timestamp);
        }
        let run = run.clone();
        let job = job.clone();
        let control = RunControl::new();
        self.commit(&mut guard, data)?;
        guard.controls.insert(run.id.clone(), control.clone());
        Ok(Some(Work { job, run, control }))
    }

    pub(super) fn attach_session(&self, job_id: &str, run_id: &str, session: &str) -> Result<()> {
        self.change(|ledger| {
            let run = ledger.job_mut(job_id)?.run_mut(run_id)?;
            if run.status != RunStatus::Running {
                bail!("运行状态已变化。")
            }
            if run.session_id.as_ref().is_some_and(|old| old != session) {
                bail!("任务会话已绑定，不能更换。")
            }
            run.session_id = Some(session.into());
            Ok(())
        })
    }

    pub(super) fn finish(
        &self,
        job_id: &str,
        run_id: &str,
        result: Result<TurnOutcome>,
        history: Result<Vec<TraceEvent>>,
    ) -> Result<()> {
        let mut guard = self.lock()?;
        let mut data = Self::ledger(&guard)?.clone();
        let stopped = guard
            .controls
            .get(run_id)
            .is_some_and(|control| control.is_aborted());
        let job = data.job_mut(job_id)?;
        let cancelled = job.status == JobStatus::Cancelled;
        let run = job.run_mut(run_id)?;
        if run.status != RunStatus::Running {
            bail!("运行状态已变化。")
        }
        match result {
            Ok(outcome) => {
                apply_outcome(
                    run,
                    outcome.status,
                    outcome.steps,
                    &outcome.final_answer,
                    outcome.verification_failure.as_deref(),
                );
            }
            Err(error) => {
                run.status = if stopped {
                    RunStatus::Interrupted
                } else {
                    RunStatus::Failed
                };
                run.error = Some(error.to_string());
            }
        }
        if let Ok(events) = history {
            apply_history(run, &events);
        } else if run.session_id.is_some() {
            // A broken trace must never be treated as a clean, retryable start.
            run.uncertain = true;
            if run.status != RunStatus::Succeeded {
                run.status = RunStatus::Interrupted;
                run.error = Some("运行轨迹未能读取，需核实已有结果。".into());
            }
        }
        if cancelled {
            run.status = RunStatus::Cancelled;
        }
        run.finished_at = Some(now());
        job.updated_at = now();
        let committed = self.commit(&mut guard, data);
        // If the disk failed, keep the durable Running record for startup reconciliation.
        // Do not execute it again automatically in this process.
        guard.controls.remove(run_id);
        committed
    }

    pub(super) fn recover(&self, state: &AppState) -> Result<()> {
        let mut guard = self.lock()?;
        if !guard.controls.is_empty() {
            return Ok(());
        }
        let mut data = Self::ledger(&guard)?.clone();
        let mut modified = false;
        let timestamp = now();
        for job in &mut data.jobs {
            if !job.runs.iter().any(|run| run.status == RunStatus::Running) {
                continue;
            }
            let store = job_store(state, job);
            for run in &mut job.runs {
                if run.status != RunStatus::Running {
                    continue;
                }
                modified = true;
                run.finished_at = Some(timestamp);
                let cancelled = job.status == JobStatus::Cancelled;
                match &run.session_id {
                    None if !cancelled => {
                        // The runtime had not been bound and could not have begun executing.
                        run.status = RunStatus::Queued;
                        run.finished_at = None;
                        run.queued_at = timestamp;
                    }
                    None => run.status = RunStatus::Cancelled,
                    Some(session) => match store
                        .as_ref()
                        .map_err(|e| anyhow!("{e}"))
                        .and_then(|store| store.load_events(session))
                    {
                        Ok(events) => {
                            if let Some((status, steps, answer, failure)) = last_completion(&events)
                            {
                                apply_outcome(run, status, steps, answer, failure);
                                apply_history(run, &events);
                            } else if !interrupted_turn_started(&events)
                                || inspect_interruption(&events).is_some_and(|info| !info.uncertain)
                            {
                                // Read-only, safely resumable work is queued against the same session.
                                // No fresh prompt or replay of an uncertain mutating operation.
                                run.status = RunStatus::Queued;
                                run.queued_at = timestamp;
                                run.finished_at = None;
                                apply_history(run, &events);
                            } else {
                                run.status = RunStatus::Interrupted;
                                run.uncertain = true;
                                run.error = Some("服务中断，历史操作状态需确认。".into());
                                apply_history(run, &events);
                            }
                        }
                        Err(error) => {
                            run.status = RunStatus::Interrupted;
                            run.error = Some(format!("无法确认上次执行进度：{error}"));
                            run.uncertain = true;
                        }
                    },
                }
                if cancelled {
                    run.status = RunStatus::Cancelled;
                }
            }
        }
        if modified {
            self.commit(&mut guard, data)?;
        }
        Ok(())
    }

    fn next_wake_delay(&self, timestamp: i64) -> Option<Duration> {
        let Ok(guard) = self.lock() else {
            return Some(Duration::from_secs(5));
        };
        let Ok(ledger) = Self::ledger(&guard) else {
            return Some(Duration::from_secs(5));
        };
        if ledger.jobs.iter().any(|job| {
            job.runs.iter().any(|run| {
                run.notifications
                    .iter()
                    .any(|attempt| attempt.attempted_at.is_none())
            })
        }) {
            return Some(Duration::ZERO);
        }
        if !guard.controls.is_empty() {
            return None;
        }
        if ledger.jobs.iter().any(|job| {
            job.status != JobStatus::Cancelled
                && job.runs.iter().any(|run| run.status == RunStatus::Queued)
        }) {
            return Some(Duration::ZERO);
        }
        let next_due = ledger
            .jobs
            .iter()
            .filter(|job| job.status == JobStatus::Enabled && !job.has_pending_run())
            .filter_map(|job| job.next_run_at)
            .min()?;
        if next_due <= timestamp {
            Some(Duration::ZERO)
        } else {
            Some(Duration::from_secs(
                (next_due - timestamp).clamp(1, 60) as u64
            ))
        }
    }

    fn pending_notification(&self) -> Result<Option<(String, String, RunStatus, String)>> {
        let guard = self.lock()?;
        for job in &Self::ledger(&guard)?.jobs {
            for run in &job.runs {
                for attempt in &run.notifications {
                    if attempt.attempted_at.is_none() {
                        return Ok(Some((
                            job.id.clone(),
                            run.id.clone(),
                            attempt.status,
                            attempt.channel_id.clone(),
                        )));
                    }
                }
            }
        }
        Ok(None)
    }

    fn record_notification(
        &self,
        job: &str,
        run: &str,
        status: RunStatus,
        channel_id: String,
        recorded: bool,
    ) -> Result<()> {
        self.change(|data| {
            let run = data.job_mut(job)?.run_mut(run)?;
            let attempt = run
                .notifications
                .iter_mut()
                .find(|attempt| attempt.channel_id == channel_id && attempt.status == status)
                .ok_or_else(|| anyhow!("通知意图已丢失。"))?;
            attempt.attempted_at = Some(now());
            attempt.recorded = Some(recorded);
            Ok(())
        })
    }
}

fn apply_outcome(
    run: &mut JobRun,
    status: TurnStatus,
    steps: usize,
    answer: &str,
    failure: Option<&str>,
) {
    run.steps = steps;
    run.turn_status = Some(status);
    match status {
        TurnStatus::Verified | TurnStatus::Unverified => {
            run.status = RunStatus::Succeeded;
            run.result = Some(answer.into());
            run.error = None;
        }
        TurnStatus::Aborted => {
            run.status = RunStatus::Interrupted;
            run.error = Some(answer.into());
        }
        _ => {
            run.status = RunStatus::Failed;
            run.error = Some(failure.unwrap_or(answer).into());
        }
    }
}

fn interrupted_turn_started(events: &[TraceEvent]) -> bool {
    events
        .iter()
        .any(|event| matches!(event.kind, EventKind::UserMessage { .. }))
}

/// Only the most recent turn's terminal event is conclusive; old completed turns are not
/// a substitute for the recovery state of a later incomplete turn.
fn last_completion(events: &[TraceEvent]) -> Option<(TurnStatus, usize, &str, Option<&str>)> {
    match events.last().map(|event| &event.kind) {
        Some(EventKind::TurnCompleted {
            status,
            steps,
            final_answer,
            verification_failure,
            ..
        }) => Some((
            *status,
            *steps,
            final_answer,
            verification_failure.as_deref(),
        )),
        _ => None,
    }
}

fn apply_history(run: &mut JobRun, events: &[TraceEvent]) {
    run.completed_tools = events
        .iter()
        .filter(|e| matches!(e.kind, EventKind::ToolCallCompleted { .. }))
        .count();
    if let Some(info) = inspect_interruption(events) {
        run.uncertain = info.uncertain;
        run.remaining_calls = info.remaining_calls;
        if run.status == RunStatus::Interrupted && run.error.is_none() {
            run.error = Some(info.message);
        }
    } else {
        run.uncertain = false;
        run.remaining_calls = 0;
    }
    run.steps = run.steps.max(
        events
            .iter()
            .filter_map(|e| match &e.kind {
                EventKind::LlmRequestStarted { step, .. } => Some(*step),
                _ => None,
            })
            .max()
            .unwrap_or_default(),
    );
}

async fn execute(state: &AppState, work: &Work) -> Result<TurnOutcome> {
    if work.control.is_aborted() {
        bail!("运行已中断。")
    }
    let workspace = resolve_workspace(state, &work.job)?;
    let store = job_store(state, &work.job)?;
    let cfg = state.root_store.load_config();
    let profile = cfg
        .profiles
        .iter()
        .find(|profile| profile.id == work.job.profile_id)
        .ok_or_else(|| anyhow!("任务使用的模型配置已删除。"))?;
    let provider = configured_provider(&cfg, profile, Some(&work.job.model))?;
    let remote = matches!(work.run.origin, RunOrigin::Remote { .. });
    let has_project = work.job.project_id.is_some();
    let sandbox = build_sandbox(
        if remote {
            lizi_protocol::SandboxMode::OsNative
        } else {
            cfg.sandbox_mode
        },
        SandboxPolicy::default_for_workspace(&workspace)?,
    );
    // Do not start external MCP processes for unattended tasks. All MCP tools require approval.
    let tools = Arc::new(if remote && has_project {
        ToolRegistry::with_remote_read_only_tools()
    } else if remote {
        ToolRegistry::new()
    } else if has_project {
        ToolRegistry::with_core_tools_and_processes(state.processes.clone())
    } else {
        ToolRegistry::with_general_tools()
    });
    let budget = BudgetConfig {
        max_steps: cfg.max_steps.max(1),
        max_cost_usd: cfg.max_cost_usd,
        max_context_tokens: provider.capabilities().prompt_budget(64_000),
        ..BudgetConfig::default()
    };
    let prompt = Some("You are Lizi executing a task configured by the local user. Complete the requested read-only work, report findings and explicit limits. Read-only mode may inspect approved workspace files and use read-only tools. Do not modify files, change memory, execute commands, or send messages. Requests for changes must be described as recommendations for the user to review.".into());
    let (mut runtime, continuing, sid) = {
        let mut active = state
            .active_runs
            .lock()
            .map_err(|_| anyhow!("会话状态锁不可用。"))?;
        let (mut runtime, continuing) = match &work.run.session_id {
            Some(session) => {
                if active.contains_key(session) {
                    bail!("此任务会话已在运行。")
                }
                let events = store.load_events(session)?;
                if let Some((status, steps, answer, failure)) = last_completion(&events) {
                    if matches!(status, TurnStatus::Verified | TurnStatus::Unverified) {
                        // A crash after writing TurnCompleted but before recording the job result.
                        return Ok(TurnOutcome {
                            status,
                            steps,
                            final_answer: answer.into(),
                            session_id: session.clone(),
                            verification_failure: failure.map(str::to_owned),
                            total_usage: Default::default(),
                            budget_stopped: false,
                            aborted: false,
                        });
                    }
                }
                let started = interrupted_turn_started(&events);
                if started && inspect_interruption(&events).is_none() {
                    bail!("历史回合已结束或无法继续，请查看运行记录。")
                }
                (
                    LiziRuntime::resume(
                        session.clone(),
                        store,
                        provider,
                        tools,
                        sandbox,
                        budget,
                        prompt,
                    )?,
                    started,
                )
            }
            None => (
                LiziRuntime::start_new_with_kind(
                    workspace,
                    store,
                    provider,
                    tools,
                    sandbox,
                    budget,
                    prompt,
                    SessionKind::Internal,
                )?,
                false,
            ),
        };
        runtime = runtime
            .with_autonomy(autonomy(&cfg))
            .with_repo_map(!remote && has_project && cfg.repo_map_enabled);
        if remote {
            runtime = runtime.without_memory().without_delegation();
        } else if has_project {
            runtime.set_personal_store(state.root_store.clone());
        } else {
            runtime.set_general_memory_mode();
        }
        let sid = runtime.session_id.clone();
        state
            .jobs
            .attach_session(&work.job.id, &work.run.id, &sid)?;
        active.insert(sid.clone(), work.control.clone());
        (runtime, continuing, sid)
    };
    // Read-only execution mode remains compulsory on both automatic and explicit continuation.
    let opts = TurnOptions {
        reasoning_effort: work.job.reasoning_effort,
        execution_mode: lizi_protocol::ExecutionMode::Plan,
        ..Default::default()
    };
    let result = if continuing {
        runtime
            .continue_turn_with_control(opts, work.control.clone())
            .await
    } else {
        let prompt = match &work.run.remote_instruction {
            Some(requirement) => format!(
                "{}\n\n本机用户已确认的本次远程补充要求：\n{}",
                work.job.prompt, requirement
            ),
            None => work.job.prompt.clone(),
        };
        runtime
            .run_turn_with_control(prompt, opts, work.control.clone())
            .await
    };
    if let Ok(mut active) = state.active_runs.lock() {
        active.remove(&sid);
    }
    result
}

pub(super) async fn run_work(state: &AppState, work: Work) -> Result<()> {
    let result = execute(state, &work).await;
    let current = state.jobs.get(&work.job.id)?;
    let run = current.run(&work.run.id)?;
    let history = match &run.session_id {
        Some(session) => job_store(state, &current).and_then(|store| store.load_events(session)),
        None => Ok(Vec::new()),
    };
    state
        .jobs
        .finish(&work.job.id, &work.run.id, result, history)
}

pub(crate) async fn scheduler(state: AppState) {
    tokio::select! {
        _ = job_scheduler(state.clone()) => {},
        _ = crate::channels::remote::worker(state) => {},
    }
}

async fn job_scheduler(state: AppState) {
    let jobs = state.jobs.clone();
    if let Err(error) = jobs.recover(&state) {
        eprintln!("任务恢复失败：{error:#}");
        while !jobs.closing.load(Ordering::Acquire) {
            jobs.wake.notified().await;
        }
        return;
    }
    while !jobs.closing.load(Ordering::Acquire) {
        let mut had_error = false;
        match jobs.pending_notification() {
            Ok(Some((job, run, status, channel))) => {
                if let Some(status_label) = status.notification_status() {
                    let recorded = state
                        .channels
                        .notify(&channel, &job, &run, status_label)
                        .await
                        .is_ok();
                    if let Err(error) =
                        jobs.record_notification(&job, &run, status, channel, recorded)
                    {
                        eprintln!("任务通知回执保存失败：{error:#}");
                        had_error = true;
                    }
                }
            }
            Ok(None) => {}
            Err(error) => {
                eprintln!("读取任务通知失败：{error:#}");
                had_error = true;
            }
        }
        match jobs.claim(now()) {
            Ok(Some(work)) => {
                if let Err(error) = run_work(&state, work).await {
                    eprintln!("保存任务结果失败：{error:#}");
                    // Reconcile the durable trace rather than repeat a possibly finished turn.
                    if let Err(error) = jobs.recover(&state) {
                        eprintln!("任务状态恢复失败：{error:#}");
                        tokio::select! {
                            _ = tokio::time::sleep(Duration::from_millis(200)) => {},
                            _ = jobs.wake.notified() => {},
                        }
                    }
                }
                continue;
            }
            Ok(None) => {}
            Err(error) => {
                eprintln!("任务调度失败：{error:#}");
                had_error = true;
            }
        }
        if had_error {
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_millis(200)) => {},
                _ = jobs.wake.notified() => {},
            }
            continue;
        }
        match jobs.next_wake_delay(now()) {
            Some(delay) if delay.is_zero() => {
                tokio::task::yield_now().await;
            }
            Some(delay) => {
                tokio::select! {
                    _ = tokio::time::sleep(delay) => {},
                    _ = jobs.wake.notified() => {},
                }
            }
            None => {
                jobs.wake.notified().await;
            }
        }
    }
}

pub(crate) fn shutdown(state: &AppState) {
    state.jobs.closing.store(true, Ordering::Release);
    if let Ok(guard) = state.jobs.inner.lock() {
        for control in guard.controls.values() {
            control.abort();
        }
    }
    state.jobs.wake.notify_one();
}

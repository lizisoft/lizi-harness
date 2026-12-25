use super::{JobStatus, Ledger, RunStatus};
use anyhow::{anyhow, Context, Result};
use lizi_protocol::new_id;
use std::{
    collections::HashSet,
    fs,
    io::{ErrorKind, Write},
    path::Path,
};

pub(super) fn load(path: &Path) -> Result<Ledger> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Ledger::default()),
        Err(e) => return Err(e).context("读取任务记录"),
    };
    let ledger: Ledger = serde_json::from_slice(&bytes).context("解析任务记录")?;
    if ledger.version != super::ledger_version() {
        return Err(anyhow!("任务记录版本不受支持。"));
    }
    // Do not rewrite ambiguous or malformed state as a clean empty schedule.
    let mut ids = HashSet::new();
    let mut run_ids = HashSet::new();
    for job in &ledger.jobs {
        job.schedule.validate()?;
        if !ids.insert(&job.id)
            || job.id.is_empty()
            || job.project_id.is_some() != job.workspace.is_some()
        {
            return Err(anyhow!("任务记录包含重复或不完整的任务。"));
        }
        if job.status == JobStatus::Enabled && job.next_run_at.is_none() {
            return Err(anyhow!("已启用任务缺少下一执行时间。"));
        }
        if job
            .next_run_at
            .is_some_and(|at| !(0..=253_402_300_799).contains(&at))
            || job.runs.iter().filter(|run| run.status.pending()).count() > 1
        {
            return Err(anyhow!("任务记录包含无效的计划时间或重叠运行。"));
        }
        for run in &job.runs {
            if !run_ids.insert(&run.id)
                || run.id.is_empty()
                || (run.status == RunStatus::Succeeded && run.session_id.is_none())
            {
                return Err(anyhow!("任务记录包含重复或不完整的运行。"));
            }
        }
    }
    Ok(ledger)
}

pub(super) fn save(path: &Path, ledger: &Ledger) -> Result<()> {
    let parent = path.parent().context("任务记录缺少数据目录")?;
    fs::create_dir_all(parent)?;
    let temporary = parent.join(format!(".{}.tmp", new_id("job-ledger")));
    let bytes = serde_json::to_vec_pretty(ledger)?;
    let outcome = (|| -> Result<()> {
        let mut options = fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        fs::rename(&temporary, path)?;
        #[cfg(unix)]
        {
            // The replacement is already committed. Best-effort directory sync
            // avoids reporting a failed transaction once the new file is visible.
            if let Ok(directory) = fs::File::open(parent) {
                let _ = directory.sync_all();
            }
        }
        Ok(())
    })();
    if outcome.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    outcome.context("安全保存任务记录")
}

//! Bridge a sandbox's blocking publication gate to the existing asynchronous
//! approval channel. No checkpoint IDs are invented or retained for denied edits.
use super::*;
use anyhow::{anyhow, Context};
use lizi_protocol::SandboxMode;
use lizi_sandbox::{ChangeKind, ExecReview, PublishedChange};
use std::sync::mpsc as sync;
use std::time::Duration;
use tokio::sync::mpsc;

enum Notice {
    Preview(serde_json::Value, sync::Sender<bool>),
    Committed(PublishedChange, sync::Sender<bool>),
}

impl LiziRuntime {
    pub(super) async fn dispatch_controlled(
        &mut self,
        call: &ToolCall,
        ctx: &mut ToolContext,
        control: &RunControl,
    ) -> Result<Option<ToolResult>> {
        if call.name != "exec_cmd"
            || ctx.execution_mode == ExecutionMode::Plan
            || ctx.sandbox.mode() == SandboxMode::TrustedLocal
        {
            return Ok(tokio::select! {
                biased;
                _=control.wait_abort()=>None,
                result=self.tools.dispatch(call,ctx)=>Some(result),
            });
        }
        let (tx, mut notices) = mpsc::unbounded_channel::<Notice>();
        let preview_tx = tx.clone();
        let ask = ctx.execution_mode == ExecutionMode::Ask;
        let publish_control = control.clone();
        // Sandbox calls both callbacks only on a blocking worker, after the
        // isolated process tree has exited. An abandoned stream is fail-closed.
        let cancelled = Arc::new(AtomicBool::new(false));
        ctx.exec_review = Some(ExecReview {
            cancelled: cancelled.clone(),
            checkpoints: ctx.checkpoints.clone(),
            approve: Arc::new(move |changes, cancelled| {
                if cancelled.load(Ordering::Acquire) || publish_control.is_aborted() {
                    return Ok(false);
                }
                if !ask || changes.is_empty() {
                    return Ok(true);
                }
                let preview = lizi_tools::command_preview(changes);
                let (respond, decision) = sync::channel();
                preview_tx
                    .send(Notice::Preview(preview, respond))
                    .map_err(|_| anyhow!("会话结束，未发布命令改动。"))?;
                while !cancelled.load(Ordering::Acquire) && !publish_control.is_aborted() {
                    match decision.recv_timeout(Duration::from_millis(80)) {
                        Ok(accepted) => return Ok(accepted),
                        Err(sync::RecvTimeoutError::Timeout) => continue,
                        Err(_) => return Ok(false),
                    }
                }
                Ok(false)
            }),
            committed: Arc::new(move |change| {
                let (respond, received) = sync::channel();
                tx.send(Notice::Committed(change, respond))
                    .map_err(|_| anyhow!("命令已产生文件变更，回执通道关闭，请核对现状。"))?;
                if !received
                    .recv_timeout(Duration::from_secs(30))
                    .context("未能保存命令写入回执，请核对当前文件。")?
                {
                    anyhow::bail!("文件已改变但检查点回执失败，请勿重复操作。")
                }
                Ok(())
            }),
        });
        let registry = self.tools.clone();
        let outcome = async {
            let dispatch = registry.dispatch(call, ctx);
            tokio::pin!(dispatch);
            let mut stopping = false;
            loop {
                tokio::select! {
                    biased;
                    Some(notice) = notices.recv() => match notice {
                        Notice::Preview(preview, respond) => {
                            let ok = !stopping && self.approve_command_changes(call, preview, control).await?;
                            let _ = respond.send(ok);
                        }
                        Notice::Committed(change, respond) => {
                            let saved = self.record_command_change(change);
                            let _ = respond.send(saved.is_ok());
                            saved?;
                        }
                    },
                    _ = control.wait_abort(), if !stopping => {
                        // Stop further writes, but do not drop the receipt channel:
                        // a completed atomic replace may still be awaiting its log entry.
                        cancelled.store(true, Ordering::Release);
                        stopping = true;
                    },
                    result = &mut dispatch => return Ok((!stopping).then_some(result)),
                }
            }
        }.await;
        ctx.exec_review = None;
        outcome
    }

    fn record_command_change(&mut self, change: PublishedChange) -> Result<()> {
        let path = change.path.to_string_lossy().to_string();
        let reason = match change.kind {
            ChangeKind::Create => "命令新建文件",
            ChangeKind::Modify => "命令修改文件",
            ChangeKind::Delete => "命令删除文件",
            ChangeKind::CreateDirectory | ChangeKind::RemoveDirectory => {
                self.emit(EventKind::CommandDirectoryChanged {
                    path,
                    created: matches!(change.kind, ChangeKind::CreateDirectory),
                })?;
                return Ok(());
            }
        };
        self.emit(EventKind::CheckpointCreated {
            checkpoint_id: change.checkpoint_id.context("命令文件变更缺少检查点")?,
            path,
            reason: reason.into(),
        })?;
        Ok(())
    }

    async fn approve_command_changes(
        &mut self,
        call: &ToolCall,
        preview: serde_json::Value,
        control: &RunControl,
    ) -> Result<bool> {
        let request_id = new_id("apr");
        let rx = control.register_approval(&request_id);
        let review = ToolCall {
            id: new_id("publish"),
            name: "publish_command".into(),
            arguments: json!({"command":call.arguments["command"],"source_call":call.id}),
        };
        if let Err(error) = self.emit(EventKind::ToolApprovalRequested {
            request_id: request_id.clone(),
            call: review,
            preview: Some(preview),
        }) {
            control.cancel_approval(&request_id);
            return Err(error);
        }
        if self
            .approval_forward
            .as_ref()
            .unwrap_or(&self.events_tx)
            .receiver_count()
            == 0
        {
            control.resolve_approval(&request_id, ApprovalDecision::Deny);
        }
        let decision = tokio::select! {
            biased;
            _=control.wait_abort()=>{control.cancel_approval(&request_id);ApprovalDecision::Deny}
            answer=rx=>answer.unwrap_or(ApprovalDecision::Deny),
        };
        let ok = decision == ApprovalDecision::AllowOnce && !control.is_aborted();
        self.emit(EventKind::ToolApprovalResolved {
            request_id,
            decision: if ok {
                ApprovalDecision::AllowOnce
            } else {
                ApprovalDecision::Deny
            },
        })?;
        Ok(ok)
    }
}

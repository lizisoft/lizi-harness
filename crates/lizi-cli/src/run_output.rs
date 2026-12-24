use lizi_protocol::{ApprovalDecision, EventKind, ExecutionMode, ToolCall, TraceEvent, TurnStatus};
use lizi_runtime::{RunControl, TurnOutcome};
use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;
use std::sync::mpsc;
use tokio::sync::broadcast;

fn prompt_for_approval(call: &ToolCall) -> io::Result<ApprovalDecision> {
    eprintln!("\nApproval requested for {} {}", call.name, call.arguments);
    loop {
        eprint!("Allow once [y], allow this tool for this run [a], or deny [N]? ");
        io::stderr().flush()?;
        let mut answer = String::new();
        if io::stdin().read_line(&mut answer)? == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "terminal input closed",
            ));
        }
        match answer.trim().to_ascii_lowercase().as_str() {
            "y" | "yes" => return Ok(ApprovalDecision::AllowOnce),
            "a" | "always" => return Ok(ApprovalDecision::AllowSession),
            "" | "n" | "no" => return Ok(ApprovalDecision::Deny),
            _ => eprintln!("Enter y, a, or n."),
        }
    }
}

fn approval_queue(control: RunControl) -> io::Result<mpsc::Sender<(String, ToolCall)>> {
    let (requests, pending) = mpsc::channel::<(String, ToolCall)>();

    // Keep terminal reads off the async runtime. A pending read must not hold up
    // event delivery or process shutdown once a run has ended.
    std::thread::Builder::new()
        .name("lizi-approvals".into())
        .spawn(move || {
            while let Ok((request_id, call)) = pending.recv() {
                match prompt_for_approval(&call) {
                    Ok(decision) => {
                        control.resolve_approval(&request_id, decision);
                    }
                    Err(error) => {
                        eprintln!("Approval unavailable for {}: {error}", call.name);
                        control.abort();
                        break;
                    }
                }
            }
        })?;
    Ok(requests)
}

pub(crate) async fn print_events(
    mut events: broadcast::Receiver<TraceEvent>,
    control: RunControl,
    mode: ExecutionMode,
) -> bool {
    let approvals = if mode == ExecutionMode::Ask && io::stdin().is_terminal() && io::stderr().is_terminal() {
        match approval_queue(control.clone()) {
            Ok(queue) => Some(queue),
            Err(error) => {
                eprintln!("Could not start terminal approvals: {error}");
                None
            }
        }
    } else {
        None
    };

    let mut approval_unavailable = false;
    loop {
        let event = match events.recv().await {
            Ok(event) => event,
            Err(broadcast::error::RecvError::Closed) => break,
            Err(broadcast::error::RecvError::Lagged(skipped)) => {
                eprintln!("Missed {skipped} events while displaying run progress.");
                if mode == ExecutionMode::Ask {
                    eprintln!("Stopping the run because an approval request may have been missed.");
                    control.abort();
                }
                continue;
            }
        };

        match event.kind {
            EventKind::ToolApprovalRequested { request_id, call } => {
                if let Some(queue) = &approvals {
                    if queue.send((request_id, call)).is_ok() {
                        continue;
                    }
                    eprintln!("Terminal approvals are no longer available.");
                    control.abort();
                } else {
                    eprintln!(
                        "Denied {} because interactive approval is unavailable. Run in a terminal to approve tools in Ask mode.",
                        call.name
                    );
                    control.resolve_approval(&request_id, ApprovalDecision::Deny);
                    approval_unavailable = true;
                }
            }
            EventKind::ToolCallStarted { call } => {
                println!("  [TOOL ->] {} {}", call.name, call.arguments);
            }
            EventKind::ToolCallCompleted { result } => {
                let status = if result.ok { "OK" } else { "ERR" };
                let trunc = if result.truncated { " [ACI OFFLOADED]" } else { "" };
                println!(
                    "  [TOOL <-] {} {} ({}ms, {}B{})",
                    result.tool_name, status, result.duration_ms, result.total_bytes, trunc
                );
            }
            EventKind::CheckpointCreated {
                checkpoint_id, path, ..
            } => {
                println!("  [CHECKPOINT] {checkpoint_id} saved before mutating {path}");
            }
            EventKind::CompactionPerformed { dropped_messages, .. } => {
                println!("  [COMPACT] compacted {dropped_messages} older messages");
            }
            _ => {}
        }
    }
    approval_unavailable
}

pub(crate) fn print_outcome(outcome: &TurnOutcome, approval_unavailable: bool) -> ExitCode {
    let status = &outcome.status;
    let heading = if approval_unavailable {
        "Model Response (approval unavailable)"
    } else if matches!(status, TurnStatus::Verified | TurnStatus::Unverified) {
        "Final Answer"
    } else {
        "Run Details"
    };
    println!("\n--- {heading} ---\n{}\n", outcome.final_answer);
    println!(
        "Summary: session={} | status={status:?} | steps={} | in={} | cache_read={} ({:.0}%) | out={} | est_cost=${:.5}",
        outcome.session_id,
        outcome.steps,
        outcome.total_usage.total_input(),
        outcome.total_usage.cache_read_tokens,
        outcome.total_usage.cache_hit_ratio() * 100.0,
        outcome.total_usage.output_tokens,
        outcome.total_usage.estimated_cost_usd
    );

    match status {
        TurnStatus::Verified | TurnStatus::Unverified if approval_unavailable => {
            eprintln!("The run required approval for one or more tools.");
            ExitCode::from(5)
        }
        TurnStatus::Verified | TurnStatus::Unverified => ExitCode::SUCCESS,
        TurnStatus::VerificationFailed => {
            eprintln!("Verification failed.");
            if let Some(failure) = &outcome.verification_failure {
                eprintln!("{failure}");
            }
            ExitCode::from(3)
        }
        TurnStatus::BudgetExhausted => {
            eprintln!("The run reached its execution budget before completion.");
            ExitCode::from(4)
        }
        TurnStatus::Aborted => {
            eprintln!("The run was aborted.");
            ExitCode::from(130)
        }
        TurnStatus::Error => {
            eprintln!("The run stopped because of a runtime error.");
            ExitCode::FAILURE
        }
    }
}

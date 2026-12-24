mod run_output;

use anyhow::{anyhow, Result};
use clap::{Parser, Subcommand, ValueEnum};
use lizi_llm::{AnthropicProvider, LlmProvider, MockProvider, OpenAiCompatProvider};
use lizi_protocol::{EventKind, ExecutionMode};
use lizi_runtime::{rewind_session, BudgetConfig, LiziRuntime, RunControl, TurnOptions};
use lizi_sandbox::{build_sandbox, SandboxPolicy};
use lizi_store::EventStore;
use lizi_tools::ToolRegistry;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

#[derive(Parser)]
#[command(
    name = "lizi",
    version,
    about = "Lizi Harness (栗子 Harness) — Personal Rust Agent Workbench"
)]
struct Cli {
    /// Workspace directory (defaults to current directory)
    #[arg(long, global = true, default_value = ".")]
    workspace: PathBuf,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Clone, Copy, ValueEnum)]
enum RunMode {
    Ask,
    Plan,
    Auto,
}

impl From<RunMode> for ExecutionMode {
    fn from(mode: RunMode) -> Self {
        match mode {
            RunMode::Ask => Self::Ask,
            RunMode::Plan => Self::Plan,
            RunMode::Auto => Self::Auto,
        }
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum MapMode { On, Off }

impl MapMode {
    fn enabled(self) -> bool { matches!(self, Self::On) }
}

#[derive(Subcommand)]
enum Commands {
    /// Launch the local Web Studio
    Ui {
        #[arg(long, default_value_t = 7860)]
        port: u16,
    },
    /// Run a coding/agent task inside Lizi Runtime and persist its immutable event trace
    Run {
        prompt: String,
        #[arg(long, default_value = "mock", env = "LIZI_PROVIDER")]
        provider: String,
        #[arg(long, default_value = "lizi-mock-v1", env = "LIZI_MODEL")]
        model: String,
        #[arg(long, env = "LIZI_API_BASE")]
        api_base: Option<String>,
        #[arg(long, env = "LIZI_API_KEY", hide_env_values = true)]
        api_key: Option<String>,
        #[arg(long, default_value_t = 16)]
        max_steps: usize,
        /// Override the workspace execution mode for this run
        #[arg(long, value_enum)]
        mode: Option<RunMode>,
        /// Override project symbol context.
        #[arg(long, value_enum)]
        repo_map: Option<MapMode>,
        /// Optional pinned constraints that survive context compaction
        #[arg(long = "pin")]
        pins: Vec<String>,
        /// Resume an existing or forked session ID
        #[arg(long)]
        session: Option<String>,
    },
    /// List recorded sessions in the workspace EventStore
    Sessions,
    /// Replay the full immutable event timeline of a session
    Replay { session_id: String },
    /// Time-travel fork a session from a specific event_id (or its latest event)
    Fork {
        session_id: String,
        #[arg(long)]
        from: Option<String>,
    },
    /// Rewind a file mutation using a recorded checkpoint ID
    Rewind {
        session_id: String,
        checkpoint_id: String,
    },
}

fn build_provider(
    provider: &str,
    model: &str,
    api_base: Option<String>,
    api_key: Option<String>,
) -> Result<Arc<dyn LlmProvider>> {
    match provider.to_lowercase().as_str() {
        "mock" => Ok(Arc::new(MockProvider::new(model))),
        "openai" | "openai_compat" | "deepseek" | "openrouter" | "ollama" => {
            let (default_base, var) = match provider.to_ascii_lowercase().as_str() {
                "deepseek" => ("https://api.deepseek.com/v1", Some("DEEPSEEK_API_KEY")),
                "openrouter" => ("https://openrouter.ai/api/v1", Some("OPENROUTER_API_KEY")),
                "ollama" => ("http://127.0.0.1:11434/v1", None),
                _ => ("https://api.openai.com/v1", Some("OPENAI_API_KEY")),
            };
            let base = api_base.unwrap_or_else(|| default_base.to_owned());
            let key = api_key
                .or_else(|| var.and_then(|name|std::env::var(name).ok()))
                .unwrap_or_default();
            if key.is_empty() && var.is_some() {
                return Err(anyhow!(
                    "missing API key: set LIZI_API_KEY or the selected provider’s key"
                ));
            }
            Ok(Arc::new(OpenAiCompatProvider::new(base, key, model)))
        }
        "anthropic" | "claude" => {
            let base = api_base.unwrap_or_else(|| "https://api.anthropic.com".to_string());
            let key = api_key
                .or_else(|| std::env::var("ANTHROPIC_API_KEY").ok())
                .ok_or_else(|| anyhow!("missing Anthropic API key: set LIZI_API_KEY or ANTHROPIC_API_KEY"))?;
            Ok(Arc::new(AnthropicProvider::new(base, key, model)))
        }
        other => Err(anyhow!(
            "unsupported provider '{}' (choose: mock | openai | anthropic)",
            other
        )),
    }
}

#[tokio::main]
async fn main() -> Result<ExitCode> {
    let cli = Cli::parse();
    let workspace = cli
        .workspace
        .canonicalize()
        .unwrap_or_else(|_| cli.workspace.clone());
    let store = EventStore::default_in_workspace(&workspace)?;

    match cli.command {
        Commands::Ui { port } => {
            lizi_web::serve(workspace, port).await?;
        }
        Commands::Run {
            prompt,
            provider,
            model,
            api_base,
            api_key,
            max_steps,
            mode,
            repo_map,
            pins,
            session,
        } => {
            let cfg = store.load_config();
            let llm = build_provider(&provider, &model, api_base, api_key)?;
            let policy = SandboxPolicy::default_for_workspace(&workspace)?;
            let sandbox = build_sandbox(cfg.sandbox_mode, policy);
            let mut tools = ToolRegistry::with_core_tools();
            for note in tools.register_mcp_servers(&cfg.mcp_servers).await {
                println!("  [MCP] {note}");
            }
            let tools = Arc::new(tools);
            let budget = BudgetConfig {
                max_steps,
                ..BudgetConfig::default()
            };

            let mut runtime = if let Some(sid) = session {
                LiziRuntime::resume(sid, store.clone(), llm, tools, sandbox, budget, None)?
            } else {
                LiziRuntime::start_new(
                    workspace.clone(),
                    store.clone(),
                    llm,
                    tools,
                    sandbox,
                    budget,
                    None,
                )?
            }
            .with_repo_map(repo_map.map_or(cfg.repo_map_enabled, MapMode::enabled));

            for p in pins {
                runtime.pin_constraint(p)?;
            }

            let verify_command = (!cfg.auto_verify_command.trim().is_empty())
                .then(|| cfg.auto_verify_command.trim().to_string());
            let turn_opts = TurnOptions {
                reasoning_effort: cfg.reasoning_effort,
                execution_mode: mode.map_or(cfg.execution_mode, ExecutionMode::from),
                images: Vec::new(),
                verify_command,
            };

            println!("=== Lizi Harness Run (session: {}) ===", runtime.session_id);
            let control = RunControl::new();
            let mut events = tokio::spawn(run_output::print_events(
                runtime.subscribe(),
                control.clone(),
                turn_opts.execution_mode,
            ));
            let result = {
                let running = runtime.run_turn_with_control(prompt, turn_opts, control.clone());
                tokio::pin!(running);
                tokio::select! {
                    result = &mut running => result,
                    event_result = &mut events => {
                        control.abort();
                        running.await?;
                        event_result?;
                        return Err(anyhow!("run event channel closed before completion"));
                    }
                }
            };
            drop(runtime);
            let denied_without_terminal = events.await?;
            return Ok(run_output::print_outcome(&result?, denied_without_terminal));
        }

        Commands::Sessions => {
            let list = store.list_sessions()?;
            if list.is_empty() {
                println!("No sessions recorded in {:?}", workspace);
                return Ok(ExitCode::SUCCESS);
            }
            println!(
                "{:<18} {:<14} {:<18} {:>6} {:>6} {:>9}",
                "SESSION_ID", "PROVIDER", "MODEL", "EVENTS", "TOOLS", "CACHE_HIT"
            );
            for s in list {
                println!(
                    "{:<18} {:<14} {:<18} {:>6} {:>6} {:>8.0}%",
                    s.session_id,
                    s.provider,
                    s.model,
                    s.event_count,
                    s.tool_calls,
                    s.total_usage.cache_hit_ratio() * 100.0
                );
            }
        }

        Commands::Replay { session_id } => {
            let events = store.load_events(&session_id)?;
            println!("=== Trace Replay: {} ({} events) ===", session_id, events.len());
            for (idx, ev) in events.iter().enumerate() {
                let ts = ev.timestamp.format("%H:%M:%S%.3f");
                match &ev.kind {
                    EventKind::SessionStarted {
                        provider,
                        model,
                        forked_from,
                        ..
                    } => {
                        println!(
                            "{:>3}. [{}] {} START provider={} model={} forked={:?}",
                            idx + 1,
                            ts,
                            ev.event_id,
                            provider,
                            model,
                            forked_from
                        );
                    }
                    EventKind::ConstraintPinned { constraint } => {
                        println!("{:>3}. [{}] {} PIN   {}", idx + 1, ts, ev.event_id, constraint);
                    }
                    EventKind::UserMessage { content, .. } => {
                        println!("{:>3}. [{}] {} USER  {}", idx + 1, ts, ev.event_id, content);
                    }
                    EventKind::LlmRequestStarted {
                        step,
                        estimated_tokens,
                        prefix_hash,
                    } => {
                        println!(
                            "{:>3}. [{}] {} REQ   step={} est_tok={} prefix={}",
                            idx + 1,
                            ts,
                            ev.event_id,
                            step,
                            estimated_tokens,
                            &prefix_hash[..8]
                        );
                    }
                    EventKind::LlmResponse {
                        step,
                        content,
                        tool_calls,
                        usage,
                        latency_ms,
                        ..
                    } => {
                        println!(
                            "{:>3}. [{}] {} RESP  step={} tools={} latency={}ms cache_hit={:.0}% | {}",
                            idx + 1,
                            ts,
                            ev.event_id,
                            step,
                            tool_calls.len(),
                            latency_ms,
                            usage.cache_hit_ratio() * 100.0,
                            content.lines().next().unwrap_or("")
                        );
                    }
                    EventKind::ToolCallStarted { call } => {
                        println!(
                            "{:>3}. [{}] {} CALL  {} {}",
                            idx + 1,
                            ts,
                            ev.event_id,
                            call.name,
                            call.arguments
                        );
                    }
                    EventKind::ToolCallCompleted { result } => {
                        println!(
                            "{:>3}. [{}] {} RES   {} ok={} bytes={} truncated={}",
                            idx + 1,
                            ts,
                            ev.event_id,
                            result.tool_name,
                            result.ok,
                            result.total_bytes,
                            result.truncated
                        );
                    }
                    EventKind::CheckpointCreated {
                        checkpoint_id, path, ..
                    } => {
                        println!(
                            "{:>3}. [{}] {} CP    {} ({})",
                            idx + 1,
                            ts,
                            ev.event_id,
                            checkpoint_id,
                            path
                        );
                    }
                    EventKind::CheckpointRewound {
                        checkpoint_id,
                        restored_files,
                    } => {
                        println!(
                            "{:>3}. [{}] {} REW   {} restored={}",
                            idx + 1,
                            ts,
                            ev.event_id,
                            checkpoint_id,
                            restored_files
                        );
                    }
                    EventKind::TurnCompleted { steps, status, .. } => {
                        println!(
                            "{:>3}. [{}] {} DONE  status={:?} steps={}",
                            idx + 1,
                            ts,
                            ev.event_id,
                            status,
                            steps
                        );
                    }
                    EventKind::Error { message } => {
                        println!("{:>3}. [{}] {} ERR   {}", idx + 1, ts, ev.event_id, message);
                    }
                    other => {
                        println!("{:>3}. [{}] {} {:?}", idx + 1, ts, ev.event_id, other);
                    }
                }
            }
        }

        Commands::Fork { session_id, from } => {
            let (new_sid, head) = store.fork_session(&session_id, from.as_deref())?;
            println!(
                "Forked session {} -> {} (head event: {:?})",
                session_id, new_sid, head
            );
            println!("Continue with: lizi run \"<next prompt>\" --session {}", new_sid);
        }

        Commands::Rewind {
            session_id,
            checkpoint_id,
        } => {
            let restored = rewind_session(&store, &session_id, &checkpoint_id)?;
            println!(
                "Rewound checkpoint {} (restored {} file(s)).",
                checkpoint_id, restored
            );
        }
    }

    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod cli_tests {
    use super::*;
    #[test]
    fn repo_map_override_is_explicit() {
        let parsed = Cli::try_parse_from(["lizi", "run", "hello", "--repo-map", "off"]).unwrap();
        assert!(matches!(
            parsed.command,
            Commands::Run {
                repo_map: Some(MapMode::Off),
                ..
            }
        ));
    }
}

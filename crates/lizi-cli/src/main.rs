mod build_info;
mod run_output;

use anyhow::{anyhow, Result};
use clap::{Parser, Subcommand, ValueEnum};
use lizi_llm::{
    AnthropicProvider, LlmProvider, MockProvider, ModelCapabilities, OpenAiCompatProvider,
    OpenAiResponsesProvider,
};
use lizi_protocol::{EventKind, ExecutionMode};
use lizi_runtime::{rewind_session, BudgetConfig, LiziRuntime, RunControl, TurnOptions};
use lizi_runtime::{AutonomyConfig, AutonomyMode};
use lizi_sandbox::{build_sandbox, ProcessManager, SandboxPolicy};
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
enum MapMode {
    On,
    Off,
}

impl MapMode {
    fn enabled(self) -> bool {
        matches!(self, Self::On)
    }
}

#[derive(Clone, Copy, ValueEnum)]
enum AutonomyChoice {
    Basic,
    Adaptive,
    Direct,
}

#[derive(clap::Args, Default)]
struct ModelOptions {
    /// Query this provider's metadata before constructing the request.
    #[arg(long)]
    discover_limits: bool,
    /// Set the context window, including room for output on compatible APIs.
    #[arg(long)]
    context_window: Option<usize>,
    /// Explicit upper bound for generated tokens.
    #[arg(long)]
    max_output_tokens: Option<u64>,
    /// Allow same-endpoint Chat fallback only if Responses is unavailable.
    #[arg(long)]
    allow_chat_fallback: bool,
    /// Model effort (off, low, medium, high, xhigh, max)
    #[arg(long)]
    reasoning_effort: Option<String>,
    /// Optional same-provider model for delegated work.
    #[arg(long)]
    worker_model: Option<String>,
}

impl ModelOptions {
    async fn hints(
        &self,
        provider: &str,
        base: &str,
        key: &str,
        model: &str,
    ) -> Result<ModelCapabilities> {
        let mut caps = lizi_llm::model_capabilities(provider, base, model);
        if self.discover_limits {
            let detail = lizi_llm::fetch_remote_model_detail(provider, base, key, model).await?;
            if detail.id != model {
                return Err(anyhow!("模型编号不一致，未采用返回的能力。"));
            }
            let mut reported = detail.capabilities;
            if reported.reasoning_levels.is_none() {
                reported.reasoning_levels = caps.reasoning_levels;
            }
            caps = reported;
        }
        if let Some(n) = self.context_window {
            caps.context_window = Some(n);
        }
        if let Some(n) = self.max_output_tokens {
            caps.max_output_tokens = Some(n);
        }
        if caps
            .context_window
            .is_some_and(|n| !(1..=1_000_000_000).contains(&n))
            || caps
                .max_output_tokens
                .is_some_and(|n| !(1..=1_000_000_000).contains(&n))
        {
            return Err(anyhow!("模型窗口与输出上限须为有效正整数。"));
        }
        Ok(caps)
    }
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
        prompt: Option<String>,
        /// Continue the last interrupted turn in --session. Never blindly resend a write.
        #[arg(long, requires = "session", conflicts_with = "prompt")]
        continue_turn: bool,
        /// Use host permissions for commands and extensions in this run only.
        #[arg(long)]
        trusted_local: bool,
        #[arg(long, default_value = "mock", env = "LIZI_PROVIDER")]
        provider: String,
        #[arg(long, default_value = "lizi-mock-v1", env = "LIZI_MODEL")]
        model: String,
        #[arg(long, env = "LIZI_API_BASE")]
        api_base: Option<String>,
        #[arg(long, env = "LIZI_API_KEY", hide_env_values = true)]
        api_key: Option<String>,
        /// Hard upper limit. The adaptive runtime never increases it.
        #[arg(long)]
        max_steps: Option<usize>,
        /// Stop when the estimated cumulative cost reaches the budget.
        #[arg(long)]
        max_cost_usd: Option<f64>,
        #[arg(long, value_enum)]
        autonomy: Option<AutonomyChoice>,
        #[command(flatten)]
        options: ModelOptions,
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

async fn build_provider(
    options: &ModelOptions,
    provider: &str,
    model: &str,
    api_base: Option<String>,
    api_key: Option<String>,
) -> Result<Arc<dyn LlmProvider>> {
    match provider.to_lowercase().as_str() {
        "mock" => Ok(Arc::new(MockProvider::new(model))),
        "openai" | "openai_compat" | "openai_responses" | "responses" | "deepseek" | "openrouter" | "ollama" => {
            let (default_base, var) = match provider.to_ascii_lowercase().as_str() {
                "deepseek" => ("https://api.deepseek.com/v1", Some("DEEPSEEK_API_KEY")),
                "openrouter" => ("https://openrouter.ai/api/v1", Some("OPENROUTER_API_KEY")),
                "ollama" => ("http://127.0.0.1:11434/v1", None),
                _ => ("https://api.openai.com/v1", Some("OPENAI_API_KEY")),
            };
            let base = api_base.unwrap_or_else(|| default_base.to_owned());
            let key = api_key
                .or_else(|| var.and_then(|name| std::env::var(name).ok()))
                .unwrap_or_default();
            if key.is_empty() && var.is_some() {
                return Err(anyhow!(
                    "missing API key: set LIZI_API_KEY or the selected provider’s key"
                ));
            }
            let caps=options.hints(provider,&base,&key,model).await?;
            if caps.api==lizi_llm::ModelApi::Responses {
                Ok(Arc::new(OpenAiResponsesProvider::new(base,key,model).with_capabilities(caps).with_chat_fallback(options.allow_chat_fallback)))
            } else {
                Ok(Arc::new(OpenAiCompatProvider::new(base,key,model).with_capabilities(caps)))
            }
        }
        "anthropic" | "claude" => {
            let base = api_base.unwrap_or_else(|| "https://api.anthropic.com".to_string());
            let key = api_key
                .or_else(|| std::env::var("ANTHROPIC_API_KEY").ok())
                .ok_or_else(|| {
                    anyhow!("missing Anthropic API key: set LIZI_API_KEY or ANTHROPIC_API_KEY")
                })?;
            let caps=options.hints(provider,&base,&key,model).await?;
            Ok(Arc::new(AnthropicProvider::new(base, key, model).with_capabilities(caps)))
        }
        other => Err(anyhow!(
            "unsupported provider '{}' (choose: mock | openai | openai_responses | anthropic | deepseek | openrouter | ollama)",
            other
        )),
    }
}

#[tokio::main]
async fn main() -> Result<ExitCode> {
    if let Some(result) = build_info::requested() {
        result?;
        return Ok(ExitCode::SUCCESS);
    }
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
            continue_turn,
            trusted_local,
            provider,
            model,
            api_base,
            api_key,
            max_steps,
            max_cost_usd,
            autonomy,
            options,
            mode,
            repo_map,
            pins,
            session,
        } => {
            let cfg = store.load_config();
            if !continue_turn && prompt.as_deref().is_none_or(|s| s.trim().is_empty()) {
                return Err(anyhow!(
                    "请提供任务内容，或指定 --session 和 --continue-turn。"
                ));
            }
            let mut tuning: AutonomyConfig =
                serde_json::from_value(cfg.autonomy.clone()).unwrap_or_default();
            if let Some(choice) = autonomy {
                tuning.mode = match choice {
                    AutonomyChoice::Basic => AutonomyMode::Basic,
                    AutonomyChoice::Adaptive => AutonomyMode::Adaptive,
                    AutonomyChoice::Direct => AutonomyMode::Direct,
                };
            }
            let max_steps = max_steps.unwrap_or(cfg.max_steps);
            let max_cost_usd = max_cost_usd.unwrap_or(cfg.max_cost_usd);
            if max_steps == 0 || !max_cost_usd.is_finite() || max_cost_usd <= 0. {
                return Err(anyhow!("步数和费用上限必须大于零。"));
            }
            let preset = lizi_tools::extensions::selected_preset(&workspace)?;
            let mut run_mode = mode.map_or(cfg.execution_mode, ExecutionMode::from);
            if preset.as_ref().is_some_and(|p| p.read_only) {
                run_mode = ExecutionMode::Plan;
            }
            let sandbox_mode = if trusted_local {
                eprintln!("本轮明确使用本机兼容模式，命令和扩展可访问本机文件和网络。");
                lizi_protocol::SandboxMode::TrustedLocal
            } else {
                lizi_protocol::SandboxMode::OsNative
            };
            let base_prompt = if tuning.mode == AutonomyMode::Direct {
                lizi_runtime::DIRECT_SYSTEM_PROMPT
            } else {
                lizi_runtime::DEFAULT_SYSTEM_PROMPT
            };
            let instruction=Some(format!("{}\nShell: {}. Use its syntax and relative paths. Sandbox: {sandbox_mode:?}. Use apply_patch for tracked edits.{}", base_prompt,lizi_sandbox::sandbox_shell_name(sandbox_mode),cfg.reply_language.instruction()));
            let instruction =
                instruction.map(|text| text + &preset.map(|p| p.prompt()).unwrap_or_default());
            let llm = build_provider(
                &options,
                &provider,
                &model,
                api_base.clone(),
                api_key.clone(),
            )
            .await?;
            let worker = if let Some(model) = options
                .worker_model
                .as_ref()
                .filter(|s| !s.trim().is_empty())
            {
                let nested = ModelOptions {
                    discover_limits: options.discover_limits,
                    allow_chat_fallback: options.allow_chat_fallback,
                    ..Default::default()
                };
                Some(build_provider(&nested, &provider, model, api_base, api_key).await?)
            } else {
                None
            };
            let caps = llm.capabilities();
            let effort = match options.reasoning_effort.as_deref() {
                Some(level) => serde_json::from_value(serde_json::json!(level))
                    .map_err(|_| anyhow!("未知推理强度。"))?,
                None => cfg.reasoning_effort,
            };
            let policy = SandboxPolicy::default_for_workspace(&workspace)?;
            let sandbox = build_sandbox(sandbox_mode, policy);
            let processes = Arc::new(ProcessManager::new());
            let mut tools = ToolRegistry::with_core_tools_and_processes(Arc::clone(&processes));
            if run_mode != ExecutionMode::Plan && !continue_turn && caps.tools != Some(false) {
                for note in tools
                    .register_project_mcp(&cfg.mcp_servers, &workspace, sandbox_mode)
                    .await
                {
                    println!("  [MCP] {note}");
                }
            }
            let tools = Arc::new(tools);
            let max_context_tokens = caps.prompt_budget(BudgetConfig::default().max_context_tokens);
            let budget = BudgetConfig {
                max_steps,
                max_cost_usd,
                max_context_tokens,
                max_inline_tool_bytes: if tuning.mode == AutonomyMode::Basic {
                    4096
                } else {
                    (max_context_tokens / 8).clamp(4096, 64000)
                },
            };

            let mut runtime = if let Some(sid) = session {
                if store
                    .load_meta(&sid)
                    .is_some_and(|m| m.kind != lizi_protocol::SessionKind::Chat)
                {
                    return Err(anyhow!("不能将内部任务当作普通对话运行。"));
                }
                LiziRuntime::resume(sid, store.clone(), llm, tools, sandbox, budget, instruction)?
            } else {
                LiziRuntime::start_new(
                    workspace.clone(),
                    store.clone(),
                    llm,
                    tools,
                    sandbox,
                    budget,
                    instruction,
                )?
            }
            .with_autonomy(tuning)
            .with_repo_map(repo_map.map_or(cfg.repo_map_enabled, MapMode::enabled));
            if let Some(provider) = worker {
                runtime = runtime.with_worker_provider(provider);
            }

            for p in pins {
                runtime.pin_constraint(p)?;
            }

            let verify_command = (!cfg.auto_verify_command.trim().is_empty())
                .then(|| cfg.auto_verify_command.trim().to_string());
            let turn_opts = TurnOptions {
                reasoning_effort: effort,
                execution_mode: run_mode,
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
                let running = async {
                    if continue_turn {
                        runtime
                            .continue_turn_with_control(turn_opts, control.clone())
                            .await
                    } else {
                        runtime
                            .run_turn_with_control(
                                prompt.unwrap_or_default(),
                                turn_opts,
                                control.clone(),
                            )
                            .await
                    }
                };
                tokio::pin!(running);
                tokio::select! {
                    result = &mut running => result,
                    Ok(()) = tokio::signal::ctrl_c() => {
                        control.abort();
                        running.await
                    }
                    event_result = &mut events => {
                        control.abort();
                        let result = running.await;
                        processes.shutdown().await?;
                        result?;
                        event_result?;
                        return Err(anyhow!("run event channel closed before completion"));
                    }
                }
            };
            drop(runtime);
            processes.shutdown().await?;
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
            println!(
                "=== Trace Replay: {} ({} events) ===",
                session_id,
                events.len()
            );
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
                        println!(
                            "{:>3}. [{}] {} PIN   {}",
                            idx + 1,
                            ts,
                            ev.event_id,
                            constraint
                        );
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
                        checkpoint_id,
                        path,
                        ..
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
            println!(
                "Continue with: lizi run \"<next prompt>\" --session {}",
                new_sid
            );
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

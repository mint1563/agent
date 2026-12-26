mod agent;
mod config;
mod guardrails;
mod ollama;
mod storage;
mod tools;

use agent::council::{self, CouncilConfig};
use agent::loop_runner::AgentRunner;
use anyhow::Result;
use clap::{Parser, Subcommand};
use config::AppConfig;
use guardrails::approval::ApprovalMode;
use guardrails::policy::PolicyEngine;
use ollama::client::OllamaClient;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use storage::council_log::CouncilLogStore;
use tools::registry::ToolRegistry;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(name = "ollama-agent-rs")]
struct Cli {
    #[arg(short, long, default_value = "config.toml")]
    config: PathBuf,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// List locally available Ollama models
    Models,
    /// Run the agent on a task
    Run {
        task: String,
        #[arg(long, default_value_t = false)]
        allow_shell: bool,
        #[arg(long, default_value_t = false)]
        council: bool,
        #[arg(long, default_value_t = false)]
        apply: bool,
    },
    /// Inspect saved council meeting logs
    Logs {
        #[command(subcommand)]
        action: LogCommands,
    },
}

#[derive(Subcommand)]
enum LogCommands {
    List,
    Show { id: String },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    let cfg = AppConfig::load(&cli.config)?;
    let client = OllamaClient::new(&cfg.ollama.base_url, cfg.ollama.timeout_secs)?;

    match cli.command {
        Commands::Models => {
            let models = client.list_models().await?;
            for m in models {
                println!("{m}");
            }
        }
        Commands::Run {
            task,
            allow_shell,
            council,
            apply,
        } => {
            let policy = PolicyEngine::new(&cfg.agent.workspace_dir, &cfg.guardrails)?;
            let approval = if !cfg.agent.require_shell_approval || allow_shell {
                ApprovalMode::Prompt
            } else {
                ApprovalMode::Deny
            };
            let registry = ToolRegistry::new(policy.clone(), approval);

            if council || cfg.council.enabled {
                let workspace_ctx = build_workspace_context(policy.workspace_root());
                let c_cfg = CouncilConfig {
                    rounds: cfg.council.rounds,
                    planner_model: cfg
                        .council
                        .planner_model
                        .clone()
                        .unwrap_or_else(|| cfg.ollama.model.clone()),
                    reviewer_model: cfg
                        .council
                        .reviewer_model
                        .clone()
                        .unwrap_or_else(|| cfg.ollama.model.clone()),
                    executor_model: cfg
                        .council
                        .executor_model
                        .clone()
                        .unwrap_or_else(|| cfg.ollama.model.clone()),
                    temperature: cfg.ollama.temperature,
                    planner_prompt: council::load_prompt_or_default(
                        &cfg.council.planner_prompt_path,
                        "You are a concise planner.",
                    ),
                    reviewer_prompt: council::load_prompt_or_default(
                        &cfg.council.reviewer_prompt_path,
                        "Review the plan. Start with APPROVED if good.",
                    ),
                    executor_prompt: council::load_prompt_or_default(
                        &cfg.council.executor_prompt_path,
                        "Summarize the final answer in Japanese.",
                    ),
                };

                let meeting_id = CouncilLogStore::new_id();
                let created_at = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();

                let mut log = council::run_council_with_log(
                    &client,
                    &c_cfg,
                    &workspace_ctx,
                    &task,
                    &meeting_id,
                    created_at,
                )
                .await?;

                log.proposals =
                    council::apply_proposals_from_text(&registry, apply, &log.final_summary);

                let store = CouncilLogStore::new(&cfg.storage.db_path)?;
                let saved_dir = store.save(&log)?;

                println!("{}", log.final_summary);
                println!("\n[meeting log saved: {}]", saved_dir.display());
            } else {
                let runner = AgentRunner::new(cfg, client, registry);
                let result = runner.run(&task).await?;
                println!("{result}");
            }
        }
        Commands::Logs { action } => {
            let store = CouncilLogStore::new(&cfg.storage.db_path)?;
            match action {
                LogCommands::List => {
                    for id in store.list_ids()? {
                        println!("{id}");
                    }
                }
                LogCommands::Show { id } => {
                    println!("{}", store.load_markdown(&id)?);
                }
            }
        }
    }

    Ok(())
}

fn build_workspace_context(root: &Path) -> String {
    let cargo = std::fs::read_to_string(root.join("Cargo.toml"))
        .unwrap_or_default()
        .lines()
        .take(40)
        .collect::<Vec<_>>()
        .join("\n");
    format!("Cargo.toml (head):\n{cargo}")
}

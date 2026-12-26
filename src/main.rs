mod agent;
mod config;
mod guardrails;
mod ollama;
mod tools;

use agent::loop_runner::AgentRunner;
use anyhow::Result;
use clap::{Parser, Subcommand};
use config::AppConfig;
use guardrails::policy::PolicyEngine;
use ollama::client::OllamaClient;
use std::path::PathBuf;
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
    Run { task: String },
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
        Commands::Run { task } => {
            let policy = PolicyEngine::new(&cfg.agent.workspace_dir, &cfg.guardrails)?;
            let registry = ToolRegistry::new(policy);
            let runner = AgentRunner::new(cfg, client, registry);

            let result = runner.run(&task).await?;
            println!("{result}");
        }
    }

    Ok(())
}

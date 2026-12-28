mod agent;
mod config;
mod guardrails;
mod ollama;
mod storage;
mod tools;

use agent::council::{self, CouncilConfig};
use agent::loop_runner::AgentRunner;
use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use config::AppConfig;
use guardrails::approval::ApprovalMode;
use guardrails::policy::PolicyEngine;
use ollama::client::OllamaClient;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use storage::audit::AuditLogger;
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
        /// Disable live token streaming and print each turn after completion
        #[arg(long, default_value_t = false)]
        no_stream: bool,
    },
    /// Inspect or apply saved council meeting logs
    Logs {
        #[command(subcommand)]
        action: LogCommands,
    },
}

#[derive(Subcommand)]
enum LogCommands {
    /// List saved meeting IDs (newest first)
    List,
    /// Show a meeting log in Markdown (`latest` supported)
    Show {
        #[arg(default_value = "latest")]
        id: String,
    },
    /// Apply file edits / commands from a saved meeting (`latest` supported)
    Apply {
        #[arg(default_value = "latest")]
        id: String,
        #[arg(long, default_value_t = false)]
        allow_shell: bool,
        #[arg(long, default_value_t = false)]
        force: bool,
    },
}

fn resolve_approval_mode(require_shell_approval: bool, allow_shell: bool) -> ApprovalMode {
    match (require_shell_approval, allow_shell) {
        (true, false) => ApprovalMode::Deny,
        (true, true) => ApprovalMode::Prompt,
        (false, false) => ApprovalMode::Prompt,
        (false, true) => ApprovalMode::Allow,
    }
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
    let client = OllamaClient::with_stream_idle_timeout(
        &cfg.ollama.base_url,
        cfg.ollama.timeout_secs,
        cfg.ollama.stream_idle_timeout_secs,
    )?;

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
            no_stream,
        } => {
            let policy = PolicyEngine::new(&cfg.agent.workspace_dir, &cfg.guardrails)?;
            let approval = resolve_approval_mode(cfg.agent.require_shell_approval, allow_shell);
            let registry = ToolRegistry::new(policy.clone(), approval);
            let audit = AuditLogger::new(&cfg.storage.audit_log_path)?;
            let stream = !no_stream;

            if council || cfg.council.enabled {
                let workspace_ctx = build_workspace_context(&policy, &task);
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
                    options: cfg.ollama.model_options(),
                    stream,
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

                log.proposals = council::apply_proposals_from_text(
                    &registry,
                    Some(&audit),
                    apply,
                    &log.final_summary,
                )
                .await;

                if apply && !log.proposals.is_empty() {
                    println!("\n------------------------------------------------------------");
                    println!("[Applied Proposals]");
                    println!("------------------------------------------------------------");
                    for p in &log.proposals {
                        println!(
                            "- [{}] {} (applied={}) -> {}",
                            p.kind, p.target, p.applied, p.result
                        );
                    }
                }

                let store = CouncilLogStore::new(&cfg.storage.db_path)?;
                let saved_dir = store.save(&log)?;

                println!("\n============================================================");
                println!("[meeting log saved: {}]", saved_dir.display());
                if !log.proposals.is_empty() && !apply {
                    println!(
                        "[{}件の未適用提案があります] 確認: `cargo run -- logs show {}` / 適用: `cargo run -- logs apply {}`",
                        log.proposals.len(),
                        log.id,
                        log.id
                    );
                }
                println!("============================================================");
            } else {
                let runner = AgentRunner::new(cfg, client, registry);
                let _ = runner.run(&task, stream).await?;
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
                LogCommands::Apply {
                    id,
                    allow_shell,
                    force,
                } => {
                    let mut log = store.load(&id)?;
                    if log.proposals.iter().any(|p| p.applied) && !force {
                        bail!(
                            "{} には適用済みの提案があります。再適用する場合は `--force` を付けてください。",
                            log.id
                        );
                    }

                    let policy = PolicyEngine::new(&cfg.agent.workspace_dir, &cfg.guardrails)?;
                    let approval =
                        resolve_approval_mode(cfg.agent.require_shell_approval, allow_shell);
                    let registry = ToolRegistry::new(policy, approval);
                    let audit = AuditLogger::new(&cfg.storage.audit_log_path)?;

                    let proposals = council::apply_proposals_from_text(
                        &registry,
                        Some(&audit),
                        true,
                        &log.final_summary,
                    )
                    .await;

                    if proposals.is_empty() {
                        println!(
                            "{} には適用可能な `file:` / `cmd` ブロックがありません。",
                            log.id
                        );
                    } else {
                        for p in &proposals {
                            println!(
                                "[{}] {} (applied={}) -> {}",
                                p.kind, p.target, p.applied, p.result
                            );
                        }
                        log.proposals = proposals;
                        let saved_dir = store.save(&log)?;
                        println!("[updated meeting log: {}]", saved_dir.display());
                    }
                }
            }
        }
    }

    Ok(())
}

fn build_workspace_context(policy: &PolicyEngine, task: &str) -> String {
    let root = policy.workspace_root();
    let mut files = Vec::new();
    collect_workspace_files(root, root, 0, &mut files);
    files.sort();

    let os_hint = if cfg!(target_os = "windows") {
        "windows (cmd.exe)"
    } else {
        std::env::consts::OS
    };

    let mut ctx = String::new();
    ctx.push_str(&format!("Runtime OS: {os_hint}\nWorkspace files:\n"));
    for f in files.iter().take(80) {
        ctx.push_str(&format!("- {f}\n"));
    }

    let cargo = std::fs::read_to_string(root.join("Cargo.toml"))
        .unwrap_or_default()
        .lines()
        .take(50)
        .collect::<Vec<_>>()
        .join("\n");
    if !cargo.is_empty() {
        ctx.push_str(&format!("\nCargo.toml (head):\n{cargo}\n"));
    }

    // タスク文字列で言及されている既存ファイル（最大3件・各150行まで）を添付
    let mut attached = 0usize;
    for rel in &files {
        if rel == "Cargo.toml" || attached >= 3 {
            continue;
        }
        let file_name = Path::new(rel)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        if task.contains(rel.as_str()) || (!file_name.is_empty() && task.contains(file_name)) {
            if let Ok(raw) = std::fs::read_to_string(root.join(rel)) {
                let snippet: String = raw.lines().take(150).collect::<Vec<_>>().join("\n");
                let masked = policy.mask_secrets(&snippet);
                ctx.push_str(&format!("\nFile `{rel}` (head):\n{masked}\n"));
                attached += 1;
            }
        }
    }

    ctx
}

fn collect_workspace_files(root: &Path, dir: &Path, depth: usize, out: &mut Vec<String>) {
    if depth > 3 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if matches!(name.as_str(), ".git" | "target" | "data")
            || (name.starts_with("project_bundle") && name.ends_with(".txt"))
            || (name.starts_with("apply_updates") && (name.ends_with(".sh") || name.ends_with(".ps1")))
        {
            continue;
        }
        if path.is_dir() {
            collect_workspace_files(root, &path, depth + 1, out);
        } else if let Ok(rel) = path.strip_prefix(root) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}

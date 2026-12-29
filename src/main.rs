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
use storage::audit::AuditLogger;
use storage::run_store::{self, RunStore};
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
        /// Run in single-agent tool-calling loop mode even if council.enabled = true
        #[arg(long, default_value_t = false)]
        no_council: bool,
        #[arg(long, default_value_t = false)]
        apply: bool,
        /// Disable live token streaming and print each turn after completion
        #[arg(long, default_value_t = false)]
        no_stream: bool,
    },
    /// Inspect, diff, apply, or rollback saved runs and legacy council logs
    Logs {
        #[command(subcommand)]
        action: LogCommands,
    },
}

#[derive(Subcommand)]
enum LogCommands {
    /// List saved runs and legacy meetings (newest first)
    List,
    /// Show a run summary / meeting log in Markdown (`latest` supported)
    Show {
        #[arg(default_value = "latest")]
        id: String,
    },
    /// Show unified diffs and proposed commands for a run (`latest` supported)
    Diff {
        #[arg(default_value = "latest")]
        id: String,
    },
    /// Apply file edits / commands from a saved run (`latest` supported)
    Apply {
        #[arg(default_value = "latest")]
        id: String,
        #[arg(long, default_value_t = false)]
        allow_shell: bool,
        #[arg(long, default_value_t = false)]
        force: bool,
    },
    /// Roll back applied file edits using pre-apply snapshots (`latest` supported)
    Rollback {
        #[arg(default_value = "latest")]
        id: String,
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
            no_council,
            apply,
            no_stream,
        } => {
            let policy = PolicyEngine::new(&cfg.agent.workspace_dir, &cfg.guardrails)?;
            let approval = resolve_approval_mode(cfg.agent.require_shell_approval, allow_shell);
            let registry = ToolRegistry::new(policy.clone(), approval);
            let audit = AuditLogger::new(&cfg.storage.audit_log_path)?;
            let store = RunStore::new(&cfg.storage.db_path)?;
            let stream = !no_stream;
            let use_council = !no_council && (council || cfg.council.enabled);

            if use_council {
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

                let mut meta =
                    store.create_run("council", &policy.workspace_root_display(), &task)?;

                let final_summary = match council::run_council_streaming(
                    &client,
                    &c_cfg,
                    &workspace_ctx,
                    &task,
                    &store,
                    &mut meta,
                )
                .await
                {
                    Ok(summary) => summary,
                    Err(err) => {
                        let saved_dir = store.fail_run(&mut meta, &format!("{err:#}"))?;
                        eprintln!(
                            "\n[partial run log saved (status=failed): {}]",
                            saved_dir.display()
                        );
                        return Err(err);
                    }
                };

                let raw_proposals = run_store::extract_raw_proposals(&final_summary);
                store.stage_proposals(&mut meta, &policy, raw_proposals)?;

                if apply && !meta.proposals.is_empty() {
                    println!("\n------------------------------------------------------------");
                    println!("[Applied Proposals]");
                    println!("------------------------------------------------------------");
                    let lines = store
                        .apply_run_proposals(&mut meta, &policy, &registry, Some(&audit), false)
                        .await?;
                    for line in lines {
                        println!("- {line}");
                    }
                }

                let saved_dir = store.complete_run(&mut meta, final_summary)?;

                println!("\n============================================================");
                println!("[run log saved: {}]", saved_dir.display());
                if !meta.proposals.is_empty() && !apply {
                    println!(
                        "[{}件の未適用提案があります]\n  ログ確認: `cargo run -- logs show {}`\n  差分確認: `cargo run -- logs diff {}`\n  提案適用: `cargo run -- logs apply {}`",
                        meta.proposals.len(),
                        meta.id,
                        meta.id,
                        meta.id
                    );
                }
                println!("============================================================");
            } else {
                let mut meta =
                    store.create_run("agent_loop", &policy.workspace_root_display(), &task)?;
                let runner = AgentRunner::new(cfg, client, registry);
                match runner
                    .run(&task, stream, &store, &mut meta, Some(&audit))
                    .await
                {
                    Ok(final_text) => {
                        let saved_dir = store.complete_run(&mut meta, final_text)?;
                        println!("\n============================================================");
                        println!("[run log saved: {}]", saved_dir.display());
                        println!("============================================================");
                    }
                    Err(err) => {
                        let saved_dir = store.fail_run(&mut meta, &format!("{err:#}"))?;
                        eprintln!(
                            "\n[partial run log saved (status=failed): {}]",
                            saved_dir.display()
                        );
                        return Err(err);
                    }
                }
            }
        }
        Commands::Logs { action } => {
            let store = RunStore::new(&cfg.storage.db_path)?;
            match action {
                LogCommands::List => {
                    let entries = store.list_entries()?;
                    if entries.is_empty() {
                        println!("保存されている実行ログはまだありません。");
                    } else {
                        for e in entries {
                            let task_preview: String =
                                e.task.replace('\n', " ").chars().take(48).collect();
                            println!(
                                "{:<20} [{:<9} | {:<10}] turns={:<2} proposals={}/{}  {}",
                                e.id,
                                e.status,
                                e.mode,
                                e.turn_count,
                                e.proposal_applied,
                                e.proposal_total,
                                task_preview
                            );
                        }
                    }
                }
                LogCommands::Show { id } => {
                    println!("{}", store.load_markdown(&id)?);
                }
                LogCommands::Diff { id } => {
                    let policy = PolicyEngine::new(&cfg.agent.workspace_dir, &cfg.guardrails)?;
                    print!("{}", store.render_diffs(&id, &policy)?);
                }
                LogCommands::Apply {
                    id,
                    allow_shell,
                    force,
                } => {
                    let policy = PolicyEngine::new(&cfg.agent.workspace_dir, &cfg.guardrails)?;
                    let approval =
                        resolve_approval_mode(cfg.agent.require_shell_approval, allow_shell);
                    let registry = ToolRegistry::new(policy.clone(), approval);
                    let audit = AuditLogger::new(&cfg.storage.audit_log_path)?;

                    let outcome = store
                        .apply_by_id(&id, &policy, &registry, Some(&audit), force)
                        .await?;
                    for line in &outcome.lines {
                        println!("{line}");
                    }
                    println!("[updated run log: {}]", outcome.saved_dir.display());
                }
                LogCommands::Rollback { id, force } => {
                    let policy = PolicyEngine::new(&cfg.agent.workspace_dir, &cfg.guardrails)?;
                    let audit = AuditLogger::new(&cfg.storage.audit_log_path)?;
                    let (saved_dir, lines) =
                        store.rollback_by_id(&id, &policy, Some(&audit), force)?;
                    for line in &lines {
                        println!("{line}");
                    }
                    println!("[updated run log: {}]", saved_dir.display());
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
            || ((name.starts_with("apply_updates") || name.starts_with("apply_phase"))
                && (name.ends_with(".sh") || name.ends_with(".ps1")))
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

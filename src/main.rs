mod agent;
mod config;
mod guardrails;
mod ollama;
mod storage;
mod tools;

use agent::council::{self, CouncilConfig};
use agent::loop_runner::AgentRunner;
use agent::prompt::default_system_prompt;
use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use config::AppConfig;
use guardrails::approval::ApprovalMode;
use guardrails::policy::{CommandDecision, PolicyEngine, WriteDecision};
use ollama::client::OllamaClient;
use std::path::{Path, PathBuf};
use storage::audit::AuditLogger;
use storage::retention::{self, PruneOptions};
use storage::run_store::{self, ProposalRecord, RunListEntry, RunStore};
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
    /// Inspect active 2-layer security seal & 3-tier command/file whitelist policy
    Policy {
        /// Dry-test how a shell command is classified across the 3 tiers without executing it
        #[arg(long)]
        check: Option<String>,
        /// Dry-test how a file write target path is classified across the 3 tiers
        #[arg(long)]
        check_write: Option<String>,
    },
    /// Run the agent on a new task, or resume an existing run with `--resume`
    Run {
        /// Task instruction (optional when `--resume` is specified)
        task: Option<String>,
        /// Resume an interrupted/failed run (`latest` or a specific `run-...` ID), or continue from a completed run
        #[arg(long)]
        resume: Option<String>,
        /// Explicitly allow whitelisted shell commands (kept for backward compatibility)
        #[arg(long, default_value_t = false)]
        allow_shell: bool,
        /// Block all shell command executions for this run
        #[arg(long, default_value_t = false)]
        deny_shell: bool,
        /// Prompt [y/N] before every whitelisted shell command (even Tier-1 commands)
        #[arg(long, default_value_t = false)]
        prompt_all: bool,
        /// Unattended mode: auto-run Tier-1 safe actions, auto-skip Tier-2 [y/N] actions, block Tier-3
        #[arg(long, default_value_t = false)]
        non_interactive: bool,
        #[arg(long, default_value_t = false)]
        council: bool,
        /// Run in single-agent tool-calling loop mode even if council.enabled = true
        #[arg(long, default_value_t = false)]
        no_council: bool,
        /// Force applying proposals even if agent.auto_apply = false
        #[arg(long, default_value_t = false)]
        apply: bool,
        /// Stage proposals and unified diffs only without applying them (overrides agent.auto_apply = true)
        #[arg(long, visible_alias = "no-apply", default_value_t = false)]
        dry_run: bool,
        /// Disable automatic self-fix retries when an applied command exits with non-zero code
        #[arg(long, default_value_t = false)]
        no_auto_fix: bool,
        /// Disable live token streaming and print each turn after completion
        #[arg(long, default_value_t = false)]
        no_stream: bool,
    },
    /// Shorthand to resume an interrupted/failed run (`latest` resumable run by default)
    Resume {
        #[arg(default_value = "latest")]
        id: String,
        /// Optional extra instruction to append when resuming
        #[arg(long)]
        note: Option<String>,
        #[arg(long, default_value_t = false)]
        allow_shell: bool,
        #[arg(long, default_value_t = false)]
        deny_shell: bool,
        #[arg(long, default_value_t = false)]
        non_interactive: bool,
        #[arg(long, default_value_t = false)]
        apply: bool,
        #[arg(long, visible_alias = "no-apply", default_value_t = false)]
        dry_run: bool,
        #[arg(long, default_value_t = false)]
        no_auto_fix: bool,
        #[arg(long, default_value_t = false)]
        no_stream: bool,
    },
    /// Inspect, search, diff, apply, rollback, or prune saved runs via SQLite index & run store
    Logs {
        #[command(subcommand)]
        action: LogCommands,
    },
}

#[derive(Subcommand)]
enum LogCommands {
    /// List saved runs from SQLite index (newest first)
    List {
        /// Filter by status (`completed`, `failed`, `running`, `legacy`)
        #[arg(long)]
        status: Option<String>,
        #[arg(long, default_value_t = 30)]
        limit: usize,
    },
    /// Search runs across tasks, target files, commands, and turn previews via SQLite
    Search {
        query: String,
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Show SQLite index statistics (`./data/agent.sqlite`)
    Stats,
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
        deny_shell: bool,
        #[arg(long, default_value_t = false)]
        prompt_all: bool,
        #[arg(long, default_value_t = false)]
        non_interactive: bool,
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
    /// Preview or delete old runs and backups based on retention policy (dry-run by default)
    Prune {
        /// Actually remove candidate directories and compact SQLite (omit for dry-run preview)
        #[arg(long, default_value_t = false)]
        execute: bool,
        /// Override max run generations to keep (0 = unlimited)
        #[arg(long)]
        keep_runs: Option<usize>,
        /// Override max age in days for runs and backups (0 = unlimited)
        #[arg(long)]
        max_age_days: Option<u64>,
        /// Override max backup folders to keep (0 = unlimited)
        #[arg(long)]
        keep_backups: Option<usize>,
        /// Also allow pruning runs with unapplied proposals
        #[arg(long, default_value_t = false)]
        include_unapplied: bool,
        /// Also allow pruning the latest failed resumable run
        #[arg(long, default_value_t = false)]
        include_failed: bool,
        /// Also apply retention policy to legacy `data/meetings/` logs
        #[arg(long, default_value_t = false)]
        include_legacy: bool,
        /// Skip SQLite VACUUM after pruning
        #[arg(long, default_value_t = false)]
        no_vacuum: bool,
    },
}

struct RunInvocation {
    task: Option<String>,
    resume_target: Option<String>,
    approval_mode: ApprovalMode,
    council: bool,
    no_council: bool,
    should_apply: bool,
    auto_fix_retries: usize,
    no_stream: bool,
}

fn resolve_approval_mode(
    cfg: &AppConfig,
    allow_shell: bool,
    deny_shell: bool,
    prompt_all: bool,
    non_interactive: bool,
) -> ApprovalMode {
    if deny_shell {
        return ApprovalMode::DenyShell;
    }
    if non_interactive {
        return ApprovalMode::AutoSafeNonInteractive;
    }
    if prompt_all {
        return ApprovalMode::PromptAll;
    }

    match cfg.agent.approval_policy.trim().to_ascii_lowercase().as_str() {
        "auto_safe" => ApprovalMode::AutoSafe,
        "non_interactive" => ApprovalMode::AutoSafeNonInteractive,
        "prompt" => ApprovalMode::PromptAll,
        "deny" => {
            if allow_shell {
                ApprovalMode::AutoSafe
            } else {
                ApprovalMode::DenyShell
            }
        }
        _ => ApprovalMode::AutoSafe,
    }
}

fn resolve_agent_home(config_path: &Path) -> PathBuf {
    config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf()
}

fn build_policy_engine(cfg: &AppConfig, config_path: &Path) -> Result<PolicyEngine> {
    let agent_home = resolve_agent_home(config_path);
    PolicyEngine::with_agent_home(
        &cfg.agent.workspace_dir,
        Some(agent_home.as_path()),
        Some(config_path),
        &cfg.guardrails,
    )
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

    if let Commands::Policy { check, check_write } = &cli.command {
        let policy = build_policy_engine(&cfg, &cli.config)?;
        print_policy_inspection(&policy, check.as_deref(), check_write.as_deref())?;
        return Ok(());
    }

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
        Commands::Policy { .. } => unreachable!(),
        Commands::Run {
            task,
            resume,
            allow_shell,
            deny_shell,
            prompt_all,
            non_interactive,
            council,
            no_council,
            apply,
            dry_run,
            no_auto_fix,
            no_stream,
        } => {
            let approval_mode = resolve_approval_mode(
                &cfg,
                allow_shell,
                deny_shell,
                prompt_all,
                non_interactive,
            );
            let should_apply = !dry_run && (apply || cfg.agent.auto_apply);
            let auto_fix_retries = if no_auto_fix || !should_apply {
                0
            } else {
                cfg.agent.auto_fix_retries.min(5)
            };

            execute_run_or_resume(
                &cfg,
                &cli.config,
                &client,
                RunInvocation {
                    task,
                    resume_target: resume,
                    approval_mode,
                    council,
                    no_council,
                    should_apply,
                    auto_fix_retries,
                    no_stream,
                },
            )
            .await?;
            maybe_run_auto_prune(&cfg);
        }
        Commands::Resume {
            id,
            note,
            allow_shell,
            deny_shell,
            non_interactive,
            apply,
            dry_run,
            no_auto_fix,
            no_stream,
        } => {
            let approval_mode =
                resolve_approval_mode(&cfg, allow_shell, deny_shell, false, non_interactive);
            let should_apply = !dry_run && (apply || cfg.agent.auto_apply);
            let auto_fix_retries = if no_auto_fix || !should_apply {
                0
            } else {
                cfg.agent.auto_fix_retries.min(5)
            };

            execute_run_or_resume(
                &cfg,
                &cli.config,
                &client,
                RunInvocation {
                    task: note,
                    resume_target: Some(id),
                    approval_mode,
                    council: false,
                    no_council: false,
                    should_apply,
                    auto_fix_retries,
                    no_stream,
                },
            )
            .await?;
            maybe_run_auto_prune(&cfg);
        }
        Commands::Logs { action } => match action {
            LogCommands::Prune {
                execute,
                keep_runs,
                max_age_days,
                keep_backups,
                include_unapplied,
                include_failed,
                include_legacy,
                no_vacuum,
            } => {
                {
                    let _ = RunStore::new(&cfg.storage.db_path)?;
                }

                let mut opts = PruneOptions::from_storage_config(&cfg.storage);
                if let Some(kr) = keep_runs {
                    opts.keep_runs = kr;
                }
                if let Some(days) = max_age_days {
                    opts.max_run_age_days = days;
                    opts.max_backup_age_days = days;
                }
                if let Some(kb) = keep_backups {
                    opts.keep_backups = kb;
                }
                if include_unapplied {
                    opts.protect_unapplied_runs = false;
                }
                if include_failed {
                    opts.include_failed = true;
                }
                if include_legacy {
                    opts.include_legacy = true;
                }
                if no_vacuum {
                    opts.vacuum = false;
                }

                let plan = retention::build_prune_plan(&cfg.storage, &opts)?;
                print!("{}", retention::render_prune_plan(&plan, &opts, execute));

                if execute && !plan.candidates.is_empty() {
                    let audit = AuditLogger::new(&cfg.storage.audit_log_path)?;
                    let summary =
                        retention::execute_prune(&plan, &cfg.storage, opts.vacuum, Some(&audit))?;
                    println!(
                        "\n[Prune Completed] runs_removed={}, backups_removed={}, legacy_removed={}, orphan_tasks_cleaned={}, vacuumed={}, freed={}",
                        summary.removed_runs,
                        summary.removed_backups,
                        summary.removed_legacy,
                        summary.orphan_tasks_removed,
                        summary.vacuumed,
                        retention::format_bytes(summary.freed_bytes)
                    );
                }
            }
            other_action => {
                let store = RunStore::new(&cfg.storage.db_path)?;
                match other_action {
                    LogCommands::List { status, limit } => {
                        let entries = store.list_entries(status.as_deref(), limit)?;
                        if entries.is_empty() {
                            println!("条件に一致する実行ログはありません。");
                        } else {
                            print_run_entries(&entries);
                        }
                    }
                    LogCommands::Search { query, limit } => {
                        let entries = store.search_entries(&query, limit)?;
                        if entries.is_empty() {
                            println!("`{query}` に一致する実行ログは見つかりませんでした。");
                        } else {
                            println!("[SQLite Search: `{query}` ({} hits)]", entries.len());
                            print_run_entries(&entries);
                        }
                    }
                    LogCommands::Stats => {
                        let s = store.db_stats()?;
                        println!("SQLite Index : {}", s.db_path);
                        println!("Tasks        : {}", s.tasks_total);
                        println!(
                            "Runs         : {} (completed={}, failed={}, running={}, legacy={})",
                            s.runs_total,
                            s.runs_completed,
                            s.runs_failed,
                            s.runs_running,
                            s.runs_legacy
                        );
                        println!("Steps/Turns  : {}", s.steps_total);
                        println!(
                            "Proposals    : {}/{} applied",
                            s.proposals_applied, s.proposals_total
                        );
                        println!("Artifacts    : {}", s.artifacts_total);
                    }
                    LogCommands::Show { id } => {
                        println!("{}", store.load_markdown(&id)?);
                    }
                    LogCommands::Diff { id } => {
                        let policy = build_policy_engine(&cfg, &cli.config)?;
                        print!("{}", store.render_diffs(&id, &policy)?);
                    }
                    LogCommands::Apply {
                        id,
                        allow_shell,
                        deny_shell,
                        prompt_all,
                        non_interactive,
                        force,
                    } => {
                        let policy = build_policy_engine(&cfg, &cli.config)?;
                        let approval = resolve_approval_mode(
                            &cfg,
                            allow_shell,
                            deny_shell,
                            prompt_all,
                            non_interactive,
                        );
                        let registry = ToolRegistry::with_shell_timeout(
                            policy.clone(),
                            approval,
                            cfg.agent.shell_timeout_secs,
                        );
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
                        let policy = build_policy_engine(&cfg, &cli.config)?;
                        let audit = AuditLogger::new(&cfg.storage.audit_log_path)?;
                        let (saved_dir, lines) =
                            store.rollback_by_id(&id, &policy, Some(&audit), force)?;
                        for line in &lines {
                            println!("{line}");
                        }
                        println!("[updated run log: {}]", saved_dir.display());
                    }
                    LogCommands::Prune { .. } => unreachable!(),
                }
            }
        },
    }

    Ok(())
}

fn print_policy_inspection(
    policy: &PolicyEngine,
    check_cmd: Option<&str>,
    check_write: Option<&str>,
) -> Result<()> {
    policy.verify_config_seal()?;
    let sum = policy.summary();

    if check_cmd.is_none() && check_write.is_none() {
        println!("=== Dual-Layer Security & 3-Tier Whitelist Policy ===");
        println!("Workspace Root : {}", sum.workspace_root);
        if let (Some(p), Some(h)) = (&sum.sealed_config_path, &sum.sealed_config_sha256) {
            println!("Layer-1 Config Seal : {p} (sha256={h})");
        }
        println!(
            "Layer-1 Immutable Write-Locked Roots ({} items):",
            sum.immutable_locked_paths.len()
        );
        for item in &sum.immutable_locked_paths {
            println!("  - {item}");
        }
        println!(
            "\nLayer-2 Effective Tier-1 Auto-Approved Whitelist ({} rules):",
            sum.tier1_auto_commands.len()
        );
        println!("  {}", sum.tier1_auto_commands.join(", "));
        println!(
            "\nLayer-2 Effective Tier-2 Manual-Approval [y/N] Whitelist ({} rules):",
            sum.tier2_prompt_commands.len()
        );
        println!("  {}", sum.tier2_prompt_commands.join(", "));
        println!(
            "\nTier-3 Immediate Block : All non-whitelisted commands (default-deny), hard denylist, shell operators (| > < ; $ % `), and outside-workspace paths."
        );
        if !sum.rejected_config_commands.is_empty() {
            println!("\n[Layer-2 Ceiling Warnings — Ignored/Demoted config.toml entries]:");
            for r in &sum.rejected_config_commands {
                println!("  ! {r}");
            }
        }
    }

    if let Some(cmd) = check_cmd {
        match policy.evaluate_command(cmd) {
            CommandDecision::AutoApproved { matched_rules } => {
                println!(
                    "[Command Check] `{cmd}`\n  -> TIER 1: AUTO-APPROVED (whitelist: {})",
                    matched_rules.join(", ")
                );
            }
            CommandDecision::NeedsApproval {
                reason,
                matched_rules,
            } => {
                println!(
                    "[Command Check] `{cmd}`\n  -> TIER 2: MANUAL APPROVAL [y/N] ({reason}; whitelist: {})",
                    matched_rules.join(", ")
                );
            }
            CommandDecision::Denied(reason) => {
                println!("[Command Check] `{cmd}`\n  -> TIER 3: BLOCKED IMMEDIATELY ({reason})");
            }
        }
    }

    if let Some(path) = check_write {
        match policy.evaluate_write(path, "") {
            Ok((resolved, WriteDecision::AutoApproved)) => {
                println!(
                    "[Write Check] `{path}` ({})\n  -> TIER 1: AUTO-APPROVED",
                    resolved.display()
                );
            }
            Ok((resolved, WriteDecision::NeedsApproval(reason))) => {
                println!(
                    "[Write Check] `{path}` ({})\n  -> TIER 2: MANUAL APPROVAL [y/N] ({reason})",
                    resolved.display()
                );
            }
            Err(err) => {
                println!("[Write Check] `{path}`\n  -> TIER 3: BLOCKED IMMEDIATELY ({err})");
            }
        }
    }

    Ok(())
}

fn maybe_run_auto_prune(cfg: &AppConfig) {
    if !cfg.storage.auto_prune {
        return;
    }
    let opts = PruneOptions::from_storage_config(&cfg.storage);
    if let Ok(plan) = retention::build_prune_plan(&cfg.storage, &opts) {
        if !plan.candidates.is_empty() {
            let audit = AuditLogger::new(&cfg.storage.audit_log_path).ok();
            if let Ok(summary) =
                retention::execute_prune(&plan, &cfg.storage, opts.vacuum, audit.as_ref())
            {
                println!(
                    "[Auto-Prune] removed runs={}, backups={}, freed={}",
                    summary.removed_runs,
                    summary.removed_backups,
                    retention::format_bytes(summary.freed_bytes)
                );
            }
        }
    }
}

fn print_run_entries(entries: &[RunListEntry]) {
    for e in entries {
        let task_preview: String = e.task.replace('\n', " ").chars().take(44).collect();
        let resume_tag = if e.resume_count > 0 {
            format!(" r={}", e.resume_count)
        } else {
            String::new()
        };
        println!(
            "{:<20} [{:<9} | {:<10}] turns={:<2} proposals={}/{}{}  {}",
            e.id,
            e.status,
            e.mode,
            e.turn_count,
            e.proposal_applied,
            e.proposal_total,
            resume_tag,
            task_preview
        );
    }
}

async fn execute_run_or_resume(
    cfg: &AppConfig,
    config_path: &Path,
    client: &OllamaClient,
    inv: RunInvocation,
) -> Result<()> {
    let policy = build_policy_engine(cfg, config_path)?;
    let registry = ToolRegistry::with_shell_timeout(
        policy.clone(),
        inv.approval_mode,
        cfg.agent.shell_timeout_secs,
    );
    let audit = AuditLogger::new(&cfg.storage.audit_log_path)?;
    let store = RunStore::new(&cfg.storage.db_path)?;
    let stream = !inv.no_stream;

    if let Some(target_arg) = inv.resume_target.as_deref() {
        let target_id = store.resolve_resume_target(target_arg)?;
        let mut target_meta = store.load_meta(&target_id)?;

        if target_meta.status == "completed" {
            let Some(followup_task) = inv.task.as_deref().map(str::trim).filter(|s| !s.is_empty())
            else {
                bail!(
                    "{} は既に完了しています (status=completed)。\n  未適用の提案を反映する場合: `cargo run -- logs apply {}`\n  結果を引き継いで追加指示を出す場合: `cargo run -- run --resume {} \"追加の指示\"`",
                    target_meta.id,
                    target_meta.id,
                    target_meta.id
                );
            };

            let use_council = if inv.no_council {
                false
            } else if inv.council {
                true
            } else {
                target_meta.mode == "council"
            };

            let prev_summary: String = target_meta.final_summary.chars().take(1500).collect();
            let combined_task = if prev_summary.trim().is_empty() {
                followup_task.to_string()
            } else {
                format!(
                    "{followup_task}\n\n[前回ラン ({}) の要約]:\n{prev_summary}",
                    target_meta.id
                )
            };

            let mode_str = if use_council { "council" } else { "agent_loop" };
            let mut child_meta = store.create_run_with_parent(
                mode_str,
                &policy.workspace_root_display(),
                &combined_task,
                Some(&target_meta.task_id),
                Some(&target_meta.id),
            )?;

            return run_with_meta(
                cfg,
                client,
                &policy,
                registry,
                &audit,
                &store,
                &mut child_meta,
                use_council,
                inv.should_apply,
                inv.auto_fix_retries,
                stream,
                false,
                None,
            )
            .await;
        }

        let extra_note = inv.task.as_deref();
        store.prepare_in_place_resume(&mut target_meta, extra_note)?;
        let use_council = target_meta.mode == "council";

        return run_with_meta(
            cfg,
            client,
            &policy,
            registry,
            &audit,
            &store,
            &mut target_meta,
            use_council,
            inv.should_apply,
            inv.auto_fix_retries,
            stream,
            true,
            extra_note,
        )
        .await;
    }

    let Some(task) = inv.task.filter(|s| !s.trim().is_empty()) else {
        bail!(
            "タスク文字列を指定するか、`--resume <RUN_ID|latest>`（または `cargo run -- resume`）を指定してください。"
        );
    };

    let use_council = !inv.no_council && (inv.council || cfg.council.enabled);
    let mode_str = if use_council { "council" } else { "agent_loop" };
    let mut meta = store.create_run(mode_str, &policy.workspace_root_display(), &task)?;

    run_with_meta(
        cfg,
        client,
        &policy,
        registry,
        &audit,
        &store,
        &mut meta,
        use_council,
        inv.should_apply,
        inv.auto_fix_retries,
        stream,
        false,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_with_meta(
    cfg: &AppConfig,
    client: &OllamaClient,
    policy: &PolicyEngine,
    registry: ToolRegistry,
    audit: &AuditLogger,
    store: &RunStore,
    meta: &mut run_store::RunMeta,
    use_council: bool,
    apply: bool,
    auto_fix_retries: usize,
    stream: bool,
    in_place_resume: bool,
    extra_note: Option<&str>,
) -> Result<()> {
    if use_council {
        let original_user_task = meta.task.clone();
        let root_task_id = meta.task_id.clone();

        execute_single_council_attempt(
            cfg,
            client,
            policy,
            &registry,
            audit,
            store,
            meta,
            apply,
            stream,
            in_place_resume,
        )
        .await?;

        if !apply || auto_fix_retries == 0 {
            return Ok(());
        }

        let mut latest_proposals = meta.proposals.clone();
        let mut prev_run_id = meta.id.clone();
        let mut touched_files: Vec<String> = latest_proposals
            .iter()
            .filter(|p| p.kind == "write_file" && p.applied)
            .map(|p| p.target.clone())
            .collect();

        for retry_idx in 1..=auto_fix_retries {
            // ポリシー拒否（Tier-3）やユーザーの [y/N] 拒否（applied=false）がある場合は自動リトライしない
            let has_blocked_or_rejected = latest_proposals
                .iter()
                .any(|p| !p.applied && p.status == "failed");
            if has_blocked_or_rejected {
                break;
            }

            let Some((failed_cmd, exit_code, error_snippet)) =
                find_shell_nonzero_exit(&latest_proposals)
            else {
                break;
            };

            println!("\n============================================================");
            println!(
                ">> [Auto-Fix {retry_idx}/{auto_fix_retries}] コマンドエラー (exit_code={exit_code}) を検知したため自動修正を実行します"
            );
            println!("   failed cmd: {failed_cmd}");
            println!("============================================================");

            let files_hint = if touched_files.is_empty() {
                String::new()
            } else {
                format!(
                    "\n関連ファイル（最新内容を確認して修正してください）: {}",
                    touched_files.join(", ")
                )
            };

            let fix_task = format!(
                "元のタスク:\n{original_user_task}\n{files_hint}\n\n直前の実行コマンド `{failed_cmd}` が exit_code: {exit_code} で失敗しました。エラー出力を確認し、必要なファイルを修正して再度コマンドを実行する案を出してください。\n\nエラー出力:\n{error_snippet}"
            );

            let mut fix_meta = store.create_run_with_parent(
                "council",
                &policy.workspace_root_display(),
                &fix_task,
                Some(&root_task_id),
                Some(&prev_run_id),
            )?;

            execute_single_council_attempt(
                cfg,
                client,
                policy,
                &registry,
                audit,
                store,
                &mut fix_meta,
                true,
                stream,
                false,
            )
            .await?;

            for p in &fix_meta.proposals {
                if p.kind == "write_file" && p.applied && !touched_files.contains(&p.target) {
                    touched_files.push(p.target.clone());
                }
            }
            prev_run_id = fix_meta.id.clone();
            latest_proposals = fix_meta.proposals;
        }
    } else {
        let task = meta.task.clone();
        let resume_cp = if in_place_resume {
            let workspace_str = cfg.agent.workspace_dir.display().to_string();
            let sys_prompt = default_system_prompt(&workspace_str);
            Some(store.load_or_reconstruct_agent_checkpoint(
                meta,
                &sys_prompt,
                cfg.agent.max_steps,
                extra_note,
            )?)
        } else {
            None
        };

        let runner = AgentRunner::new(cfg.clone(), client.clone(), registry);
        match runner
            .run(&task, stream, store, meta, Some(audit), resume_cp)
            .await
        {
            Ok(final_text) => {
                let saved_dir = store.complete_run(meta, final_text)?;
                println!("\n============================================================");
                println!("[run log saved: {}]", saved_dir.display());
                println!("============================================================");
            }
            Err(err) => {
                let saved_dir = store.fail_run(meta, &format!("{err:#}"))?;
                eprintln!(
                    "\n[partial run log & checkpoint saved (status=failed): {}]\n  再開コマンド: `cargo run -- resume {}`",
                    saved_dir.display(),
                    meta.id
                );
                return Err(err);
            }
        }
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn execute_single_council_attempt(
    cfg: &AppConfig,
    client: &OllamaClient,
    policy: &PolicyEngine,
    registry: &ToolRegistry,
    audit: &AuditLogger,
    store: &RunStore,
    meta: &mut run_store::RunMeta,
    apply: bool,
    stream: bool,
    in_place_resume: bool,
) -> Result<()> {
    let task = meta.task.clone();
    let workspace_ctx = build_workspace_context(policy, &task);
    let c_cfg = build_council_config(cfg, stream);
    let resume_cp = if in_place_resume {
        Some(store.load_or_reconstruct_council_checkpoint(
            meta,
            &workspace_ctx,
            c_cfg.rounds,
        )?)
    } else {
        None
    };

    let final_summary = match council::run_council_streaming(
        client,
        &c_cfg,
        &workspace_ctx,
        &task,
        store,
        meta,
        resume_cp,
    )
    .await
    {
        Ok(summary) => summary,
        Err(err) => {
            let saved_dir = store.fail_run(meta, &format!("{err:#}"))?;
            eprintln!(
                "\n[partial run log & checkpoint saved (status=failed): {}]\n  再開コマンド: `cargo run -- resume {}`",
                saved_dir.display(),
                meta.id
            );
            return Err(err);
        }
    };

    let raw_proposals = run_store::extract_raw_proposals(&final_summary);
    store.stage_proposals(meta, policy, raw_proposals)?;

    if apply && !meta.proposals.is_empty() {
        println!("\n------------------------------------------------------------");
        println!("[Applying Proposals via 3-Tier Whitelist Guardrails]");
        println!("------------------------------------------------------------");
        let lines = store
            .apply_run_proposals(meta, policy, registry, Some(audit), false)
            .await?;
        for line in lines {
            println!("- {line}");
        }
    }

    let saved_dir = store.complete_run(meta, final_summary)?;

    println!("\n============================================================");
    println!("[run log saved: {}]", saved_dir.display());
    if !meta.proposals.is_empty() && !apply {
        println!(
            "[{}件の未適用提案があります (dry-run)]\n  ログ確認: `cargo run -- logs show {}`\n  差分確認: `cargo run -- logs diff {}`\n  提案適用: `cargo run -- logs apply {}`",
            meta.proposals.len(),
            meta.id,
            meta.id,
            meta.id
        );
    }
    println!("============================================================");
    Ok(())
}

fn find_shell_nonzero_exit(proposals: &[ProposalRecord]) -> Option<(String, i32, String)> {
    for p in proposals {
        if p.kind != "run_shell" || !p.applied {
            continue;
        }
        let Some(first_line) = p.result.lines().next() else {
            continue;
        };
        let Some(code_str) = first_line.trim().strip_prefix("exit_code:") else {
            continue;
        };
        if let Ok(code) = code_str.trim().parse::<i32>() {
            if code != 0 {
                let snippet: String = p.result.chars().take(1600).collect();
                return Some((p.target.clone(), code, snippet));
            }
        }
    }
    None
}

fn build_council_config(cfg: &AppConfig, stream: bool) -> CouncilConfig {
    CouncilConfig {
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
    }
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
        if matches!(name.as_str(), ".git" | "target" | "data" | "old_update")
            || (name.starts_with("project_bundle") && name.ends_with(".txt"))
            || ((name.starts_with("apply_updates")
                || name.starts_with("apply_phase")
                || name.starts_with("apply_fence"))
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

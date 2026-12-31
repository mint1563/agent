use anyhow::Result;
use clap::Parser;
use ollama_agent_rs::agent::orchestrator::{
    build_policy_engine, execute_run_or_resume, maybe_run_auto_prune, RunInvocation,
};
use ollama_agent_rs::agent::swarm::{execute_swarm, SwarmInvocation};
use ollama_agent_rs::build_ollama_client;
use ollama_agent_rs::cli::{Cli, Commands, LogCommands};
use ollama_agent_rs::config::{AppConfig, SwarmConfig};
use ollama_agent_rs::guardrails::policy::{CommandDecision, PolicyEngine, WriteDecision};
use ollama_agent_rs::guardrails::scoped_tier1::ApprovalGrantStore;
use ollama_agent_rs::storage::audit::AuditLogger;
use ollama_agent_rs::storage::retention;
use ollama_agent_rs::storage::run_store::{RunListEntry, RunStore};
use ollama_agent_rs::tools::registry::ToolRegistry;
use std::path::Path;
use tracing_subscriber::EnvFilter;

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
        print_policy_inspection(
            &cfg.swarm,
            &policy,
            check.as_deref(),
            check_write.as_deref(),
        )?;
        return Ok(());
    }

    let client = build_ollama_client(&cfg)?;

    match cli.command {
        Commands::Models => {
            for m in client.list_models().await? {
                println!("{m}");
            }
        }
        Commands::Policy { .. } => unreachable!(),
        Commands::Run {
            task,
            resume,
            shell,
            council,
            no_council,
            swarm,
            once,
            max_workers,
            apply_opts,
            no_stream,
        } => {
            let use_swarm =
                resume.is_none() && (swarm || (cfg.swarm.enabled && !council && !no_council));

            if use_swarm {
                execute_swarm(
                    &cfg,
                    &cli.config,
                    &client,
                    SwarmInvocation {
                        initial_task: task,
                        approval_mode: shell.resolve_mode(&cfg),
                        dry_run: !apply_opts.should_apply(&cfg),
                        keep_alive: !once,
                        max_workers_override: max_workers,
                    },
                )
                .await?;
            } else {
                execute_run_or_resume(
                    &cfg,
                    &cli.config,
                    &client,
                    RunInvocation {
                        task,
                        resume_target: resume,
                        approval_mode: shell.resolve_mode(&cfg),
                        council,
                        no_council,
                        should_apply: apply_opts.should_apply(&cfg),
                        auto_fix_retries: apply_opts.auto_fix_retries(&cfg),
                        no_stream,
                    },
                )
                .await?;
            }
            maybe_run_auto_prune(&cfg);
        }
        Commands::Swarm {
            task,
            shell,
            dry_run,
            once,
            max_workers,
        } => {
            execute_swarm(
                &cfg,
                &cli.config,
                &client,
                SwarmInvocation {
                    initial_task: task,
                    approval_mode: shell.resolve_mode(&cfg),
                    dry_run,
                    keep_alive: !once,
                    max_workers_override: max_workers,
                },
            )
            .await?;
            maybe_run_auto_prune(&cfg);
        }
        Commands::Resume {
            id,
            note,
            shell,
            apply_opts,
            no_stream,
        } => {
            execute_run_or_resume(
                &cfg,
                &cli.config,
                &client,
                RunInvocation {
                    task: note,
                    resume_target: Some(id),
                    approval_mode: shell.resolve_mode(&cfg),
                    council: false,
                    no_council: false,
                    should_apply: apply_opts.should_apply(&cfg),
                    auto_fix_retries: apply_opts.auto_fix_retries(&cfg),
                    no_stream,
                },
            )
            .await?;
            maybe_run_auto_prune(&cfg);
        }
        Commands::Logs { action } => {
            handle_logs_command(&cfg, &cli.config, action).await?;
        }
    }

    Ok(())
}

async fn handle_logs_command(
    cfg: &AppConfig,
    config_path: &Path,
    action: LogCommands,
) -> Result<()> {
    if let LogCommands::Prune(prune_args) = action {
        {
            let _ = RunStore::new(&cfg.storage.db_path)?;
        }
        let opts = prune_args.to_prune_options(&cfg.storage);
        let plan = retention::build_prune_plan(&cfg.storage, &opts)?;
        print!(
            "{}",
            retention::render_prune_plan(&plan, &opts, prune_args.execute)
        );

        if prune_args.execute && !plan.candidates.is_empty() {
            let audit = AuditLogger::new(&cfg.storage.audit_log_path)?;
            let summary = retention::execute_prune(&plan, &cfg.storage, opts.vacuum, Some(&audit))?;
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
        return Ok(());
    }

    let store = RunStore::new(&cfg.storage.db_path)?;
    match action {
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
                s.runs_total, s.runs_completed, s.runs_failed, s.runs_running, s.runs_legacy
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
            let policy = build_policy_engine(cfg, config_path)?;
            print!("{}", store.render_diffs(&id, &policy)?);
        }
        LogCommands::Apply { id, shell, force } => {
            let policy = build_policy_engine(cfg, config_path)?;
            let approval = shell.resolve_mode(cfg);
            let registry = ToolRegistry::with_shell_timeout(
                policy.clone(),
                approval,
                cfg.agent.shell_timeout_secs,
            )?;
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
            let policy = build_policy_engine(cfg, config_path)?;
            let audit = AuditLogger::new(&cfg.storage.audit_log_path)?;
            let (saved_dir, lines) = store.rollback_by_id(&id, &policy, Some(&audit), force)?;
            for line in &lines {
                println!("{line}");
            }
            println!("[updated run log: {}]", saved_dir.display());
        }
        LogCommands::Prune(_) => unreachable!(),
    }

    Ok(())
}

fn print_policy_inspection(
    swarm_cfg: &SwarmConfig,
    policy: &PolicyEngine,
    check_cmd: Option<&str>,
    check_write: Option<&str>,
) -> Result<()> {
    policy.verify_config_seal()?;
    let sum = policy.summary();

    if check_cmd.is_none() && check_write.is_none() {
        println!("=== Dual-Layer Security & Scoped Tier-1 Demotion Policy ===");
        println!("Workspace Root : {}", sum.workspace_root);
        if let Ok(gs) = ApprovalGrantStore::default_outside_workspace(policy.workspace_root()) {
            let grant_count = gs
                .list_grants(Some(&sum.workspace_root), 10_000)
                .map(|v| v.len())
                .unwrap_or(0);
            println!(
                "Outside-WS Tier-1 Approval DB : {} (active Tier-1 grants: {})",
                gs.db_path_display(),
                grant_count
            );
        }
        println!(
            "Swarm Runtime  : workers={}..={}, ollama_concurrency={}, max_subtasks_per_goal={}",
            swarm_cfg.min_workers,
            swarm_cfg.max_workers,
            swarm_cfg.ollama_concurrency,
            swarm_cfg.max_subtasks_per_goal
        );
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
            "\nUnconditional Tier-1 (Pure Computation Only, {} OS commands):",
            sum.tier1_auto_commands.len()
        );
        if sum.tier1_auto_commands.is_empty() {
            println!("  eval_pure / `calc` block only (in-memory math & stats, zero I/O)");
        } else {
            println!("  {}", sum.tier1_auto_commands.join(", "));
        }
        println!(
            "\nConditional Tier-1 Demotion Rule:\n  Demoted ONLY for the exact approved (call_site_id + code_tree_sha256 + input_sha256) while unchanged."
        );
        println!(
            "\nLayer-2 Initial Tier-2 Manual-Approval [y/N] Whitelist ({} rules):",
            sum.tier2_prompt_commands.len()
        );
        println!("  {}", sum.tier2_prompt_commands.join(", "));
        println!(
            "\nTier-3 Immediate Block : All non-whitelisted commands (default-deny), hard denylist, shell operators (| > < ; $ % `), secret reads (.env/.git/.cargo/data), and outside-workspace paths."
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
                    "[Command Check] `{cmd}`\n  -> INITIAL TIER 2: MANUAL APPROVAL [y/N] ({reason}; whitelist: {})\n     (Demotes to Tier-1 at that call site once approved if code & input remain unchanged)",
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
                    "[Write Check] `{path}` ({})\n  -> INITIAL TIER 2: MANUAL APPROVAL [y/N] ({reason})",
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

use crate::config::{AppConfig, ApprovalPolicyConfig, StorageConfig};
use crate::guardrails::approval::ApprovalMode;
use crate::storage::retention::PruneOptions;
use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

#[derive(Parser)]
#[command(name = "ollama-agent-rs")]
pub struct Cli {
    #[arg(short, long, default_value = "config.toml")]
    pub config: PathBuf,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Args, Debug, Clone, Copy, Default)]
pub struct ShellApprovalArgs {
    /// Explicitly allow whitelisted shell commands (kept for backward compatibility)
    #[arg(long, default_value_t = false)]
    pub allow_shell: bool,
    /// Block all shell command executions for this run
    #[arg(long, default_value_t = false)]
    pub deny_shell: bool,
    /// Prompt [y/N] before every whitelisted shell command (even Tier-1 commands)
    #[arg(long, default_value_t = false)]
    pub prompt_all: bool,
    /// Unattended mode: auto-run Tier-1 safe actions, auto-skip Tier-2 [y/N] actions, block Tier-3
    #[arg(long, default_value_t = false)]
    pub non_interactive: bool,
}

impl ShellApprovalArgs {
    pub fn resolve_mode(self, cfg: &AppConfig) -> ApprovalMode {
        if self.deny_shell {
            return ApprovalMode::DenyShell;
        }
        if self.non_interactive {
            return ApprovalMode::AutoSafeNonInteractive;
        }
        if self.prompt_all {
            return ApprovalMode::PromptAll;
        }

        match cfg.agent.approval_policy {
            ApprovalPolicyConfig::AutoSafe => ApprovalMode::AutoSafe,
            ApprovalPolicyConfig::NonInteractive => ApprovalMode::AutoSafeNonInteractive,
            ApprovalPolicyConfig::Prompt => ApprovalMode::PromptAll,
            ApprovalPolicyConfig::Deny => {
                if self.allow_shell {
                    ApprovalMode::AutoSafe
                } else {
                    ApprovalMode::DenyShell
                }
            }
        }
    }
}

#[derive(Args, Debug, Clone, Copy, Default)]
pub struct ApplyControlArgs {
    /// Force applying proposals even if agent.auto_apply = false
    #[arg(long, default_value_t = false)]
    pub apply: bool,
    /// Stage proposals and unified diffs only without applying them (overrides agent.auto_apply = true)
    #[arg(long, visible_alias = "no-apply", default_value_t = false)]
    pub dry_run: bool,
    /// Disable automatic self-fix retries when an applied command exits with non-zero code
    #[arg(long, default_value_t = false)]
    pub no_auto_fix: bool,
}

impl ApplyControlArgs {
    pub fn should_apply(self, cfg: &AppConfig) -> bool {
        !self.dry_run && (self.apply || cfg.agent.auto_apply)
    }

    pub fn auto_fix_retries(self, cfg: &AppConfig) -> usize {
        if self.no_auto_fix || !self.should_apply(cfg) {
            0
        } else {
            cfg.agent.auto_fix_retries.min(5)
        }
    }
}

#[derive(Args, Debug, Clone)]
pub struct PruneArgs {
    /// Actually remove candidate directories and compact SQLite (omit for dry-run preview)
    #[arg(long, default_value_t = false)]
    pub execute: bool,
    /// Override max run generations to keep (0 = unlimited)
    #[arg(long)]
    pub keep_runs: Option<usize>,
    /// Override max age in days for runs and backups (0 = unlimited)
    #[arg(long)]
    pub max_age_days: Option<u64>,
    /// Override max backup folders to keep (0 = unlimited)
    #[arg(long)]
    pub keep_backups: Option<usize>,
    /// Also allow pruning runs with unapplied proposals
    #[arg(long, default_value_t = false)]
    pub include_unapplied: bool,
    /// Also allow pruning the latest failed resumable run
    #[arg(long, default_value_t = false)]
    pub include_failed: bool,
    /// Also apply retention policy to legacy `data/meetings/` logs
    #[arg(long, default_value_t = false)]
    pub include_legacy: bool,
    /// Skip SQLite VACUUM after pruning
    #[arg(long, default_value_t = false)]
    pub no_vacuum: bool,
}

impl PruneArgs {
    pub fn to_prune_options(&self, storage_cfg: &StorageConfig) -> PruneOptions {
        let mut opts = PruneOptions::from_storage_config(storage_cfg);
        if let Some(kr) = self.keep_runs {
            opts.keep_runs = kr;
        }
        if let Some(days) = self.max_age_days {
            opts.max_run_age_days = days;
            opts.max_backup_age_days = days;
        }
        if let Some(kb) = self.keep_backups {
            opts.keep_backups = kb;
        }
        if self.include_unapplied {
            opts.protect_unapplied_runs = false;
        }
        if self.include_failed {
            opts.include_failed = true;
        }
        if self.include_legacy {
            opts.include_legacy = true;
        }
        if self.no_vacuum {
            opts.vacuum = false;
        }
        opts
    }
}

#[derive(Subcommand)]
pub enum Commands {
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
        /// Task instruction (optional when `--resume` or `--swarm` is specified)
        task: Option<String>,
        /// Resume an interrupted/failed run (`latest` or a specific `run-...` ID), or continue from a completed run
        #[arg(long)]
        resume: Option<String>,
        #[command(flatten)]
        shell: ShellApprovalArgs,
        #[arg(long, default_value_t = false)]
        council: bool,
        /// Run in single-agent tool-calling loop mode even if council.enabled = true
        #[arg(long, default_value_t = false)]
        no_council: bool,
        /// Run in dynamic multi-role parallel swarm mode with non-blocking approvals & real-time task input
        #[arg(long, default_value_t = false)]
        swarm: bool,
        /// Exit swarm mode automatically once queued subtasks complete (used with `--swarm`)
        #[arg(long, default_value_t = false)]
        once: bool,
        /// Override maximum concurrent worker roles in swarm mode (1..=32)
        #[arg(long)]
        max_workers: Option<usize>,
        #[command(flatten)]
        apply_opts: ApplyControlArgs,
        /// Disable live token streaming and print each turn after completion
        #[arg(long, default_value_t = false)]
        no_stream: bool,
    },
    /// Run dynamic multi-role parallel swarm mode (auto role scaling, non-blocking approval queue, real-time task addition)
    Swarm {
        /// Optional initial task instruction (omit to start interactive real-time task console immediately)
        task: Option<String>,
        #[command(flatten)]
        shell: ShellApprovalArgs,
        /// Read/calculate only without writing files or running shell commands
        #[arg(long, visible_alias = "no-apply", default_value_t = false)]
        dry_run: bool,
        /// Exit automatically once all queued subtasks complete instead of keeping the real-time console open
        #[arg(long, default_value_t = false)]
        once: bool,
        /// Override maximum concurrent worker roles (1..=32)
        #[arg(long)]
        max_workers: Option<usize>,
    },
    /// Shorthand to resume an interrupted/failed run (`latest` resumable run by default)
    Resume {
        #[arg(default_value = "latest")]
        id: String,
        /// Optional extra instruction to append when resuming
        #[arg(long)]
        note: Option<String>,
        #[command(flatten)]
        shell: ShellApprovalArgs,
        #[command(flatten)]
        apply_opts: ApplyControlArgs,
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
pub enum LogCommands {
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
        #[command(flatten)]
        shell: ShellApprovalArgs,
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
    Prune(PruneArgs),
}

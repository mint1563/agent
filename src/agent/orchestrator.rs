use super::council::{self, CouncilConfig};
use super::loop_runner::AgentRunner;
use super::prompt::default_system_prompt;
use super::workspace::build_workspace_context;
use crate::config::AppConfig;
use crate::guardrails::approval::ApprovalMode;
use crate::guardrails::policy::PolicyEngine;
use crate::ollama::client::OllamaClient;
use crate::storage::audit::AuditLogger;
use crate::storage::retention::{self, PruneOptions};
use crate::storage::run_store::{
    self, ProposalKind, ProposalRecord, ProposalStatus, RunMeta, RunMode, RunStatus, RunStore,
};
use crate::tools::registry::ToolRegistry;
use anyhow::{bail, Result};
use std::path::{Path, PathBuf};

pub struct RunInvocation {
    pub task: Option<String>,
    pub resume_target: Option<String>,
    pub approval_mode: ApprovalMode,
    pub council: bool,
    pub no_council: bool,
    pub should_apply: bool,
    pub auto_fix_retries: usize,
    pub no_stream: bool,
}

struct ExecutionContext<'a> {
    cfg: &'a AppConfig,
    client: &'a OllamaClient,
    policy: PolicyEngine,
    registry: ToolRegistry,
    audit: AuditLogger,
    store: RunStore,
    stream: bool,
}

pub fn build_policy_engine(cfg: &AppConfig, config_path: &Path) -> Result<PolicyEngine> {
    let agent_home: PathBuf = config_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf();
    PolicyEngine::with_agent_home(
        &cfg.agent.workspace_dir,
        Some(agent_home.as_path()),
        Some(config_path),
        &cfg.guardrails,
    )
}

pub fn maybe_run_auto_prune(cfg: &AppConfig) {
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

pub async fn execute_run_or_resume(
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

    let ctx = ExecutionContext {
        cfg,
        client,
        policy,
        registry,
        audit,
        store,
        stream: !inv.no_stream,
    };

    if let Some(target_arg) = inv.resume_target.as_deref() {
        let target_id = ctx.store.resolve_resume_target(target_arg)?;
        let mut target_meta = ctx.store.load_meta(&target_id)?;

        if target_meta.status == RunStatus::Completed {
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
                target_meta.mode == RunMode::Council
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

            let mode = if use_council {
                RunMode::Council
            } else {
                RunMode::AgentLoop
            };
            let mut child_meta = ctx.store.create_run_with_parent(
                mode,
                &ctx.policy.workspace_root_display(),
                &combined_task,
                Some(&target_meta.task_id),
                Some(&target_meta.id),
            )?;

            return ctx
                .dispatch_run(
                    &mut child_meta,
                    use_council,
                    inv.should_apply,
                    inv.auto_fix_retries,
                    false,
                    None,
                )
                .await;
        }

        let extra_note = inv.task.as_deref();
        ctx.store
            .prepare_in_place_resume(&mut target_meta, extra_note)?;
        let use_council = target_meta.mode == RunMode::Council;

        return ctx
            .dispatch_run(
                &mut target_meta,
                use_council,
                inv.should_apply,
                inv.auto_fix_retries,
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
    let mode = if use_council {
        RunMode::Council
    } else {
        RunMode::AgentLoop
    };
    let mut meta = ctx
        .store
        .create_run(mode, &ctx.policy.workspace_root_display(), &task)?;

    ctx.dispatch_run(
        &mut meta,
        use_council,
        inv.should_apply,
        inv.auto_fix_retries,
        false,
        None,
    )
    .await
}

impl ExecutionContext<'_> {
    async fn dispatch_run(
        &self,
        meta: &mut RunMeta,
        use_council: bool,
        apply: bool,
        auto_fix_retries: usize,
        in_place_resume: bool,
        extra_note: Option<&str>,
    ) -> Result<()> {
        if use_council {
            self.run_council_with_auto_fix(meta, apply, auto_fix_retries, in_place_resume)
                .await
        } else {
            self.run_agent_loop_attempt(meta, in_place_resume, extra_note)
                .await
        }
    }

    async fn run_council_with_auto_fix(
        &self,
        meta: &mut RunMeta,
        apply: bool,
        auto_fix_retries: usize,
        in_place_resume: bool,
    ) -> Result<()> {
        let original_user_task = meta.task.clone();
        let root_task_id = meta.task_id.clone();

        self.execute_single_council_attempt(meta, apply, in_place_resume)
            .await?;

        if !apply || auto_fix_retries == 0 {
            return Ok(());
        }

        let mut latest_proposals = meta.proposals.clone();
        let mut prev_run_id = meta.id.clone();
        let mut touched_files: Vec<String> = latest_proposals
            .iter()
            .filter(|p| p.kind == ProposalKind::WriteFile && p.applied)
            .map(|p| p.target.clone())
            .collect();

        for retry_idx in 1..=auto_fix_retries {
            let has_blocked_or_rejected = latest_proposals
                .iter()
                .any(|p| !p.applied && p.status == ProposalStatus::Failed);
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

            let mut fix_meta = self.store.create_run_with_parent(
                RunMode::Council,
                &self.policy.workspace_root_display(),
                &fix_task,
                Some(&root_task_id),
                Some(&prev_run_id),
            )?;

            self.execute_single_council_attempt(&mut fix_meta, true, false)
                .await?;

            for p in &fix_meta.proposals {
                if p.kind == ProposalKind::WriteFile
                    && p.applied
                    && !touched_files.contains(&p.target)
                {
                    touched_files.push(p.target.clone());
                }
            }
            prev_run_id = fix_meta.id.clone();
            latest_proposals = fix_meta.proposals;
        }

        Ok(())
    }

    async fn execute_single_council_attempt(
        &self,
        meta: &mut RunMeta,
        apply: bool,
        in_place_resume: bool,
    ) -> Result<()> {
        let task = meta.task.clone();
        let workspace_ctx = build_workspace_context(&self.policy, &task);
        let c_cfg = build_council_config(self.cfg, self.stream);
        let resume_cp = if in_place_resume {
            Some(self.store.load_or_reconstruct_council_checkpoint(
                meta,
                &workspace_ctx,
                c_cfg.rounds,
            )?)
        } else {
            None
        };

        let final_summary = match council::run_council_streaming(
            self.client,
            &c_cfg,
            &workspace_ctx,
            &task,
            &self.store,
            meta,
            resume_cp,
        )
        .await
        {
            Ok(summary) => summary,
            Err(err) => {
                let saved_dir = self.store.fail_run(meta, &format!("{err:#}"))?;
                eprintln!(
                    "\n[partial run log & checkpoint saved (status=failed): {}]\n  再開コマンド: `cargo run -- resume {}`",
                    saved_dir.display(),
                    meta.id
                );
                return Err(err);
            }
        };

        let raw_proposals = run_store::extract_raw_proposals(&final_summary);
        self.store.stage_proposals(meta, &self.policy, raw_proposals)?;

        if apply && !meta.proposals.is_empty() {
            println!("\n------------------------------------------------------------");
            println!("[Applying Proposals via 3-Tier Whitelist Guardrails]");
            println!("------------------------------------------------------------");
            let lines = self
                .store
                .apply_run_proposals(
                    meta,
                    &self.policy,
                    &self.registry,
                    Some(&self.audit),
                    false,
                )
                .await?;
            for line in lines {
                println!("- {line}");
            }
        }

        let saved_dir = self.store.complete_run(meta, final_summary)?;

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

    async fn run_agent_loop_attempt(
        &self,
        meta: &mut RunMeta,
        in_place_resume: bool,
        extra_note: Option<&str>,
    ) -> Result<()> {
        let task = meta.task.clone();
        let resume_cp = if in_place_resume {
            let workspace_str = self.cfg.agent.workspace_dir.display().to_string();
            let sys_prompt = default_system_prompt(&workspace_str);
            Some(self.store.load_or_reconstruct_agent_checkpoint(
                meta,
                &sys_prompt,
                self.cfg.agent.max_steps,
                extra_note,
            )?)
        } else {
            None
        };


        let runner = AgentRunner::new(
            self.cfg.clone(),
            self.client.clone(),
            self.registry.clone(),
        );

        match runner
            .run(
                &task,
                self.stream,
                &self.store,
                meta,
                Some(&self.audit),
                resume_cp,
            )
            .await
        {
            Ok(final_text) => {
                let saved_dir = self.store.complete_run(meta, final_text)?;
                println!("\n============================================================");
                println!("[run log saved: {}]", saved_dir.display());
                println!("============================================================");
                Ok(())
            }
            Err(err) => {
                let saved_dir = self.store.fail_run(meta, &format!("{err:#}"))?;
                eprintln!(
                    "\n[partial run log & checkpoint saved (status=failed): {}]\n  再開コマンド: `cargo run -- resume {}`",
                    saved_dir.display(),
                    meta.id
                );
                Err(err)
            }
        }
    }
}

fn find_shell_nonzero_exit(proposals: &[ProposalRecord]) -> Option<(String, i32, String)> {
    for p in proposals {
        if p.kind != ProposalKind::RunShell || !p.applied {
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

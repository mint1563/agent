use super::memory::ConversationMemory;
use super::orchestrator::build_policy_engine;
use super::workspace::build_workspace_context;
use crate::config::AppConfig;
use crate::guardrails::approval::{ApprovalBroker, ApprovalMode};
use crate::guardrails::policy::PolicyEngine;
use crate::guardrails::scoped_tier1::CallSiteContext;
use crate::ollama::client::OllamaClient;
use crate::ollama::types::{ChatRequest, Message, ModelOptions, ToolDefinition};
use crate::storage::audit::AuditLogger;
use crate::storage::proposal_parser::extract_raw_proposals;
use crate::storage::run_store::{ProposalKind, RunMeta, RunMode, RunStore, TurnRecord};
use crate::storage::types::sanitize_filename;
use crate::tools::calc_tool;
use crate::tools::registry::ToolRegistry;
use anyhow::{Context, Result};
use serde::Deserialize;
use std::collections::{BTreeMap, HashSet};
use std::io::{self, BufRead, Write};
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, Semaphore};
use tokio::task::JoinSet;
use tracing::warn;

pub struct SwarmInvocation {
    pub initial_task: Option<String>,
    pub approval_mode: ApprovalMode,
    pub dry_run: bool,
    /// 全サブタスク完了後もリアルタイム追加入力待ちを維持するか（`--once` 指定時は `false`）
    pub keep_alive: bool,
    pub max_workers_override: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubtaskStatus {
    Queued,
    Running,
    Completed,
    Failed,
}

impl SubtaskStatus {
    fn as_label(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone)]
struct SubtaskNode {
    id: u64,
    goal_id: u64,
    local_slot: usize,
    role: String,
    role_prompt: String,
    title: String,
    instruction: String,
    depends_on: Vec<u64>,
    site_prefix: String,
    status: SubtaskStatus,
    summary: String,
}

#[derive(Debug, Deserialize)]
struct PlannedDecomposition {
    #[serde(default)]
    subtasks: Vec<PlannedSubtaskItem>,
}

#[derive(Debug, Deserialize)]
struct PlannedSubtaskItem {
    #[serde(default)]
    role: String,
    #[serde(default)]
    role_prompt: String,
    #[serde(default)]
    title: String,
    #[serde(default)]
    instruction: String,
    /// 同一ゴール内の 1 始まりの先行サブタスク番号
    #[serde(default)]
    depends_on_steps: Vec<usize>,
}

struct PlannedGoalOutcome {
    goal_id: u64,
    goal_text: String,
    items: Vec<PlannedSubtaskItem>,
    planner_raw: String,
    model: String,
}

struct WorkerLaunchSpec {
    subtask_id: u64,
    goal_id: u64,
    local_slot: usize,
    role: String,
    role_slug: String,
    role_prompt: String,
    title: String,
    instruction: String,
    dep_context: String,
    workspace_dir: String,
    model: String,
    options: ModelOptions,
    max_steps: usize,
    max_context_messages: usize,
    dry_run: bool,
}

struct WorkerOutcome {
    subtask_id: u64,
    goal_id: u64,
    role: String,
    title: String,
    ok: bool,
    summary: String,
}

enum ConsoleInput {
    Line(String),
    Eof,
}

struct SwarmRunLog {
    store: RunStore,
    meta: RunMeta,
}

#[derive(Clone)]
struct SharedRunLog {
    inner: Arc<Mutex<SwarmRunLog>>,
}

impl SharedRunLog {
    fn new(store: RunStore, meta: RunMeta) -> Self {
        Self {
            inner: Arc::new(Mutex::new(SwarmRunLog { store, meta })),
        }
    }

    fn run_id(&self) -> String {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.meta.id.clone()
    }

    fn append_turn(&self, round: usize, role: &str, model: &str, content: String) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let SwarmRunLog { store, meta } = &mut *guard;
        let _ = store.append_turn(
            meta,
            TurnRecord {
                seq: 0,
                round,
                role: role.to_string(),
                model: model.to_string(),
                ts_unix_secs: RunStore::now_unix_secs(),
                prompt_eval_count: None,
                eval_count: None,
                truncated_by_repetition: false,
                content,
            },
        );
    }

    fn append_goal_note(&self, goal_id: u64, goal_text: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if guard.meta.task == "(interactive swarm session)" {
            guard.meta.task = goal_text.to_string();
        } else {
            guard.meta.task = format!("{}\n\n[Goal #{goal_id}]: {goal_text}", guard.meta.task);
        }
    }

    fn save_artifact(&self, tool_name: &str, full_output: &str) -> Option<String> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let next_seq = guard.meta.turn_count + 1;
        guard
            .store
            .save_artifact(&guard.meta, next_seq, tool_name, full_output)
            .ok()
    }

    fn complete(&self, final_summary: String) -> Result<std::path::PathBuf> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let SwarmRunLog { store, meta } = &mut *guard;
        store.complete_run(meta, final_summary)
    }
}

pub async fn execute_swarm(
    cfg: &AppConfig,
    config_path: &Path,
    client: &OllamaClient,
    inv: SwarmInvocation,
) -> Result<()> {
    let policy = build_policy_engine(cfg, config_path)?;
    let broker = ApprovalBroker::queued();
    let registry = ToolRegistry::with_broker(
        policy.clone(),
        broker.clone(),
        inv.approval_mode,
        cfg.agent.shell_timeout_secs,
    )?;
    let audit = Arc::new(AuditLogger::new(&cfg.storage.audit_log_path)?);
    let store = RunStore::new(&cfg.storage.db_path)?;

    let init_label = inv
        .initial_task
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("(interactive swarm session)");

    let meta = store.create_run(
        RunMode::AgentLoop,
        &policy.workspace_root_display(),
        init_label,
    )?;
    let run_log = SharedRunLog::new(store, meta);

    let min_workers = cfg.swarm.min_workers.max(1);
    let mut max_workers = inv
        .max_workers_override
        .unwrap_or(cfg.swarm.max_workers)
        .max(min_workers);
    let ollama_sem = Arc::new(Semaphore::new(cfg.swarm.ollama_concurrency.max(1)));
    let coordinator_model = cfg
        .swarm
        .coordinator_model
        .clone()
        .unwrap_or_else(|| cfg.ollama.model.clone());

    let interactive_console = inv.approval_mode != ApprovalMode::AutoSafeNonInteractive;
    let mut keep_alive = inv.keep_alive && interactive_console;

    println!("\n============================================================");
    println!(
        "[Swarm Mode] {} (workers={}..={}, ollama_concurrency={}, dry_run={})",
        run_log.run_id(),
        min_workers,
        max_workers,
        cfg.swarm.ollama_concurrency.max(1),
        inv.dry_run
    );
    println!(
        "  - 役割の自動増減＆タスク細分化: 有効 (max_subtasks={})",
        cfg.swarm.max_subtasks_per_goal
    );
    println!("  - 承認待ち時ノンブロッキング並列継続: 有効 (待機エージェントの実行枠を他ロールへ自動委譲)");
    if interactive_console {
        println!("  - リアルタイム操作: テキスト入力でいつでも新規タスク追加 | `/y <ID>` 承認 | `/n <ID>` 却下 | `/show <ID>` 詳細 | `/status` 状況 | `/scale <N>` 並列数変更 | `/quit` 終了");
    }
    println!("============================================================");

    let (console_tx, mut console_rx) = mpsc::unbounded_channel::<ConsoleInput>();
    if interactive_console {
        spawn_detached_stdin_reader(console_tx);
    }

    let mut planners: JoinSet<Result<PlannedGoalOutcome>> = JoinSet::new();
    let mut workers: JoinSet<WorkerOutcome> = JoinSet::new();
    let mut subtasks: BTreeMap<u64, SubtaskNode> = BTreeMap::new();
    let mut goals: BTreeMap<u64, String> = BTreeMap::new();

    let mut next_goal_id = 1u64;
    let mut next_subtask_id = 1u64;
    let mut idle_announced = false;
    let mut shutting_down = false;
    let broker_notify = broker.notifier();

    if let Some(first_task) = inv
        .initial_task
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let gid = next_goal_id;
        next_goal_id += 1;
        goals.insert(gid, first_task.to_string());
        spawn_goal_planner(
            &mut planners,
            client.clone(),
            policy.clone(),
            Arc::clone(&ollama_sem),
            coordinator_model.clone(),
            cfg.ollama.model_options(),
            cfg.swarm.max_subtasks_per_goal,
            gid,
            first_task.to_string(),
        );
    } else if interactive_console {
        println!("\n[Swarm Ready] 実行したいタスクを入力してください（`/help` でコマンド一覧）:");
    }

    loop {
        propagate_dependency_failures(&mut subtasks);

        // 承認待ちで停止しているエージェント分を除いた「実質稼働中ワーカー数」を計算し、空き枠に次のレディ状態ロールを投入
        if !shutting_down {
            let waiting_approvals = broker.waiting_count();
            let ready_ids = collect_ready_subtask_ids(&subtasks);

            // 待機中のレディタスク数に応じてロール同時稼働枠を min_workers..=max_workers の範囲で動的スケール
            let desired_pool = (ready_ids.len() + workers.len().saturating_sub(waiting_approvals))
                .clamp(min_workers, max_workers);

            for sid in ready_ids {
                let active_computing = workers.len().saturating_sub(broker.waiting_count());
                if active_computing >= desired_pool {
                    break;
                }

                let dep_context = build_dependency_context(&subtasks, sid);
                let Some(node) = subtasks.get_mut(&sid) else {
                    continue;
                };
                node.status = SubtaskStatus::Running;
                idle_announced = false;

                let role_slug = sanitize_role_slug(&node.role);
                let spec = WorkerLaunchSpec {
                    subtask_id: node.id,
                    goal_id: node.goal_id,
                    local_slot: node.local_slot,
                    role: node.role.clone(),
                    role_slug,
                    role_prompt: node.role_prompt.clone(),
                    title: node.title.clone(),
                    instruction: node.instruction.clone(),
                    dep_context,
                    workspace_dir: policy.workspace_root_display(),
                    model: cfg.ollama.model.clone(),
                    options: cfg.ollama.model_options(),
                    max_steps: cfg.swarm.worker_max_steps,
                    max_context_messages: cfg.agent.max_context_messages,
                    dry_run: inv.dry_run,
                };

                println!(
                    "\n>> [Role Spawned | T{} (G#{})] role=`{}` — {} (active_compute={}/{}, waiting_approval={})",
                    spec.subtask_id,
                    spec.goal_id,
                    spec.role,
                    spec.title,
                    active_computing + 1,
                    desired_pool,
                    broker.waiting_count()
                );

                let w_client = client.clone();
                let w_registry = registry.clone();
                let w_sem = Arc::clone(&ollama_sem);
                let w_audit = Arc::clone(&audit);
                let w_log = run_log.clone();
                workers.spawn(async move {
                    run_subtask_worker(spec, w_client, w_registry, w_sem, w_audit, w_log).await
                });
            }
        }

        let has_unfinished_subtasks = subtasks
            .values()
            .any(|t| matches!(t.status, SubtaskStatus::Queued | SubtaskStatus::Running));
        let all_idle = planners.is_empty() && workers.is_empty() && !has_unfinished_subtasks;

        if shutting_down && planners.is_empty() && workers.is_empty() {
            break;
        }

        if all_idle {
            if !keep_alive {
                break;
            }
            if !idle_announced {
                idle_announced = true;
                println!(
                    "\n[Swarm Idle] 現在の全サブタスクが完了しました（完了={}, 失敗={}）。\n  新しいタスクを入力すると即座にロールを編成して再開します（終了するには `/quit`）。",
                    subtasks
                        .values()
                        .filter(|t| t.status == SubtaskStatus::Completed)
                        .count(),
                    subtasks
                        .values()
                        .filter(|t| t.status == SubtaskStatus::Failed)
                        .count(),
                );
                let _ = io::stdout().flush();
            }
        }

        tokio::select! {
            // 1. いずれかのエージェントが承認待ちに入った／承認解決された瞬間にスケジューラを再評価し、別エージェントを起動
            _ = broker_notify.notified() => {}

            // 2. コーディネーターによるタスク細分化・動的ロール編成の完了
            Some(plan_join) = planners.join_next(), if !planners.is_empty() => {
                match plan_join {
                    Ok(Ok(outcome)) => {
                        run_log.append_turn(
                            outcome.goal_id as usize,
                            "swarm_coordinator",
                            &outcome.model,
                            outcome.planner_raw,
                        );
                        let created_ids = register_planned_subtasks(
                            &mut subtasks,
                            &mut next_subtask_id,
                            outcome.goal_id,
                            &outcome.goal_text,
                            outcome.items,
                        );
                        println!(
                            "\n>> [Coordinator | G#{}] タスクを {} 個の専門ロール・サブタスクへ分割しました:",
                            outcome.goal_id,
                            created_ids.len()
                        );
                        for sid in created_ids {
                            if let Some(st) = subtasks.get(&sid) {
                                let dep_str = if st.depends_on.is_empty() {
                                    "並列即時実行可能".to_string()
                                } else {
                                    let d: Vec<String> = st.depends_on.iter().map(|x| format!("T{x}")).collect();
                                    format!("after {}", d.join(", "))
                                };
                                println!("   - [T{}] role=`{}` ({dep_str}) : {}", st.id, st.role, st.title);
                            }
                        }
                        idle_announced = false;
                    }
                    Ok(Err(err)) => {
                        eprintln!("\n[Coordinator Error] タスク分割中にエラーが発生しました: {err:#}");
                    }
                    Err(join_err) => {
                        eprintln!("\n[Coordinator Panic] {join_err}");
                    }
                }
            }

            // 3. ワーカー（個別ロール）のタスク完了 → 即座に後続タスクや待機タスクへスロットを引き継ぐ
            Some(worker_join) = workers.join_next(), if !workers.is_empty() => {
                match worker_join {
                    Ok(outcome) => {
                        if let Some(node) = subtasks.get_mut(&outcome.subtask_id) {
                            node.status = if outcome.ok {
                                SubtaskStatus::Completed
                            } else {
                                SubtaskStatus::Failed
                            };
                            node.summary = outcome.summary.clone();
                        }
                        let badge = if outcome.ok { "COMPLETED" } else { "FAILED" };
                        let preview: String = outcome.summary.replace('\n', " ").chars().take(140).collect();
                        println!(
                            "\n<< [Role {badge} | T{} (G#{})] role=`{}` — {}\n   summary: {}",
                            outcome.subtask_id,
                            outcome.goal_id,
                            outcome.role,
                            outcome.title,
                            preview
                        );
                    }
                    Err(join_err) => {
                        eprintln!("\n[Worker Join Error] {join_err}");
                    }
                }
            }

            // 4. ユーザーからのリアルタイム追加入力・承認コマンド
            Some(console_ev) = console_rx.recv(), if interactive_console => {
                match console_ev {
                    ConsoleInput::Eof => {
                        keep_alive = false;
                    }
                    ConsoleInput::Line(raw_line) => {
                        let line = raw_line.trim();
                        if line.is_empty() {
                            continue;
                        }
                        let should_quit = handle_console_command(
                            line,
                            &broker,
                            &mut subtasks,
                            &mut goals,
                            &mut next_goal_id,
                            &mut next_subtask_id,
                            &mut max_workers,
                            min_workers,
                            workers.len(),
                            planners.len(),
                            &mut planners,
                            client,
                            &policy,
                            &ollama_sem,
                            &coordinator_model,
                            cfg.ollama.model_options(),
                            cfg.swarm.max_subtasks_per_goal,
                            &run_log,
                        );
                        if should_quit {
                            shutting_down = true;
                            keep_alive = false;
                            let cancelled = broker.resolve_all(false);
                            if !cancelled.is_empty() {
                                println!("[Swarm Shutdown] 保留中の承認待ち {} 件をキャンセルしました。", cancelled.len());
                            }
                            planners.abort_all();
                            workers.abort_all();
                        } else {
                            idle_announced = false;
                        }
                    }
                }
            }
        }
    }

    let final_md = render_swarm_final_summary(&goals, &subtasks);
    let saved_dir = run_log.complete(final_md.clone())?;
    println!("\n============================================================");
    println!("{final_md}");
    println!("[swarm run log saved: {}]", saved_dir.display());
    println!("============================================================");
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn handle_console_command(
    line: &str,
    broker: &ApprovalBroker,
    subtasks: &mut BTreeMap<u64, SubtaskNode>,
    goals: &mut BTreeMap<u64, String>,
    next_goal_id: &mut u64,
    next_subtask_id: &mut u64,
    max_workers: &mut usize,
    min_workers: usize,
    in_flight_workers: usize,
    in_flight_planners: usize,
    planners: &mut JoinSet<Result<PlannedGoalOutcome>>,
    client: &OllamaClient,
    policy: &PolicyEngine,
    ollama_sem: &Arc<Semaphore>,
    coordinator_model: &str,
    options: ModelOptions,
    max_subtasks_per_goal: usize,
    run_log: &SharedRunLog,
) -> bool {
    let lower = line.to_ascii_lowercase();

    if matches!(lower.as_str(), "/quit" | "/exit" | "/q") {
        println!("[Swarm] 終了処理を開始します...");
        return true;
    }

    if matches!(lower.as_str(), "/help" | "/?") {
        println!(
            r#"
=== Swarm リアルタイム操作コマンド ===
  <任意のテキスト>          : 稼働を止めずに新しいタスクを追加し、自動で必要な役割へ分割・並列投入
  /add <タスク>             : 同上（明示的なタスク追加）
  /quick <役割名> : <指示>  : LLM分割を挟まず指定ロールの単一サブタスクを即座に並列キューへ追加
  /y [ID|all]               : 承認待ちリクエストを承認（同一 箇所+コード+入力 は以降 Tier-1 に自動降格）
  /n [ID|all]               : 承認待ちリクエストを却下
  /show <ID>                : 承認待ちリクエスト #<ID> の diff や詳細を表示
  /pending                  : 現在の Tier-2 承認待ちリクエスト一覧を表示
  /status                   : 全ロール・サブタスクの稼働状況と並列ワーカー枠を表示
  /scale <N>                : 最大並列ワーカー数をリアルタイムに <N> へ増減
  /quit                     : ログを保存して Swarm を終了"#
        );
        return false;
    }

    if matches!(lower.as_str(), "/status" | "/tasks") {
        print_swarm_status(
            broker,
            subtasks,
            *max_workers,
            min_workers,
            in_flight_workers,
            in_flight_planners,
        );
        return false;
    }

    if lower == "/pending" {
        let pending = broker.list_pending();
        if pending.is_empty() {
            println!("[Pending Approvals] 現在承認待ちのリクエストはありません。");
        } else {
            println!("[Pending Approvals ({} items)]:", pending.len());
            for p in pending {
                println!(
                    "  - #{} [{}] `{}` (agent=`{}`, {})",
                    p.id, p.kind, p.target, p.site_key, p.scope_brief
                );
            }
        }
        return false;
    }

    if let Some(rest) = line
        .strip_prefix("/show ")
        .or_else(|| line.strip_prefix("/diff "))
    {
        match rest.trim().parse::<u64>() {
            Ok(id) => match broker.get_pending(id) {
                Some(p) => {
                    println!(
                        "\n=== Pending Approval #{} [{}] ===\n  agent  : {}\n  target : {}\n  reason : {}\n  scope  : {}\n{}\n  -> `/y {id}` で承認 / `/n {id}` で却下",
                        p.id, p.kind, p.site_key, p.target, p.reason, p.scope_brief, p.detail
                    );
                }
                None => {
                    println!("承認待ち #{id} は見つかりません（`/pending` で確認してください）。")
                }
            },
            Err(_) => println!("使い方: `/show <承認ID>`"),
        }
        return false;
    }

    if let Some(rest) = line.strip_prefix("/scale ") {
        match rest.trim().parse::<usize>() {
            Ok(n) if (1..=32).contains(&n) => {
                *max_workers = n.max(min_workers);
                println!(
                    "[Swarm Scale] 最大並列ワーカー枠を {} (min={}) に更新しました。",
                    *max_workers, min_workers
                );
            }
            _ => println!("使い方: `/scale <1..=32>`"),
        }
        return false;
    }

    // `y` / `/y` / `/y <ID>` / `/y all` の処理
    if lower == "y"
        || lower == "yes"
        || lower == "/y"
        || lower.starts_with("/y ")
        || lower.starts_with("y ")
    {
        let arg = line
            .trim_start_matches('/')
            .trim_start_matches(['y', 'Y', 'e', 'E', 's', 'S'])
            .trim();
        resolve_approval_command(broker, arg, true);
        return false;
    }

    // `n` / `/n` / `/n <ID>` / `/n all` の処理
    if lower == "n"
        || lower == "no"
        || lower == "/n"
        || lower.starts_with("/n ")
        || lower.starts_with("n ")
    {
        let arg = line
            .trim_start_matches('/')
            .trim_start_matches(['n', 'N', 'o', 'O'])
            .trim();
        resolve_approval_command(broker, arg, false);
        return false;
    }

    if let Some(rest) = line.strip_prefix("/quick ") {
        let (role_name, task_body) = match rest.split_once(':') {
            Some((r, b)) if !r.trim().is_empty() && !b.trim().is_empty() => {
                (r.trim().to_string(), b.trim().to_string())
            }
            _ => {
                println!("使い方: `/quick <役割名> : <タスク指示>`");
                return false;
            }
        };
        let gid = *next_goal_id;
        *next_goal_id += 1;
        goals.insert(gid, task_body.clone());
        run_log.append_goal_note(gid, &task_body);

        let sid = *next_subtask_id;
        *next_subtask_id += 1;
        let slug = sanitize_role_slug(&role_name);
        subtasks.insert(
            sid,
            SubtaskNode {
                id: sid,
                goal_id: gid,
                local_slot: 1,
                role: role_name.clone(),
                role_prompt: format!("あなたは `{role_name}` 専任のエージェントです。担当範囲のみを正確に遂行してください。"),
                title: task_body.chars().take(60).collect(),
                instruction: task_body,
                depends_on: Vec::new(),
                site_prefix: format!("swarm::{slug}::slot_1::"),
                status: SubtaskStatus::Queued,
                summary: String::new(),
            },
        );
        println!(
            ">> [Quick Role Queued | T{sid} (G#{gid})] role=`{role_name}` を即時追加しました。"
        );
        return false;
    }

    let new_goal_text = if let Some(rest) = line.strip_prefix("/add ") {
        rest.trim()
    } else if line.starts_with('/') {
        println!("不明なコマンドです: `{line}`（`/help` で一覧表示）");
        return false;
    } else {
        line
    };

    if new_goal_text.is_empty() {
        println!("追加するタスク内容を入力してください。");
        return false;
    }

    let gid = *next_goal_id;
    *next_goal_id += 1;
    goals.insert(gid, new_goal_text.to_string());
    run_log.append_goal_note(gid, new_goal_text);

    println!(
        ">> [Real-Time Goal Added | G#{gid}] コーディネーターが裏でロール編成とサブタスク分割を開始しました: `{new_goal_text}`"
    );
    spawn_goal_planner(
        planners,
        client.clone(),
        policy.clone(),
        Arc::clone(ollama_sem),
        coordinator_model.to_string(),
        options,
        max_subtasks_per_goal,
        gid,
        new_goal_text.to_string(),
    );
    false
}

fn resolve_approval_command(broker: &ApprovalBroker, arg: &str, approve: bool) {
    let verb = if approve { "APPROVED" } else { "REJECTED" };
    if arg.is_empty() {
        match broker.resolve_single(approve) {
            Ok(info) => println!(
                ">> [{verb} #{}] ({}) `{}` -> エージェント `{}` を再開します。",
                info.id, info.kind, info.target, info.site_key
            ),
            Err(msg) => println!("{msg}"),
        }
    } else if arg.eq_ignore_ascii_case("all") {
        let list = broker.resolve_all(approve);
        println!(
            ">> [{verb} ALL] {} 件の承認待ちを一括処理しました。",
            list.len()
        );
    } else if let Ok(id) = arg.trim_start_matches('#').parse::<u64>() {
        match broker.resolve(id, approve) {
            Some(info) => println!(
                ">> [{verb} #{id}] ({}) `{}` -> エージェント `{}` を再開します。",
                info.kind, info.target, info.site_key
            ),
            None => println!("承認待ち #{id} は見つかりません（`/pending` で確認してください）。"),
        }
    } else {
        println!("使い方: `/y <ID>`・`/y`・`/y all` または `/n <ID>`・`/n`・`/n all`");
    }
}

fn print_swarm_status(
    broker: &ApprovalBroker,
    subtasks: &BTreeMap<u64, SubtaskNode>,
    max_workers: usize,
    min_workers: usize,
    in_flight_workers: usize,
    in_flight_planners: usize,
) {
    let pending = broker.list_pending();
    let waiting = broker.waiting_count();
    let active_compute = in_flight_workers.saturating_sub(waiting);

    println!(
        "\n=== Swarm Status (active_compute={active_compute}, waiting_approval={waiting}, planners={in_flight_planners}, worker_scale={min_workers}..={max_workers}) ==="
    );
    if subtasks.is_empty() {
        println!("  (サブタスクはまだありません)");
    } else {
        for st in subtasks.values() {
            let approval_tag = pending
                .iter()
                .find(|p| p.site_key.starts_with(&st.site_prefix))
                .map(|p| format!(" [WAITING APPROVAL #{} `{}`]", p.id, p.target))
                .unwrap_or_default();
            let deps = if st.depends_on.is_empty() {
                String::new()
            } else {
                let d: Vec<String> = st.depends_on.iter().map(|x| format!("T{x}")).collect();
                format!(" (deps: {})", d.join(","))
            };
            println!(
                "  - T{:<3} (G#{}) [{:<9}] role=`{}`{} : {}{}",
                st.id,
                st.goal_id,
                st.status.as_label(),
                st.role,
                deps,
                st.title,
                approval_tag
            );
        }
    }
}

fn spawn_detached_stdin_reader(tx: mpsc::UnboundedSender<ConsoleInput>) {
    std::thread::spawn(move || {
        let stdin = io::stdin();
        for line_res in stdin.lock().lines() {
            match line_res {
                Ok(line) => {
                    if tx.send(ConsoleInput::Line(line)).is_err() {
                        return;
                    }
                }
                Err(_) => break,
            }
        }
        let _ = tx.send(ConsoleInput::Eof);
    });
}

#[allow(clippy::too_many_arguments)]
fn spawn_goal_planner(
    planners: &mut JoinSet<Result<PlannedGoalOutcome>>,
    client: OllamaClient,
    policy: PolicyEngine,
    ollama_sem: Arc<Semaphore>,
    coordinator_model: String,
    options: ModelOptions,
    max_subtasks: usize,
    goal_id: u64,
    goal_text: String,
) {
    planners.spawn(async move {
        let ws_ctx = build_workspace_context(&policy, &goal_text);
        let sys_prompt = format!(
            r#"あなたは動的マルチエージェント編成コーディネーターです。
ユーザーのタスクを分析し、複雑さに応じて **1個〜{max_subtasks}個** の細かいサブタスクへ分割し、それぞれに最適な専門ロール（役割名）を割り当ててください。

厳守ルール:
- 単純な計算や単一ファイルの小修正なら無理に増やさず 1〜2 ロール、複数ファイル作成・テスト・検証に分かれる場合は並列実行できるよう細かくロールを増やしてください。
- 独立して同時に進められるサブタスクは `depends_on_steps` を空配列 `[]` にして並列稼働させてください。
- 前のサブタスクの成果物が必要な場合のみ、1始まりの番号で `depends_on_steps`（例: `[1]`）を指定してください（自分より小さい番号のみ参照可能）。
- 出力は以下の JSON オブジェクトのみとし、前後に余計な説明を書かないでください:
{{
  "subtasks": [
    {{
      "role": "専門ロール名（例: PureCalculator / FileReader / RustImplementer / TestVerifier）",
      "role_prompt": "このロール固有の簡潔な行動指針",
      "title": "サブタスクの短い見出し",
      "instruction": "具体的な対象ファイルパス・計算式・実行コマンドを含む詳細な作業指示",
      "depends_on_steps": []
    }}
  ]
}}"#
        );

        let req = ChatRequest {
            model: coordinator_model.clone(),
            messages: vec![
                Message {
                    role: "system".to_string(),
                    content: sys_prompt,
                    tool_calls: None,
                },
                Message {
                    role: "user".to_string(),
                    content: format!("Workspace:\n{ws_ctx}\n\nUser Goal:\n{goal_text}"),
                    tool_calls: None,
                },
            ],
            stream: false,
            tools: Vec::new(),
            options: Some(options),
        };

        let resp = {
            let _permit = ollama_sem
                .acquire()
                .await
                .map_err(|_| anyhow::anyhow!("ollama semaphore closed"))?;
            client
                .chat(&req)
                .await
                .context("swarm coordinator chat failed")?
        };

        let raw = resp.message.content;
        let mut items = parse_coordinator_subtasks(&raw, max_subtasks);
        if items.is_empty() {
            items.push(PlannedSubtaskItem {
                role: "GeneralExecutor".to_string(),
                role_prompt:
                    "与えられたタスクを正確に実行し、結果を日本語で簡潔に報告してください。"
                        .to_string(),
                title: goal_text.chars().take(60).collect(),
                instruction: goal_text.clone(),
                depends_on_steps: Vec::new(),
            });
        }

        Ok(PlannedGoalOutcome {
            goal_id,
            goal_text,
            items,
            planner_raw: raw,
            model: coordinator_model,
        })
    });
}

fn parse_coordinator_subtasks(raw: &str, max_subtasks: usize) -> Vec<PlannedSubtaskItem> {
    let Some(json_slice) = extract_outer_json_object(raw) else {
        return Vec::new();
    };
    let parsed: PlannedDecomposition = match serde_json::from_str(json_slice) {
        Ok(p) => p,
        Err(_) => return Vec::new(),
    };

    parsed
        .subtasks
        .into_iter()
        .filter(|item| !item.instruction.trim().is_empty() || !item.title.trim().is_empty())
        .take(max_subtasks.max(1))
        .collect()
}

fn extract_outer_json_object(text: &str) -> Option<&str> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    (end > start).then_some(&text[start..=end])
}

fn register_planned_subtasks(
    subtasks: &mut BTreeMap<u64, SubtaskNode>,
    next_subtask_id: &mut u64,
    goal_id: u64,
    goal_text: &str,
    items: Vec<PlannedSubtaskItem>,
) -> Vec<u64> {
    let mut step_to_global: BTreeMap<usize, u64> = BTreeMap::new();
    let mut created_ids = Vec::with_capacity(items.len());

    for (idx, item) in items.into_iter().enumerate() {
        let local_slot = idx + 1;
        let sid = *next_subtask_id;
        *next_subtask_id += 1;
        step_to_global.insert(local_slot, sid);

        let role = if item.role.trim().is_empty() {
            format!("Specialist_{local_slot}")
        } else {
            item.role.trim().to_string()
        };
        let slug = sanitize_role_slug(&role);
        let title = if item.title.trim().is_empty() {
            goal_text.chars().take(50).collect()
        } else {
            item.title.trim().to_string()
        };
        let instruction = if item.instruction.trim().is_empty() {
            title.clone()
        } else {
            item.instruction.trim().to_string()
        };
        let role_prompt = if item.role_prompt.trim().is_empty() {
            format!("あなたは `{role}` 担当エージェントです。割り当てられたサブタスクのみを遂行してください。")
        } else {
            item.role_prompt.trim().to_string()
        };

        // 循環依存を防ぐため、自分より前のステップ番号のみ依存として受理する
        let mut depends_on = Vec::new();
        for dep_step in item.depends_on_steps {
            if dep_step >= 1 && dep_step < local_slot {
                if let Some(&dep_global) = step_to_global.get(&dep_step) {
                    if !depends_on.contains(&dep_global) {
                        depends_on.push(dep_global);
                    }
                }
            }
        }

        subtasks.insert(
            sid,
            SubtaskNode {
                id: sid,
                goal_id,
                local_slot,
                role,
                role_prompt,
                title,
                instruction,
                depends_on,
                site_prefix: format!("swarm::{slug}::slot_{local_slot}::"),
                status: SubtaskStatus::Queued,
                summary: String::new(),
            },
        );
        created_ids.push(sid);
    }

    created_ids
}

fn propagate_dependency_failures(subtasks: &mut BTreeMap<u64, SubtaskNode>) {
    loop {
        let failed_ids: HashSet<u64> = subtasks
            .values()
            .filter(|t| t.status == SubtaskStatus::Failed)
            .map(|t| t.id)
            .collect();

        let mut cascaded = Vec::new();
        for st in subtasks.values() {
            if st.status == SubtaskStatus::Queued {
                if let Some(&bad_dep) = st.depends_on.iter().find(|d| failed_ids.contains(d)) {
                    cascaded.push((st.id, bad_dep));
                }
            }
        }

        if cascaded.is_empty() {
            break;
        }
        for (sid, bad_dep) in cascaded {
            if let Some(node) = subtasks.get_mut(&sid) {
                node.status = SubtaskStatus::Failed;
                node.summary = format!(
                    "先行サブタスク T{bad_dep} が失敗または却下されたためスキップしました。"
                );
            }
        }
    }
}

fn collect_ready_subtask_ids(subtasks: &BTreeMap<u64, SubtaskNode>) -> Vec<u64> {
    let completed: HashSet<u64> = subtasks
        .values()
        .filter(|t| t.status == SubtaskStatus::Completed)
        .map(|t| t.id)
        .collect();

    subtasks
        .values()
        .filter(|t| {
            t.status == SubtaskStatus::Queued && t.depends_on.iter().all(|d| completed.contains(d))
        })
        .map(|t| t.id)
        .collect()
}

fn build_dependency_context(subtasks: &BTreeMap<u64, SubtaskNode>, sid: u64) -> String {
    let Some(target) = subtasks.get(&sid) else {
        return String::new();
    };
    if target.depends_on.is_empty() {
        return String::new();
    }
    let mut ctx = String::from("\n\n[先行ロールからの引き継ぎ結果]:\n");
    for dep_id in &target.depends_on {
        if let Some(dep) = subtasks.get(dep_id) {
            let capped: String = dep.summary.chars().take(1200).collect();
            ctx.push_str(&format!(
                "- T{} (`{}` - {}): {}\n",
                dep.id, dep.role, dep.title, capped
            ));
        }
    }
    ctx
}

async fn run_subtask_worker(
    spec: WorkerLaunchSpec,
    client: OllamaClient,
    registry: ToolRegistry,
    ollama_sem: Arc<Semaphore>,
    audit: Arc<AuditLogger>,
    run_log: SharedRunLog,
) -> WorkerOutcome {
    let tools: Vec<ToolDefinition> = if spec.dry_run {
        registry
            .definitions()
            .into_iter()
            .filter(|d| {
                matches!(
                    d.function.name.as_str(),
                    "eval_pure" | "read_file" | "list_dir"
                )
            })
            .collect()
    } else {
        registry.definitions()
    };

    let dry_note = if spec.dry_run {
        "\n- DRY-RUN モードのためファイルの書き込みやコマンド実行は行わず、調査と提案のみ出力してください。"
    } else {
        ""
    };

    let sys_prompt = format!(
        r#"あなたはワークスペース `{}` 内で並列稼働する専門ロール `{}` です。
役割指針: {}

ルール:
- 純粋な数式・統計計算には `eval_pure` を使用してください（無条件 Tier-1 自動承認）。
- ファイル確認・編集・コマンド実行には `list_dir`, `read_file`, `write_file`, `run_shell` ツールを使用してください。
- あなたに割り当てられたサブタスクの範囲のみを最小手順で実行し、完了したら結果を日本語で簡潔にまとめてください。{}"#,
        spec.workspace_dir, spec.role, spec.role_prompt, dry_note
    );

    let mut memory = ConversationMemory::new(sys_prompt, spec.max_context_messages);
    memory.push(Message {
        role: "user".to_string(),
        content: format!(
            "サブタスク [T{}]: {}\n\n詳細指示:\n{}{}",
            spec.subtask_id, spec.title, spec.instruction, spec.dep_context
        ),
        tool_calls: None,
    });

    let mut last_tool_sig: Option<String> = None;
    let mut had_hard_error = false;
    let role_tag = format!("worker[T{}:{}]", spec.subtask_id, spec.role);

    for step in 1..=spec.max_steps.max(1) {
        let req = ChatRequest {
            model: spec.model.clone(),
            messages: memory.messages().to_vec(),
            stream: false,
            tools: tools.clone(),
            options: Some(spec.options.clone()),
        };

        // Ollama 推論中のみセマフォを取得し、応答が返り次第すぐ解放する（以降の承認待ちやコマンド実行で他エージェントを止めない）
        let resp_res = {
            match ollama_sem.acquire().await {
                Ok(_permit) => client.chat(&req).await,
                Err(_) => Err(anyhow::anyhow!("ollama semaphore closed")),
            }
        };

        let resp = match resp_res {
            Ok(r) => r,
            Err(err) => {
                let msg = format!("LLM request failed at step {step}: {err:#}");
                run_log.append_turn(step, &role_tag, &spec.model, msg.clone());
                return WorkerOutcome {
                    subtask_id: spec.subtask_id,
                    goal_id: spec.goal_id,
                    role: spec.role,
                    title: spec.title,
                    ok: false,
                    summary: msg,
                };
            }
        };

        let msg = resp.message;
        let tool_calls = msg.tool_calls.clone().unwrap_or_default();

        let log_body = if !msg.content.is_empty() {
            msg.content.clone()
        } else if !tool_calls.is_empty() {
            let names: Vec<&str> = tool_calls
                .iter()
                .map(|c| c.function.name.as_str())
                .collect();
            format!("[tool_calls: {}]", names.join(", "))
        } else {
            String::new()
        };
        run_log.append_turn(step, &role_tag, &spec.model, log_body);
        memory.push(msg.clone());

        if tool_calls.is_empty() {
            // モデルが tool_calls ではなく ```file:...``` / ```cmd``` / ```calc``` ブロックを出力した場合も同一ガードレール経由で処理
            let fenced = if spec.dry_run {
                Vec::new()
            } else {
                extract_raw_proposals(&msg.content)
            };

            if fenced.is_empty() {
                return WorkerOutcome {
                    subtask_id: spec.subtask_id,
                    goal_id: spec.goal_id,
                    role: spec.role,
                    title: spec.title,
                    ok: !had_hard_error || !msg.content.trim().is_empty(),
                    summary: msg.content,
                };
            }

            let mut fenced_results = Vec::new();
            let mut fenced_failed = false;
            for (f_idx, raw) in fenced.into_iter().enumerate() {
                if !raw.closed {
                    fenced_failed = true;
                    fenced_results.push(format!(
                        "ERROR: unclosed proposal fence for `{}`",
                        raw.target
                    ));
                    continue;
                }
                let site = CallSiteContext::new(format!(
                    "swarm::{}::slot_{}::step_{}::fence_{}",
                    spec.role_slug, spec.local_slot, step, f_idx
                ));
                let res =
                    match raw.kind {
                        ProposalKind::WriteFile => registry
                            .dispatch_at_site(
                                &site,
                                "write_file",
                                serde_json::json!({ "path": raw.target, "content": raw.content }),
                            )
                            .await,
                        ProposalKind::RunShell => {
                            registry
                                .dispatch_at_site(
                                    &site,
                                    "run_shell",
                                    serde_json::json!({ "command": raw.target }),
                                )
                                .await
                        }
                        ProposalKind::PureCalc => calc_tool::exec_eval_pure_raw(&raw.target),
                    };

                match res {
                    Ok(out) => {
                        let non_zero = out
                            .lines()
                            .next()
                            .and_then(|l| l.trim().strip_prefix("exit_code:"))
                            .and_then(|c| c.trim().parse::<i32>().ok())
                            .is_some_and(|code| code != 0);
                        if non_zero {
                            fenced_failed = true;
                        }
                        let _ = audit.record(step, raw.kind.as_str(), !non_zero, &out);
                        fenced_results.push(format!("[{}:{}] {out}", raw.kind, raw.target));
                    }
                    Err(e) => {
                        fenced_failed = true;
                        let err_s = format!("ERROR ({}): {e}", raw.target);
                        let _ = audit.record(step, raw.kind.as_str(), false, &err_s);
                        fenced_results.push(err_s);
                    }
                }
            }

            let joined = fenced_results.join("\n");
            run_log.append_turn(step, "tool", &role_tag, joined.clone());

            if !fenced_failed {
                return WorkerOutcome {
                    subtask_id: spec.subtask_id,
                    goal_id: spec.goal_id,
                    role: spec.role,
                    title: spec.title,
                    ok: true,
                    summary: format!("{}\n\n[適用結果]:\n{}", msg.content, joined),
                };
            }

            had_hard_error = true;
            memory.push(Message {
                role: "user".to_string(),
                content: format!(
                    "提案の実行中にエラーが発生しました。内容を確認して修正するか結果を報告してください:\n{joined}"
                ),
                tool_calls: None,
            });
            continue;
        }

        for (call_idx, call) in tool_calls.into_iter().enumerate() {
            let name = &call.function.name;
            let sig = format!("{name}:{}", call.function.arguments);
            // 「その箇所のみ」を一意かつ再現可能に束縛するサイトID（ロール名 + サブタスクスロット + ステップ + 呼び出し位置）
            let site = CallSiteContext::new(format!(
                "swarm::{}::slot_{}::step_{}::call_{}",
                spec.role_slug, spec.local_slot, step, call_idx
            ));

            println!(
                "   [T{} `{}` | step {step}] tool `{name}`",
                spec.subtask_id, spec.role
            );

            let (tool_output, ok) = if last_tool_sig.as_deref() == Some(sig.as_str()) {
                (
                    "直前のステップと同一の引数で既に実行済みです。結果を使って次の手順へ進むか最終要約を出力してください。"
                        .to_string(),
                    true,
                )
            } else {
                last_tool_sig = Some(sig);
                match registry
                    .dispatch_at_site(&site, name, call.function.arguments.clone())
                    .await
                {
                    Ok(out) => (out, true),
                    Err(err) => {
                        warn!(subtask = spec.subtask_id, role = %spec.role, tool = %name, error = %err, "swarm worker tool error");
                        had_hard_error = true;
                        (format!("ERROR: {err}"), false)
                    }
                }
            };

            if ok {
                had_hard_error = false;
            }
            let _ = audit.record(step, name, ok, &tool_output);

            let mem_content = if tool_output.len() > 6000 {
                let art_ref = run_log
                    .save_artifact(name, &tool_output)
                    .unwrap_or_else(|| "(artifact)".to_string());
                let head: String = tool_output.chars().take(3500).collect();
                format!(
                    "{head}\n...[truncated {} bytes; full output saved at `{art_ref}`]",
                    tool_output.len()
                )
            } else {
                tool_output.clone()
            };

            run_log.append_turn(step, "tool", name, tool_output);
            memory.push(Message {
                role: "tool".to_string(),
                content: mem_content,
                tool_calls: None,
            });
        }
    }

    WorkerOutcome {
        subtask_id: spec.subtask_id,
        goal_id: spec.goal_id,
        role: spec.role,
        title: spec.title,
        ok: !had_hard_error,
        summary: format!(
            "最大ステップ数 ({}) に到達して終了しました。",
            spec.max_steps
        ),
    }
}

fn sanitize_role_slug(role: &str) -> String {
    let s = sanitize_filename(&role.to_ascii_lowercase());
    if s.is_empty() {
        "worker".to_string()
    } else {
        s
    }
}

fn render_swarm_final_summary(
    goals: &BTreeMap<u64, String>,
    subtasks: &BTreeMap<u64, SubtaskNode>,
) -> String {
    let mut out = String::from("## Swarm 並列実行サマリー\n\n");
    if goals.is_empty() {
        out.push_str("- 実行されたゴールはありません。\n");
        return out;
    }

    for (gid, gtext) in goals {
        out.push_str(&format!("### Goal #{gid}: {gtext}\n\n"));
        for st in subtasks.values().filter(|s| &s.goal_id == gid) {
            let one_line: String = st.summary.replace('\n', " ").chars().take(220).collect();
            out.push_str(&format!(
                "- **T{} [{}]** role=`{}` — {}\n  - {}\n",
                st.id,
                st.status.as_label(),
                st.role,
                st.title,
                if one_line.is_empty() {
                    "(no summary)"
                } else {
                    one_line.as_str()
                }
            ));
        }
        out.push('\n');
    }
    out
}

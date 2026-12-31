use super::memory::ConversationMemory;
use super::orchestrator::build_policy_engine;
use super::workspace::build_workspace_context;
use crate::config::AppConfig;
use crate::guardrails::approval::{ApprovalBroker, ApprovalMode};
use crate::guardrails::policy::PolicyEngine;
use crate::guardrails::scoped_tier1::{ApprovalGrantStore, CallSiteContext};
use crate::ollama::client::OllamaClient;
use crate::ollama::types::{ChatRequest, Message, ModelOptions, ToolDefinition};
use crate::storage::audit::AuditLogger;
use crate::storage::proposal_parser::extract_raw_proposals;
use crate::storage::run_store::{ProposalKind, RunMeta, RunMode, RunStore, TurnRecord};
use crate::storage::types::sanitize_filename;
use crate::tools::calc_tool;
use crate::tools::registry::ToolRegistry;
use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::io::{self, BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use tokio::sync::{mpsc, watch, Semaphore};
use tokio::task::{JoinHandle, JoinSet};
use tracing::warn;

const MAX_SWARM_LOGS: usize = 500;

/// CLI からの Swarm 起動パラメータ
pub struct SwarmInvocation {
    pub initial_task: Option<String>,
    pub approval_mode: ApprovalMode,
    pub dry_run: bool,
    /// 全サブタスク完了後もリアルタイム追加入力待ちを維持するか（`--once` 指定時は `false`）
    pub keep_alive: bool,
    pub max_workers_override: Option<usize>,
}

/// GUI またはプログラムから Swarm セッションを起動する際の詳細オプション
#[derive(Clone)]
pub struct SwarmSessionOptions {
    pub initial_task: Option<String>,
    pub approval_mode: ApprovalMode,
    pub dry_run: bool,
    pub keep_alive: bool,
    pub max_workers_override: Option<usize>,
    /// `true` の場合は標準出力へのログ印字を抑止し、`SwarmSnapshot` と GUI キューのみで配信する
    pub gui_mode: bool,
    /// 外部で生成済みの `ApprovalBroker` を共有したい場合に指定（省略時は `gui_mode` に応じて自動生成）
    pub broker: Option<ApprovalBroker>,
    /// ホストアプリ（`agent-gui` 等）側で追加保護したい Layer-1 ロック対象パス群
    pub extra_locked_paths: Vec<(PathBuf, String)>,
}

impl SwarmSessionOptions {
    pub fn for_gui(approval_mode: ApprovalMode, dry_run: bool) -> Self {
        Self {
            initial_task: None,
            approval_mode,
            dry_run,
            keep_alive: true,
            max_workers_override: None,
            gui_mode: true,
            broker: Some(ApprovalBroker::gui_queued()),
            extra_locked_paths: Vec::new(),
        }
    }
}

/// 稼働中の Swarm スケジューラへリアルタイムに送信できる制御コマンド
#[derive(Debug, Clone)]
pub enum SwarmCommand {
    /// 新しいゴールを追加し、コーディネーターによる自動ロール分割・並列投入を行う
    AddGoal(String),
    /// LLM 分割を挟まず、指定ロールの単一サブタスクを即座に並列キューへ投入する
    AddQuickRole { role: String, instruction: String },
    /// 最大同時稼働ワーカー枠（`1..=32`）をリアルタイムに増減する
    SetMaxWorkers(usize),
    /// 全タスク完了後の待機維持フラグを切り替える
    SetKeepAlive(bool),
    /// 実行中のタスクを安全に停止し、サマリーとログを保存してセッションを終了する
    Shutdown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwarmSubtaskStatus {
    Queued,
    Running,
    Completed,
    Failed,
}

impl SwarmSubtaskStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }
}

#[derive(Debug, Clone)]
pub struct SwarmGoalView {
    pub id: u64,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct SwarmSubtaskView {
    pub id: u64,
    pub goal_id: u64,
    pub local_slot: usize,
    pub role: String,
    pub role_prompt: String,
    pub title: String,
    pub instruction: String,
    pub depends_on: Vec<u64>,
    pub site_prefix: String,
    pub status: SwarmSubtaskStatus,
    pub current_step: usize,
    pub max_steps: usize,
    pub active_tool: Option<String>,
    /// Tier-2 承認待ちで一時停止中の場合、`Some((承認ID, 対象表示文字列))` が入る
    pub waiting_approval: Option<(u64, String)>,
    pub summary: String,
}

#[derive(Debug, Clone)]
pub struct SwarmLogEntry {
    pub seq: u64,
    pub ts_unix_secs: u64,
    pub subtask_id: Option<u64>,
    pub role: String,
    pub kind: String,
    pub message: String,
}

/// GUI やステータス画面がそのまま描画に利用できるイミュータブルな全体スナップショット
#[derive(Debug, Clone)]
pub struct SwarmSnapshot {
    pub revision: u64,
    pub run_id: String,
    pub workspace_root: String,
    pub dry_run: bool,
    pub is_idle: bool,
    pub finished: bool,
    pub saved_run_dir: Option<PathBuf>,
    pub min_workers: usize,
    pub max_workers: usize,
    pub desired_pool: usize,
    pub in_flight_planners: usize,
    pub in_flight_workers: usize,
    pub active_computing_workers: usize,
    pub waiting_approval_workers: usize,
    pub goals: Vec<SwarmGoalView>,
    pub subtasks: Vec<SwarmSubtaskView>,
    pub recent_logs: Vec<SwarmLogEntry>,
}

/// 稼働中の Swarm セッションを外部（`agent-gui` または CLI）から操作・監視するハンドル
pub struct SwarmHandle {
    cmd_tx: mpsc::UnboundedSender<SwarmCommand>,
    snapshot_rx: watch::Receiver<SwarmSnapshot>,
    broker: ApprovalBroker,
    policy: PolicyEngine,
    grant_store: ApprovalGrantStore,
    join_handle: JoinHandle<Result<PathBuf>>,
}

impl SwarmHandle {
    pub fn send(&self, cmd: SwarmCommand) -> Result<()> {
        self.cmd_tx
            .send(cmd)
            .map_err(|_| anyhow!("swarm session has already terminated"))
    }

    pub fn add_goal(&self, task: impl Into<String>) -> Result<()> {
        self.send(SwarmCommand::AddGoal(task.into()))
    }

    pub fn add_quick_role(
        &self,
        role: impl Into<String>,
        instruction: impl Into<String>,
    ) -> Result<()> {
        self.send(SwarmCommand::AddQuickRole {
            role: role.into(),
            instruction: instruction.into(),
        })
    }

    pub fn set_max_workers(&self, max_workers: usize) -> Result<()> {
        self.send(SwarmCommand::SetMaxWorkers(max_workers))
    }

    pub fn set_keep_alive(&self, keep_alive: bool) -> Result<()> {
        self.send(SwarmCommand::SetKeepAlive(keep_alive))
    }

    pub fn shutdown(&self) -> Result<()> {
        self.send(SwarmCommand::Shutdown)
    }

    pub fn snapshot(&self) -> SwarmSnapshot {
        self.snapshot_rx.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<SwarmSnapshot> {
        self.snapshot_rx.clone()
    }

    pub fn broker(&self) -> &ApprovalBroker {
        &self.broker
    }

    pub fn policy(&self) -> &PolicyEngine {
        &self.policy
    }

    pub fn grant_store(&self) -> &ApprovalGrantStore {
        &self.grant_store
    }

    pub async fn join(self) -> Result<PathBuf> {
        self.join_handle
            .await
            .map_err(|e| anyhow!("swarm scheduler task join error: {e}"))?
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
    status: SwarmSubtaskStatus,
    current_step: usize,
    max_steps: usize,
    active_tool: Option<String>,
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
    gui_mode: bool,
}

struct WorkerOutcome {
    subtask_id: u64,
    goal_id: u64,
    role: String,
    title: String,
    ok: bool,
    summary: String,
}

enum WorkerProgressEvent {
    StepStarted {
        subtask_id: u64,
        role: String,
        step: usize,
    },
    AssistantNote {
        subtask_id: u64,
        role: String,
        step: usize,
        content: String,
    },
    ToolStarted {
        subtask_id: u64,
        role: String,
        step: usize,
        tool_name: String,
        args_preview: String,
    },
    ToolFinished {
        subtask_id: u64,
        role: String,
        step: usize,
        tool_name: String,
        ok: bool,
        output_preview: String,
    },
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

    fn complete(&self, final_summary: String) -> Result<PathBuf> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let SwarmRunLog { store, meta } = &mut *guard;
        store.complete_run(meta, final_summary)
    }
}

/// バックグラウンドで動的マルチロール Swarm スケジューラを起動し、操作・監視用の `SwarmHandle` を返す
pub fn start_swarm_session(
    cfg: &AppConfig,
    config_path: Option<&Path>,
    client: &OllamaClient,
    opts: SwarmSessionOptions,
) -> Result<SwarmHandle> {
    let mut policy = match config_path {
        Some(p) => build_policy_engine(cfg, p)?,
        None => {
            PolicyEngine::with_agent_home(&cfg.agent.workspace_dir, None, None, &cfg.guardrails)?
        }
    };
    for (locked_path, label) in &opts.extra_locked_paths {
        policy.add_immutable_locked_path(locked_path, label.clone());
    }

    let grant_store = ApprovalGrantStore::default_outside_workspace(policy.workspace_root())?;
    let broker = opts.broker.unwrap_or_else(|| {
        if opts.gui_mode {
            ApprovalBroker::gui_queued()
        } else {
            ApprovalBroker::queued()
        }
    });

    let registry = ToolRegistry::with_broker(
        policy.clone(),
        broker.clone(),
        opts.approval_mode,
        cfg.agent.shell_timeout_secs,
    )?;
    let audit = Arc::new(AuditLogger::new(&cfg.storage.audit_log_path)?);
    let store = RunStore::new(&cfg.storage.db_path)?;

    let init_label = opts
        .initial_task
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("(interactive swarm session)");

    let workspace_root_str = policy.workspace_root_display();
    let meta = store.create_run(RunMode::AgentLoop, &workspace_root_str, init_label)?;
    let run_log = SharedRunLog::new(store, meta);
    let run_id = run_log.run_id();

    let min_workers = cfg.swarm.min_workers.max(1);
    let initial_max_workers = opts
        .max_workers_override
        .unwrap_or(cfg.swarm.max_workers)
        .max(min_workers);

    let init_snapshot = SwarmSnapshot {
        revision: 1,
        run_id: run_id.clone(),
        workspace_root: workspace_root_str.clone(),
        dry_run: opts.dry_run,
        is_idle: opts.initial_task.is_none(),
        finished: false,
        saved_run_dir: None,
        min_workers,
        max_workers: initial_max_workers,
        desired_pool: min_workers,
        in_flight_planners: 0,
        in_flight_workers: 0,
        active_computing_workers: 0,
        waiting_approval_workers: 0,
        goals: Vec::new(),
        subtasks: Vec::new(),
        recent_logs: Vec::new(),
    };

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<SwarmCommand>();
    let (snapshot_tx, snapshot_rx) = watch::channel(init_snapshot);

    let cfg_cloned = cfg.clone();
    let client_cloned = client.clone();
    let policy_for_loop = policy.clone();
    let broker_for_loop = broker.clone();
    let gui_mode = opts.gui_mode;
    let dry_run = opts.dry_run;
    let initial_task = opts.initial_task;
    let mut keep_alive = opts.keep_alive
        && (opts.gui_mode || opts.approval_mode != ApprovalMode::AutoSafeNonInteractive);

    let join_handle = tokio::spawn(async move {
        let mut max_workers = initial_max_workers;
        let ollama_sem = Arc::new(Semaphore::new(cfg_cloned.swarm.ollama_concurrency.max(1)));
        let coordinator_model = cfg_cloned
            .swarm
            .coordinator_model
            .clone()
            .unwrap_or_else(|| cfg_cloned.ollama.model.clone());

        let (prog_tx, mut prog_rx) = mpsc::unbounded_channel::<WorkerProgressEvent>();
        let mut planners: JoinSet<Result<PlannedGoalOutcome>> = JoinSet::new();
        let mut workers: JoinSet<WorkerOutcome> = JoinSet::new();
        let mut subtasks: BTreeMap<u64, SubtaskNode> = BTreeMap::new();
        let mut goals: BTreeMap<u64, String> = BTreeMap::new();
        let mut logs: VecDeque<SwarmLogEntry> = VecDeque::with_capacity(MAX_SWARM_LOGS);

        let mut next_goal_id = 1u64;
        let mut next_subtask_id = 1u64;
        let mut next_log_seq = 1u64;
        let mut snap_revision = 1u64;
        let mut idle_announced = false;
        let mut shutting_down = false;
        let broker_notify = broker_for_loop.notifier();

        push_swarm_log(
            &mut logs,
            &mut next_log_seq,
            None,
            "system",
            "system",
            format!(
                "Swarm session `{}` started (workers={}..={}, dry_run={})",
                run_id, min_workers, max_workers, dry_run
            ),
        );

        if let Some(first_task) = initial_task
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let gid = next_goal_id;
            next_goal_id += 1;
            goals.insert(gid, first_task.to_string());
            push_swarm_log(
                &mut logs,
                &mut next_log_seq,
                None,
                "coordinator",
                "coordinator",
                format!("Goal #{gid} queued for role decomposition: {first_task}"),
            );
            spawn_goal_planner(
                &mut planners,
                client_cloned.clone(),
                policy_for_loop.clone(),
                Arc::clone(&ollama_sem),
                coordinator_model.clone(),
                cfg_cloned.ollama.model_options(),
                cfg_cloned.swarm.max_subtasks_per_goal,
                gid,
                first_task.to_string(),
            );
        }

        loop {
            propagate_dependency_failures(&mut subtasks);

            let waiting_approvals = broker_for_loop.waiting_count();
            let ready_ids = collect_ready_subtask_ids(&subtasks);
            let desired_pool = (ready_ids.len() + workers.len().saturating_sub(waiting_approvals))
                .clamp(min_workers, max_workers);

            if !shutting_down {
                for sid in ready_ids {
                    let active_computing = workers
                        .len()
                        .saturating_sub(broker_for_loop.waiting_count());
                    if active_computing >= desired_pool {
                        break;
                    }

                    let dep_context = build_dependency_context(&subtasks, sid);
                    let Some(node) = subtasks.get_mut(&sid) else {
                        continue;
                    };
                    node.status = SwarmSubtaskStatus::Running;
                    node.current_step = 1;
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
                        workspace_dir: workspace_root_str.clone(),
                        model: cfg_cloned.ollama.model.clone(),
                        options: cfg_cloned.ollama.model_options(),
                        max_steps: node.max_steps,
                        max_context_messages: cfg_cloned.agent.max_context_messages,
                        dry_run,
                        gui_mode,
                    };

                    push_swarm_log(
                        &mut logs,
                        &mut next_log_seq,
                        Some(spec.subtask_id),
                        spec.role.clone(),
                        "system",
                        format!("Role spawned for [T{}] {}", spec.subtask_id, spec.title),
                    );

                    if !gui_mode {
                        println!(
                            "\n>> [Role Spawned | T{} (G#{})] role=`{}` — {} (active_compute={}/{}, waiting_approval={})",
                            spec.subtask_id,
                            spec.goal_id,
                            spec.role,
                            spec.title,
                            active_computing + 1,
                            desired_pool,
                            broker_for_loop.waiting_count()
                        );
                    }

                    let w_client = client_cloned.clone();
                    let w_registry = registry.clone();
                    let w_sem = Arc::clone(&ollama_sem);
                    let w_audit = Arc::clone(&audit);
                    let w_log = run_log.clone();
                    let w_prog = prog_tx.clone();
                    workers.spawn(async move {
                        run_subtask_worker(
                            spec, w_client, w_registry, w_sem, w_audit, w_log, w_prog,
                        )
                        .await
                    });
                }
            }

            let has_unfinished = subtasks.values().any(|t| {
                matches!(
                    t.status,
                    SwarmSubtaskStatus::Queued | SwarmSubtaskStatus::Running
                )
            });
            let all_idle = planners.is_empty() && workers.is_empty() && !has_unfinished;

            publish_snapshot(
                &snapshot_tx,
                &mut snap_revision,
                &run_id,
                &workspace_root_str,
                dry_run,
                all_idle,
                false,
                None,
                min_workers,
                max_workers,
                desired_pool,
                planners.len(),
                workers.len(),
                &broker_for_loop,
                &goals,
                &subtasks,
                &logs,
            );

            if shutting_down && planners.is_empty() && workers.is_empty() {
                break;
            }

            if all_idle {
                if !keep_alive {
                    break;
                }
                if !idle_announced {
                    idle_announced = true;
                    if !gui_mode {
                        println!(
                            "\n[Swarm Idle] 現在の全サブタスクが完了しました（完了={}, 失敗={}）。\n  新しいタスクを入力すると即座にロールを編成して再開します（終了するには `/quit`）。",
                            subtasks
                                .values()
                                .filter(|t| t.status == SwarmSubtaskStatus::Completed)
                                .count(),
                            subtasks
                                .values()
                                .filter(|t| t.status == SwarmSubtaskStatus::Failed)
                                .count(),
                        );
                        let _ = io::stdout().flush();
                    }
                }
            }

            tokio::select! {
                _ = broker_notify.notified() => {}

                Some(prog_ev) = prog_rx.recv() => {
                    match prog_ev {
                        WorkerProgressEvent::StepStarted { subtask_id, role, step } => {
                            if let Some(st) = subtasks.get_mut(&subtask_id) {
                                st.current_step = step;
                            }
                            let _ = role;
                        }
                        WorkerProgressEvent::AssistantNote { subtask_id, role, step, content } => {
                            let preview: String = content.trim().chars().take(260).collect();
                            if !preview.is_empty() {
                                push_swarm_log(
                                    &mut logs,
                                    &mut next_log_seq,
                                    Some(subtask_id),
                                    role,
                                    "assistant",
                                    format!("[step {step}] {preview}"),
                                );
                            }
                        }
                        WorkerProgressEvent::ToolStarted { subtask_id, role, step, tool_name, args_preview } => {
                            if let Some(st) = subtasks.get_mut(&subtask_id) {
                                st.current_step = step;
                                st.active_tool = Some(tool_name.clone());
                            }
                            push_swarm_log(
                                &mut logs,
                                &mut next_log_seq,
                                Some(subtask_id),
                                role,
                                "tool_call",
                                format!("[step {step}] {tool_name}({args_preview})"),
                            );
                        }
                        WorkerProgressEvent::ToolFinished { subtask_id, role, step, tool_name, ok, output_preview } => {
                            if let Some(st) = subtasks.get_mut(&subtask_id) {
                                st.active_tool = None;
                            }
                            let kind = if ok { "tool_output" } else { "error" };
                            push_swarm_log(
                                &mut logs,
                                &mut next_log_seq,
                                Some(subtask_id),
                                role,
                                kind,
                                format!("[step {step} | {tool_name}] {output_preview}"),
                            );
                        }
                    }
                }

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
                                cfg_cloned.swarm.worker_max_steps,
                            );
                            push_swarm_log(
                                &mut logs,
                                &mut next_log_seq,
                                None,
                                "coordinator",
                                "coordinator",
                                format!(
                                    "Goal #{} decomposed into {} specialist roles",
                                    outcome.goal_id,
                                    created_ids.len()
                                ),
                            );
                            if !gui_mode {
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
                            }
                            idle_announced = false;
                        }
                        Ok(Err(err)) => {
                            let msg = format!("Coordinator decomposition error: {err:#}");
                            push_swarm_log(&mut logs, &mut next_log_seq, None, "coordinator", "error", msg.clone());
                            if !gui_mode {
                                eprintln!("\n[Coordinator Error] {msg}");
                            }
                        }
                        Err(join_err) => {
                            let msg = format!("Coordinator join error: {join_err}");
                            push_swarm_log(&mut logs, &mut next_log_seq, None, "coordinator", "error", msg.clone());
                            if !gui_mode {
                                eprintln!("\n[Coordinator Panic] {msg}");
                            }
                        }
                    }
                }

                Some(worker_join) = workers.join_next(), if !workers.is_empty() => {
                    match worker_join {
                        Ok(outcome) => {
                            if let Some(node) = subtasks.get_mut(&outcome.subtask_id) {
                                node.status = if outcome.ok {
                                    SwarmSubtaskStatus::Completed
                                } else {
                                    SwarmSubtaskStatus::Failed
                                };
                                node.active_tool = None;
                                node.summary = outcome.summary.clone();
                            }
                            let badge = if outcome.ok { "COMPLETED" } else { "FAILED" };
                            let preview: String = outcome.summary.replace('\n', " ").chars().take(160).collect();
                            push_swarm_log(
                                &mut logs,
                                &mut next_log_seq,
                                Some(outcome.subtask_id),
                                outcome.role.clone(),
                                if outcome.ok { "system" } else { "error" },
                                format!("[T{} {badge}] {preview}", outcome.subtask_id),
                            );
                            if !gui_mode {
                                println!(
                                    "\n<< [Role {badge} | T{} (G#{})] role=`{}` — {}\n   summary: {}",
                                    outcome.subtask_id,
                                    outcome.goal_id,
                                    outcome.role,
                                    outcome.title,
                                    preview
                                );
                            }
                        }
                        Err(join_err) => {
                            let msg = format!("Worker join error: {join_err}");
                            push_swarm_log(&mut logs, &mut next_log_seq, None, "system", "error", msg.clone());
                            if !gui_mode {
                                eprintln!("\n[Worker Join Error] {msg}");
                            }
                        }
                    }
                }

                Some(cmd) = cmd_rx.recv() => {
                    match cmd {
                        SwarmCommand::AddGoal(raw_goal) => {
                            let goal_text = raw_goal.trim().to_string();
                            if !goal_text.is_empty() && !shutting_down {
                                let gid = next_goal_id;
                                next_goal_id += 1;
                                goals.insert(gid, goal_text.clone());
                                run_log.append_goal_note(gid, &goal_text);
                                push_swarm_log(
                                    &mut logs,
                                    &mut next_log_seq,
                                    None,
                                    "coordinator",
                                    "coordinator",
                                    format!("Real-time Goal #{gid} added: {goal_text}"),
                                );
                                if !gui_mode {
                                    println!(
                                        ">> [Real-Time Goal Added | G#{gid}] コーディネーターが裏でロール編成とサブタスク分割を開始しました: `{goal_text}`"
                                    );
                                }
                                spawn_goal_planner(
                                    &mut planners,
                                    client_cloned.clone(),
                                    policy_for_loop.clone(),
                                    Arc::clone(&ollama_sem),
                                    coordinator_model.clone(),
                                    cfg_cloned.ollama.model_options(),
                                    cfg_cloned.swarm.max_subtasks_per_goal,
                                    gid,
                                    goal_text,
                                );
                                idle_announced = false;
                            }
                        }
                        SwarmCommand::AddQuickRole { role, instruction } => {
                            let role_name = role.trim().to_string();
                            let task_body = instruction.trim().to_string();
                            if !role_name.is_empty() && !task_body.is_empty() && !shutting_down {
                                let gid = next_goal_id;
                                next_goal_id += 1;
                                goals.insert(gid, task_body.clone());
                                run_log.append_goal_note(gid, &task_body);

                                let sid = next_subtask_id;
                                next_subtask_id += 1;
                                let slug = sanitize_role_slug(&role_name);
                                subtasks.insert(
                                    sid,
                                    SubtaskNode {
                                        id: sid,
                                        goal_id: gid,
                                        local_slot: 1,
                                        role: role_name.clone(),
                                        role_prompt: format!(
                                            "あなたは `{role_name}` 専任のエージェントです。担当範囲のみを正確に遂行してください。"
                                        ),
                                        title: task_body.chars().take(60).collect(),
                                        instruction: task_body,
                                        depends_on: Vec::new(),
                                        site_prefix: format!("swarm::{slug}::slot_1::"),
                                        status: SwarmSubtaskStatus::Queued,
                                        current_step: 0,
                                        max_steps: cfg_cloned.swarm.worker_max_steps.max(1),
                                        active_tool: None,
                                        summary: String::new(),
                                    },
                                );
                                push_swarm_log(
                                    &mut logs,
                                    &mut next_log_seq,
                                    Some(sid),
                                    role_name.clone(),
                                    "system",
                                    format!("Quick role queued as [T{sid}] (G#{gid})"),
                                );
                                if !gui_mode {
                                    println!(
                                        ">> [Quick Role Queued | T{sid} (G#{gid})] role=`{role_name}` を即時追加しました。"
                                    );
                                }
                                idle_announced = false;
                            }
                        }
                        SwarmCommand::SetMaxWorkers(n) => {
                            max_workers = n.clamp(1, 32).max(min_workers);
                            push_swarm_log(
                                &mut logs,
                                &mut next_log_seq,
                                None,
                                "system",
                                "system",
                                format!("Worker pool ceiling scaled to {min_workers}..={max_workers}"),
                            );
                            if !gui_mode {
                                println!(
                                    "[Swarm Scale] 最大並列ワーカー枠を {} (min={}) に更新しました。",
                                    max_workers, min_workers
                                );
                            }
                        }
                        SwarmCommand::SetKeepAlive(flag) => {
                            keep_alive = flag;
                        }
                        SwarmCommand::Shutdown => {
                            shutting_down = true;
                            keep_alive = false;
                            let cancelled = broker_for_loop.resolve_all(false);
                            if !cancelled.is_empty() && !gui_mode {
                                println!(
                                    "[Swarm Shutdown] 保留中の承認待ち {} 件をキャンセルしました。",
                                    cancelled.len()
                                );
                            }
                            planners.abort_all();
                            workers.abort_all();
                        }
                    }
                }
            }
        }

        let final_md = render_swarm_final_summary(&goals, &subtasks);
        let saved_dir = run_log.complete(final_md.clone())?;
        push_swarm_log(
            &mut logs,
            &mut next_log_seq,
            None,
            "system",
            "system",
            format!(
                "Swarm session completed. Log saved to {}",
                saved_dir.display()
            ),
        );

        publish_snapshot(
            &snapshot_tx,
            &mut snap_revision,
            &run_id,
            &workspace_root_str,
            dry_run,
            true,
            true,
            Some(saved_dir.clone()),
            min_workers,
            max_workers,
            min_workers,
            0,
            0,
            &broker_for_loop,
            &goals,
            &subtasks,
            &logs,
        );

        if !gui_mode {
            println!("\n============================================================");
            println!("{final_md}");
            println!("[swarm run log saved: {}]", saved_dir.display());
            println!("============================================================");
        }

        Ok(saved_dir)
    });

    Ok(SwarmHandle {
        cmd_tx,
        snapshot_rx,
        broker,
        policy,
        grant_store,
        join_handle,
    })
}

/// CLI からの Swarm モード実行エントリポイント
pub async fn execute_swarm(
    cfg: &AppConfig,
    config_path: &Path,
    client: &OllamaClient,
    inv: SwarmInvocation,
) -> Result<()> {
    let interactive_console = inv.approval_mode != ApprovalMode::AutoSafeNonInteractive;
    let has_initial_task = inv
        .initial_task
        .as_deref()
        .map(str::trim)
        .is_some_and(|s| !s.is_empty());

    let handle = start_swarm_session(
        cfg,
        Some(config_path),
        client,
        SwarmSessionOptions {
            initial_task: inv.initial_task,
            approval_mode: inv.approval_mode,
            dry_run: inv.dry_run,
            keep_alive: inv.keep_alive && interactive_console,
            max_workers_override: inv.max_workers_override,
            gui_mode: false,
            broker: Some(ApprovalBroker::queued()),
            extra_locked_paths: Vec::new(),
        },
    )?;

    let init_snap = handle.snapshot();
    println!("\n============================================================");
    println!(
        "[Swarm Mode] {} (workers={}..={}, ollama_concurrency={}, dry_run={})",
        init_snap.run_id,
        init_snap.min_workers,
        init_snap.max_workers,
        cfg.swarm.ollama_concurrency.max(1),
        init_snap.dry_run
    );
    println!(
        "  - 役割の自動増減＆タスク細分化: 有効 (max_subtasks={})",
        cfg.swarm.max_subtasks_per_goal
    );
    println!(
        "  - 承認待ち時ノンブロッキング並列継続: 有効 (承認DB: {})",
        handle.grant_store().db_path_display()
    );
    if interactive_console {
        println!(
            "  - リアルタイム操作: テキスト入力でいつでも新規タスク追加 | `/y <ID>` 承認 | `/n <ID>` 却下 | `/show <ID>` 詳細 | `/status` 状況 | `/scale <N>` 並列数変更 | `/quit` 終了"
        );
    }
    println!("============================================================");

    if !has_initial_task && interactive_console {
        println!("\n[Swarm Ready] 実行したいタスクを入力してください（`/help` でコマンド一覧）:");
    }

    if !interactive_console {
        let _ = handle.join().await?;
        return Ok(());
    }

    let (console_tx, mut console_rx) = mpsc::unbounded_channel::<ConsoleInput>();
    spawn_detached_stdin_reader(console_tx);
    let mut sub_rx = handle.subscribe();
    let mut stdin_open = true;

    loop {
        if sub_rx.borrow().finished {
            break;
        }

        tokio::select! {
            changed = sub_rx.changed() => {
                if changed.is_err() || sub_rx.borrow().finished {
                    break;
                }
            }
            maybe_ev = console_rx.recv(), if stdin_open => {
                match maybe_ev {
                    None | Some(ConsoleInput::Eof) => {
                        stdin_open = false;
                        let _ = handle.set_keep_alive(false);
                    }
                    Some(ConsoleInput::Line(raw_line)) => {
                        let line = raw_line.trim();
                        if line.is_empty() {
                            continue;
                        }
                        if handle_cli_line(line, &handle) {
                            let _ = handle.shutdown();
                            break;
                        }
                    }
                }
            }
        }
    }

    let _ = handle.join().await?;
    Ok(())
}

fn handle_cli_line(line: &str, handle: &SwarmHandle) -> bool {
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
        print_snapshot_status(&handle.snapshot());
        return false;
    }

    if lower == "/pending" {
        let pending = handle.broker().list_pending();
        if pending.is_empty() {
            println!("[Pending Approvals] 現在承認待ちのリクエストはありません。");
        } else {
            println!("[Pending Approvals ({} items)]:", pending.len());
            for p in pending {
                println!(
                    "  - #{} [{}] `{}` (wait={}s, agent=`{}`, {})",
                    p.id,
                    p.kind,
                    p.target,
                    p.elapsed_secs(),
                    p.site_key,
                    p.scope_brief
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
            Ok(id) => match handle.broker().get_pending(id) {
                Some(p) => {
                    println!(
                        "\n=== Pending Approval #{} [{}] (wait={}s) ===\n  agent  : {}\n  target : {}\n  reason : {}\n  scope  : {}\n{}\n  -> `/y {id}` で承認 / `/n {id}` で却下",
                        p.id,
                        p.kind,
                        p.elapsed_secs(),
                        p.site_key,
                        p.target,
                        p.reason,
                        p.scope_brief,
                        p.detail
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
                let _ = handle.set_max_workers(n);
            }
            _ => println!("使い方: `/scale <1..=32>`"),
        }
        return false;
    }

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
        resolve_approval_command(handle.broker(), arg, true);
        return false;
    }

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
        resolve_approval_command(handle.broker(), arg, false);
        return false;
    }

    if let Some(rest) = line.strip_prefix("/quick ") {
        match rest.split_once(':') {
            Some((r, b)) if !r.trim().is_empty() && !b.trim().is_empty() => {
                let _ = handle.add_quick_role(r.trim(), b.trim());
            }
            _ => println!("使い方: `/quick <役割名> : <タスク指示>`"),
        }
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
    } else {
        let _ = handle.add_goal(new_goal_text);
    }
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

fn print_snapshot_status(snap: &SwarmSnapshot) {
    println!(
        "\n=== Swarm Status [rev={}] (active_compute={}/{}, waiting_approval={}, planners={}, scale={}..={}) ===",
        snap.revision,
        snap.active_computing_workers,
        snap.desired_pool,
        snap.waiting_approval_workers,
        snap.in_flight_planners,
        snap.min_workers,
        snap.max_workers
    );
    if snap.subtasks.is_empty() {
        println!("  (サブタスクはまだありません)");
        return;
    }
    for st in &snap.subtasks {
        let step_tag = if st.status == SwarmSubtaskStatus::Running {
            match &st.active_tool {
                Some(tool) => format!(" [step {}/{}: `{tool}`]", st.current_step, st.max_steps),
                None => format!(" [step {}/{}]", st.current_step, st.max_steps),
            }
        } else {
            String::new()
        };
        let approval_tag = st
            .waiting_approval
            .as_ref()
            .map(|(id, target)| format!(" [WAITING APPROVAL #{id} {target}]"))
            .unwrap_or_default();
        let deps = if st.depends_on.is_empty() {
            String::new()
        } else {
            let d: Vec<String> = st.depends_on.iter().map(|x| format!("T{x}")).collect();
            format!(" (deps: {})", d.join(","))
        };
        println!(
            "  - T{:<3} (G#{}) [{:<9}] role=`{}`{} : {}{}{}",
            st.id,
            st.goal_id,
            st.status.as_str(),
            st.role,
            deps,
            st.title,
            step_tag,
            approval_tag
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn publish_snapshot(
    snapshot_tx: &watch::Sender<SwarmSnapshot>,
    revision: &mut u64,
    run_id: &str,
    workspace_root: &str,
    dry_run: bool,
    is_idle: bool,
    finished: bool,
    saved_run_dir: Option<PathBuf>,
    min_workers: usize,
    max_workers: usize,
    desired_pool: usize,
    in_flight_planners: usize,
    in_flight_workers: usize,
    broker: &ApprovalBroker,
    goals: &BTreeMap<u64, String>,
    subtasks: &BTreeMap<u64, SubtaskNode>,
    logs: &VecDeque<SwarmLogEntry>,
) {
    *revision += 1;
    let pending = broker.list_pending();
    let waiting_approval_workers = broker.waiting_count();
    let active_computing_workers = in_flight_workers.saturating_sub(waiting_approval_workers);

    let goal_views = goals
        .iter()
        .map(|(&id, text)| SwarmGoalView {
            id,
            text: text.clone(),
        })
        .collect();

    let subtask_views = subtasks
        .values()
        .map(|st| {
            let waiting_approval = if st.status == SwarmSubtaskStatus::Running {
                pending
                    .iter()
                    .find(|p| p.site_key.starts_with(&st.site_prefix))
                    .map(|p| (p.id, format!("[{}] {}", p.kind, p.target)))
            } else {
                None
            };
            SwarmSubtaskView {
                id: st.id,
                goal_id: st.goal_id,
                local_slot: st.local_slot,
                role: st.role.clone(),
                role_prompt: st.role_prompt.clone(),
                title: st.title.clone(),
                instruction: st.instruction.clone(),
                depends_on: st.depends_on.clone(),
                site_prefix: st.site_prefix.clone(),
                status: st.status,
                current_step: st.current_step,
                max_steps: st.max_steps,
                active_tool: st.active_tool.clone(),
                waiting_approval,
                summary: st.summary.clone(),
            }
        })
        .collect();

    let snap = SwarmSnapshot {
        revision: *revision,
        run_id: run_id.to_string(),
        workspace_root: workspace_root.to_string(),
        dry_run,
        is_idle,
        finished,
        saved_run_dir,
        min_workers,
        max_workers,
        desired_pool,
        in_flight_planners,
        in_flight_workers,
        active_computing_workers,
        waiting_approval_workers,
        goals: goal_views,
        subtasks: subtask_views,
        recent_logs: logs.iter().cloned().collect(),
    };
    let _ = snapshot_tx.send_replace(snap);
}

fn push_swarm_log(
    logs: &mut VecDeque<SwarmLogEntry>,
    next_seq: &mut u64,
    subtask_id: Option<u64>,
    role: impl Into<String>,
    kind: impl Into<String>,
    message: impl Into<String>,
) {
    let seq = *next_seq;
    *next_seq += 1;
    if logs.len() >= MAX_SWARM_LOGS {
        logs.pop_front();
    }
    logs.push_back(SwarmLogEntry {
        seq,
        ts_unix_secs: RunStore::now_unix_secs(),
        subtask_id,
        role: role.into(),
        kind: kind.into(),
        message: message.into(),
    });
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
                .map_err(|_| anyhow!("ollama semaphore closed"))?;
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
    worker_max_steps: usize,
) -> Vec<u64> {
    let mut step_to_global: BTreeMap<usize, u64> = BTreeMap::new();
    let mut created_ids = Vec::with_capacity(items.len());
    let max_steps = worker_max_steps.max(1);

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
            format!(
                "あなたは `{role}` 担当エージェントです。割り当てられたサブタスクのみを遂行してください。"
            )
        } else {
            item.role_prompt.trim().to_string()
        };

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
                status: SwarmSubtaskStatus::Queued,
                current_step: 0,
                max_steps,
                active_tool: None,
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
            .filter(|t| t.status == SwarmSubtaskStatus::Failed)
            .map(|t| t.id)
            .collect();

        let mut cascaded = Vec::new();
        for st in subtasks.values() {
            if st.status == SwarmSubtaskStatus::Queued {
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
                node.status = SwarmSubtaskStatus::Failed;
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
        .filter(|t| t.status == SwarmSubtaskStatus::Completed)
        .map(|t| t.id)
        .collect();

    subtasks
        .values()
        .filter(|t| {
            t.status == SwarmSubtaskStatus::Queued
                && t.depends_on.iter().all(|d| completed.contains(d))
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
    prog_tx: mpsc::UnboundedSender<WorkerProgressEvent>,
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
        let _ = prog_tx.send(WorkerProgressEvent::StepStarted {
            subtask_id: spec.subtask_id,
            role: spec.role.clone(),
            step,
        });

        let req = ChatRequest {
            model: spec.model.clone(),
            messages: memory.messages().to_vec(),
            stream: false,
            tools: tools.clone(),
            options: Some(spec.options.clone()),
        };

        let resp_res = {
            match ollama_sem.acquire().await {
                Ok(_permit) => client.chat(&req).await,
                Err(_) => Err(anyhow!("ollama semaphore closed")),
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

        if !msg.content.trim().is_empty() {
            let _ = prog_tx.send(WorkerProgressEvent::AssistantNote {
                subtask_id: spec.subtask_id,
                role: spec.role.clone(),
                step,
                content: msg.content.clone(),
            });
        }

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
                let tool_label = raw.kind.as_str().to_string();
                let target_preview: String = raw.target.chars().take(100).collect();
                let _ = prog_tx.send(WorkerProgressEvent::ToolStarted {
                    subtask_id: spec.subtask_id,
                    role: spec.role.clone(),
                    step,
                    tool_name: tool_label.clone(),
                    args_preview: target_preview,
                });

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
                        let out_prev: String = out.replace('\n', " ").chars().take(160).collect();
                        let _ = prog_tx.send(WorkerProgressEvent::ToolFinished {
                            subtask_id: spec.subtask_id,
                            role: spec.role.clone(),
                            step,
                            tool_name: tool_label,
                            ok: !non_zero,
                            output_preview: out_prev,
                        });
                        fenced_results.push(format!("[{}:{}] {out}", raw.kind, raw.target));
                    }
                    Err(e) => {
                        fenced_failed = true;
                        let err_s = format!("ERROR ({}): {e}", raw.target);
                        let _ = audit.record(step, raw.kind.as_str(), false, &err_s);
                        let _ = prog_tx.send(WorkerProgressEvent::ToolFinished {
                            subtask_id: spec.subtask_id,
                            role: spec.role.clone(),
                            step,
                            tool_name: tool_label,
                            ok: false,
                            output_preview: err_s.chars().take(160).collect(),
                        });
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
            let site = CallSiteContext::new(format!(
                "swarm::{}::slot_{}::step_{}::call_{}",
                spec.role_slug, spec.local_slot, step, call_idx
            ));

            if !spec.gui_mode {
                println!(
                    "   [T{} `{}` | step {step}] tool `{name}`",
                    spec.subtask_id, spec.role
                );
            }

            let args_preview: String = call
                .function
                .arguments
                .to_string()
                .chars()
                .take(100)
                .collect();
            let _ = prog_tx.send(WorkerProgressEvent::ToolStarted {
                subtask_id: spec.subtask_id,
                role: spec.role.clone(),
                step,
                tool_name: name.clone(),
                args_preview,
            });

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
                        warn!(
                            subtask = spec.subtask_id,
                            role = %spec.role,
                            tool = %name,
                            error = %err,
                            "swarm worker tool error"
                        );
                        had_hard_error = true;
                        (format!("ERROR: {err}"), false)
                    }
                }
            };

            if ok {
                had_hard_error = false;
            }
            let _ = audit.record(step, name, ok, &tool_output);

            let out_preview: String = tool_output.replace('\n', " ").chars().take(160).collect();
            let _ = prog_tx.send(WorkerProgressEvent::ToolFinished {
                subtask_id: spec.subtask_id,
                role: spec.role.clone(),
                step,
                tool_name: name.clone(),
                ok,
                output_preview: out_preview,
            });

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
                st.status.as_str(),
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

use super::audit::AuditLogger;
use super::checkpoint::{
    is_approved_feedback, AgentLoopCheckpoint, CouncilCheckpoint, RunCheckpoint,
};
use super::council_log::{ActionProposal, CouncilLogStore};
use super::diff::unified_diff;
use super::hash::{sha256_hex, sha256_str, short_hash};
use super::sqlite_index::{DbStats, SqliteIndex};
use crate::guardrails::policy::PolicyEngine;
use crate::ollama::types::Message;
use crate::tools::registry::ToolRegistry;
use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub struct RawProposal {
    pub kind: String,   // "write_file" | "run_shell"
    pub target: String, // workspace-relative path or shell command
    pub content: String,
    pub closed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnRecord {
    pub seq: usize,
    pub round: usize,
    pub role: String, // "planner" | "reviewer" | "executor" | "assistant" | "tool"
    pub model: String,
    pub ts_unix_secs: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_eval_count: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eval_count: Option<u64>,
    #[serde(default)]
    pub truncated_by_repetition: bool,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProposalRecord {
    pub index: usize,
    pub kind: String, // "write_file" | "run_shell"
    pub target: String,
    pub payload: String,
    pub content_sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staged_rel_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff_rel_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub snapshot_rel_path: Option<String>,
    #[serde(default)]
    pub existed_before: bool,
    pub status: String, // "proposed" | "applied" | "skipped_identical" | "failed" | "rolled_back"
    pub applied: bool,
    pub result: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunMeta {
    pub schema_version: u32,
    pub id: String,
    #[serde(default)]
    pub task_id: String,
    pub mode: String,   // "council" | "agent_loop"
    pub status: String, // "running" | "completed" | "failed"
    pub created_at_unix_secs: u64,
    pub updated_at_unix_secs: u64,
    pub workspace_root: String,
    pub task: String,
    pub turn_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_from_run_id: Option<String>,
    #[serde(default)]
    pub resume_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkpoint_rel_path: Option<String>,
    #[serde(default)]
    pub proposals: Vec<ProposalRecord>,
    #[serde(default)]
    pub final_summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Debug, Clone)]
pub struct RunListEntry {
    pub id: String,
    pub mode: String,
    pub status: String,
    pub turn_count: usize,
    pub proposal_total: usize,
    pub proposal_applied: usize,
    pub resume_count: usize,
    pub task: String,
}

pub struct ApplyOutcome {
    pub saved_dir: PathBuf,
    pub lines: Vec<String>,
}

pub struct RunStore {
    runs_dir: PathBuf,
    legacy: CouncilLogStore,
    index: SqliteIndex,
}

impl RunStore {
    pub fn new(base_db_path: &Path) -> Result<Self> {
        let base_dir = base_db_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("./data"));
        let runs_dir = base_dir.join("runs");
        fs::create_dir_all(&runs_dir)
            .with_context(|| format!("failed to create runs dir: {}", runs_dir.display()))?;
        let legacy = CouncilLogStore::new(base_db_path)?;
        let index = SqliteIndex::open(base_db_path)?;
        let store = Self {
            runs_dir,
            legacy,
            index,
        };
        store.sync_existing_filesystem()?;
        Ok(store)
    }

    /// 既存の `./data/runs/` および `./data/meetings/` のうち SQLite 未登録分を自動バックフィルする
    fn sync_existing_filesystem(&self) -> Result<()> {
        if self.runs_dir.exists() {
            for item in fs::read_dir(&self.runs_dir)? {
                let item = item?;
                if !item.file_type()?.is_dir() {
                    continue;
                }
                let id = item.file_name().to_string_lossy().to_string();
                if self.index.has_run(&id)? {
                    continue;
                }
                let meta_path = item.path().join("meta.json");
                if let Ok(raw) = fs::read_to_string(&meta_path) {
                    if let Ok(mut meta) = serde_json::from_str::<RunMeta>(&raw) {
                        if meta.task_id.trim().is_empty() {
                            meta.task_id = meta.id.clone();
                        }
                        self.index.upsert_run(&meta)?;
                        let turns_rel = format!("runs/{}/turns.jsonl", meta.id);
                        if let Ok(turns) = self.load_turns(&meta.id) {
                            for t in &turns {
                                self.index.upsert_step(&meta.id, t, &turns_rel)?;
                            }
                        }
                    }
                }
            }
        }

        for legacy_id in self.legacy.list_ids()? {
            if self.index.has_run(&legacy_id)? {
                continue;
            }
            if let Ok(log) = self.legacy.load(&legacy_id) {
                let _ = self.index.import_legacy_meeting(&log);
            }
        }

        Ok(())
    }

    pub fn now_unix_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }

    pub fn run_dir(&self, run_id: &str) -> PathBuf {
        self.runs_dir.join(run_id)
    }

    fn allocate_run_id(&self, now_secs: u64) -> String {
        let base = format!("run-{now_secs}");
        if !self.runs_dir.join(&base).exists() {
            return base;
        }
        let mut suffix = 2u32;
        loop {
            let candidate = format!("run-{now_secs}-{suffix}");
            if !self.runs_dir.join(&candidate).exists() {
                return candidate;
            }
            suffix += 1;
        }
    }

    pub fn create_run(&self, mode: &str, workspace_root: &str, task: &str) -> Result<RunMeta> {
        self.create_run_with_parent(mode, workspace_root, task, None, None)
    }

    pub fn create_run_with_parent(
        &self,
        mode: &str,
        workspace_root: &str,
        task: &str,
        parent_task_id: Option<&str>,
        resume_from_run_id: Option<&str>,
    ) -> Result<RunMeta> {
        let now = Self::now_unix_secs();
        let id = self.allocate_run_id(now);
        let dir = self.run_dir(&id);
        fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create run directory: {}", dir.display()))?;
        fs::create_dir_all(dir.join("checkpoints"))?;

        let turns_path = dir.join("turns.jsonl");
        fs::write(&turns_path, b"")
            .with_context(|| format!("failed to create {}", turns_path.display()))?;

        let task_id = parent_task_id
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("task-{now}"));

        let meta = RunMeta {
            schema_version: 2,
            id,
            task_id,
            mode: mode.to_string(),
            status: "running".to_string(),
            created_at_unix_secs: now,
            updated_at_unix_secs: now,
            workspace_root: workspace_root.to_string(),
            task: task.to_string(),
            turn_count: 0,
            resume_from_run_id: resume_from_run_id.map(str::to_string),
            resume_count: usize::from(resume_from_run_id.is_some()),
            checkpoint_rel_path: None,
            proposals: Vec::new(),
            final_summary: String::new(),
            error: None,
        };
        self.save_meta_and_summary(&meta)?;
        Ok(meta)
    }

    /// 中断・失敗した既存 Run をその場で再開できるよう状態を更新する
    pub fn prepare_in_place_resume(
        &self,
        meta: &mut RunMeta,
        extra_note: Option<&str>,
    ) -> Result<()> {
        if meta.task_id.trim().is_empty() {
            meta.task_id = meta.id.clone();
        }
        meta.schema_version = meta.schema_version.max(2);
        meta.status = "running".to_string();
        meta.error = None;
        meta.resume_count += 1;
        meta.updated_at_unix_secs = Self::now_unix_secs();

        if let Some(note) = extra_note.map(str::trim).filter(|s| !s.is_empty()) {
            meta.task = format!("{}\n\n[Resume Note]: {note}", meta.task);
        }

        fs::create_dir_all(self.run_dir(&meta.id).join("checkpoints"))?;
        self.save_meta_and_summary(meta)
    }

    pub fn save_checkpoint(&self, meta: &mut RunMeta, cp: &RunCheckpoint) -> Result<()> {
        let dir = self.run_dir(&meta.id);
        let cp_dir = dir.join("checkpoints");
        fs::create_dir_all(&cp_dir)?;

        let step_rel = format!("checkpoints/step-{:03}.json", meta.turn_count);
        let payload = serde_json::to_string_pretty(cp).context("failed to serialize checkpoint")?;
        fs::write(dir.join(&step_rel), payload.as_bytes())?;
        fs::write(cp_dir.join("latest.json"), payload.as_bytes())?;

        meta.checkpoint_rel_path = Some(step_rel);
        meta.updated_at_unix_secs = Self::now_unix_secs();
        self.save_meta_and_summary(meta)
    }

    pub fn load_or_reconstruct_council_checkpoint(
        &self,
        meta: &RunMeta,
        workspace_context: &str,
        total_rounds: usize,
    ) -> Result<CouncilCheckpoint> {
        let latest_path = self.run_dir(&meta.id).join("checkpoints").join("latest.json");
        if latest_path.is_file() {
            if let Ok(raw) = fs::read_to_string(&latest_path) {
                if let Ok(RunCheckpoint::Council(mut cp)) =
                    serde_json::from_str::<RunCheckpoint>(&raw)
                {
                    cp.task = meta.task.clone();
                    cp.workspace_context = workspace_context.to_string();
                    cp.total_rounds = cp.total_rounds.max(total_rounds.max(1));
                    return Ok(cp);
                }
            }
        }

        // Phase 1 以前の実行やチェックポイント未作成ランを `turns.jsonl` から復元
        let turns = self.load_turns(&meta.id)?;
        let rounds_cap = total_rounds.max(1);
        let mut current_round = 1usize;
        let mut next_stage = "planner".to_string();
        let mut plan = String::new();
        let mut feedback = String::new();

        for t in turns {
            match t.role.as_str() {
                "planner" => {
                    current_round = t.round.max(1);
                    let unchanged = !plan.is_empty() && t.content.trim() == plan.trim();
                    plan = t.content;
                    next_stage = if unchanged {
                        "executor".to_string()
                    } else {
                        "reviewer".to_string()
                    };
                }
                "reviewer" => {
                    current_round = t.round.max(1);
                    feedback = t.content;
                    if is_approved_feedback(&feedback) || current_round >= rounds_cap {
                        next_stage = "executor".to_string();
                    } else {
                        current_round += 1;
                        next_stage = "planner".to_string();
                    }
                }
                "executor" => {
                    current_round = t.round.max(1);
                    next_stage = "done".to_string();
                }
                _ => {}
            }
        }

        Ok(CouncilCheckpoint {
            run_id: meta.id.clone(),
            task: meta.task.clone(),
            workspace_context: workspace_context.to_string(),
            total_rounds: rounds_cap,
            current_round,
            next_stage,
            plan,
            feedback,
            updated_at_unix_secs: Self::now_unix_secs(),
        })
    }

    pub fn load_or_reconstruct_agent_checkpoint(
        &self,
        meta: &RunMeta,
        system_prompt: &str,
        max_steps: usize,
        extra_note: Option<&str>,
    ) -> Result<AgentLoopCheckpoint> {
        let latest_path = self.run_dir(&meta.id).join("checkpoints").join("latest.json");
        if latest_path.is_file() {
            if let Ok(raw) = fs::read_to_string(&latest_path) {
                if let Ok(RunCheckpoint::AgentLoop(mut cp)) =
                    serde_json::from_str::<RunCheckpoint>(&raw)
                {
                    cp.max_steps = cp.max_steps.max(max_steps.max(1));
                    cp.task = meta.task.clone();
                    if let Some(note) = extra_note.map(str::trim).filter(|s| !s.is_empty()) {
                        cp.messages.push(Message {
                            role: "user".to_string(),
                            content: format!("追加の再開指示: {note}"),
                            tool_calls: None,
                        });
                    }
                    return Ok(cp);
                }
            }
        }

        let turns = self.load_turns(&meta.id)?;
        let mut messages = vec![
            Message {
                role: "system".to_string(),
                content: system_prompt.to_string(),
                tool_calls: None,
            },
            Message {
                role: "user".to_string(),
                content: meta.task.clone(),
                tool_calls: None,
            },
        ];

        let mut last_round = 0usize;
        for t in turns {
            last_round = last_round.max(t.round);
            if matches!(t.role.as_str(), "assistant" | "tool") {
                messages.push(Message {
                    role: t.role,
                    content: t.content,
                    tool_calls: None,
                });
            }
        }

        Ok(AgentLoopCheckpoint {
            run_id: meta.id.clone(),
            task: meta.task.clone(),
            next_step: (last_round + 1).max(1),
            max_steps: max_steps.max(1),
            messages,
            last_tool_signature: None,
            completed: false,
            updated_at_unix_secs: Self::now_unix_secs(),
        })
    }

    /// 長大なツール出力を `artifacts/` に保存して SQLite に記録し、参照用の相対パスを返す
    pub fn save_artifact(
        &self,
        meta: &RunMeta,
        step_seq: usize,
        tool_name: &str,
        full_output: &str,
    ) -> Result<String> {
        let dir = self.run_dir(&meta.id);
        let art_dir = dir.join("artifacts");
        fs::create_dir_all(&art_dir)?;

        let safe_tool = sanitize_filename(tool_name);
        let rel_inside_run = format!("artifacts/step-{step_seq:03}_{safe_tool}.txt");
        let full_path = dir.join(&rel_inside_run);
        fs::write(&full_path, full_output.as_bytes())
            .with_context(|| format!("failed to write artifact {}", full_path.display()))?;

        let digest = sha256_str(full_output);
        let now = Self::now_unix_secs();
        self.index.insert_artifact(
            &meta.id,
            step_seq,
            tool_name,
            &rel_inside_run,
            full_output.len(),
            &digest,
            now,
        )?;

        Ok(format!("data/runs/{}/{}", meta.id, rel_inside_run))
    }

    pub fn append_turn(&self, meta: &mut RunMeta, mut turn: TurnRecord) -> Result<()> {
        meta.turn_count += 1;
        turn.seq = meta.turn_count;
        meta.updated_at_unix_secs = Self::now_unix_secs();

        let turns_path = self.run_dir(&meta.id).join("turns.jsonl");
        let line = serde_json::to_string(&turn).context("failed to serialize TurnRecord")?;
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&turns_path)
            .with_context(|| format!("failed to open {}", turns_path.display()))?;
        writeln!(file, "{line}")?;

        let turns_rel = format!("runs/{}/turns.jsonl", meta.id);
        self.index.upsert_step(&meta.id, &turn, &turns_rel)?;
        self.save_meta_and_summary(meta)
    }

    pub fn stage_proposals(
        &self,
        meta: &mut RunMeta,
        policy: &PolicyEngine,
        raw_proposals: Vec<RawProposal>,
    ) -> Result<()> {
        let dir = self.run_dir(&meta.id);
        let has_file_proposal = raw_proposals.iter().any(|p| p.kind == "write_file");
        if has_file_proposal {
            fs::create_dir_all(dir.join("staged"))?;
            fs::create_dir_all(dir.join("diffs"))?;
        }

        let mut records = Vec::with_capacity(raw_proposals.len());

        for (i, raw) in raw_proposals.into_iter().enumerate() {
            let index = i + 1;
            let content_sha256 = sha256_str(&raw.content);

            if !raw.closed {
                records.push(ProposalRecord {
                    index,
                    kind: raw.kind,
                    target: raw.target,
                    payload: format!("{} bytes (unclosed)", raw.content.len()),
                    content_sha256,
                    before_hash: None,
                    after_hash: None,
                    staged_rel_path: None,
                    diff_rel_path: None,
                    snapshot_rel_path: None,
                    existed_before: false,
                    status: "failed".to_string(),
                    applied: false,
                    result: "ERROR: 提案コードブロックが閉じられていないため適用対象外にしました"
                        .to_string(),
                });
                continue;
            }

            if raw.kind == "write_file" {
                let safe_name = sanitize_filename(&raw.target);
                let staged_rel = format!("staged/{index:03}_{safe_name}");
                let diff_rel = format!("diffs/{index:03}_{safe_name}.patch");

                fs::write(dir.join(&staged_rel), raw.content.as_bytes()).with_context(|| {
                    format!(
                        "failed to write staged file: {}",
                        dir.join(&staged_rel).display()
                    )
                })?;

                match policy.resolve_writable_path(&raw.target) {
                    Ok(resolved) => {
                        let (existed_before, before_hash, patch_text) = if resolved.is_file() {
                            let existing_bytes = fs::read(&resolved).unwrap_or_default();
                            let b_hash = sha256_hex(&existing_bytes);
                            let existing_str = String::from_utf8_lossy(&existing_bytes);
                            let patch =
                                unified_diff(&raw.target, Some(&existing_str), &raw.content);
                            (true, Some(b_hash), patch)
                        } else {
                            let patch = unified_diff(&raw.target, None, &raw.content);
                            (false, None, patch)
                        };

                        fs::write(dir.join(&diff_rel), patch_text.as_bytes())?;

                        let note = if before_hash.as_deref() == Some(content_sha256.as_str()) {
                            "pending (already identical to workspace file)"
                        } else {
                            "pending (review with `logs diff` / `logs show`, apply with `logs apply`)"
                        };

                        records.push(ProposalRecord {
                            index,
                            kind: "write_file".to_string(),
                            target: raw.target,
                            payload: format!("{} bytes", raw.content.len()),
                            content_sha256,
                            before_hash,
                            after_hash: None,
                            staged_rel_path: Some(staged_rel),
                            diff_rel_path: Some(diff_rel),
                            snapshot_rel_path: None,
                            existed_before,
                            status: "proposed".to_string(),
                            applied: false,
                            result: note.to_string(),
                        });
                    }
                    Err(e) => {
                        records.push(ProposalRecord {
                            index,
                            kind: "write_file".to_string(),
                            target: raw.target,
                            payload: format!("{} bytes", raw.content.len()),
                            content_sha256,
                            before_hash: None,
                            after_hash: None,
                            staged_rel_path: Some(staged_rel),
                            diff_rel_path: None,
                            snapshot_rel_path: None,
                            existed_before: false,
                            status: "failed".to_string(),
                            applied: false,
                            result: format!("ERROR: {e}"),
                        });
                    }
                }
            } else if raw.kind == "run_shell" {
                records.push(ProposalRecord {
                    index,
                    kind: "run_shell".to_string(),
                    target: raw.target.clone(),
                    payload: raw.target,
                    content_sha256,
                    before_hash: None,
                    after_hash: None,
                    staged_rel_path: None,
                    diff_rel_path: None,
                    snapshot_rel_path: None,
                    existed_before: false,
                    status: "proposed".to_string(),
                    applied: false,
                    result: "pending (check with `logs show` and run `logs apply --allow-shell`)"
                        .to_string(),
                });
            }
        }

        meta.proposals = records;
        meta.updated_at_unix_secs = Self::now_unix_secs();
        self.save_meta_and_summary(meta)
    }

    pub fn complete_run(&self, meta: &mut RunMeta, final_summary: String) -> Result<PathBuf> {
        meta.status = "completed".to_string();
        meta.final_summary = final_summary;
        meta.error = None;
        meta.updated_at_unix_secs = Self::now_unix_secs();
        self.save_meta_and_summary(meta)?;
        Ok(self.run_dir(&meta.id))
    }

    pub fn fail_run(&self, meta: &mut RunMeta, err_msg: &str) -> Result<PathBuf> {
        meta.status = "failed".to_string();
        meta.error = Some(err_msg.to_string());
        meta.updated_at_unix_secs = Self::now_unix_secs();
        self.save_meta_and_summary(meta)?;
        Ok(self.run_dir(&meta.id))
    }

    pub async fn apply_run_proposals(
        &self,
        meta: &mut RunMeta,
        policy: &PolicyEngine,
        registry: &ToolRegistry,
        audit: Option<&AuditLogger>,
        force: bool,
    ) -> Result<Vec<String>> {
        let run_id = meta.id.clone();
        let dir = self.run_dir(&run_id);
        let mut messages = Vec::new();
        let mut step_idx = 0usize;

        for p in &mut meta.proposals {
            if !force && matches!(p.status.as_str(), "applied" | "skipped_identical") {
                messages.push(format!(
                    "#{} [{}] {} -> skipped (already {})",
                    p.index, p.kind, p.target, p.status
                ));
                continue;
            }

            if p.kind == "write_file" {
                let Some(staged_rel) = p.staged_rel_path.clone() else {
                    messages.push(format!(
                        "#{} [write_file] {} -> skipped ({})",
                        p.index, p.target, p.result
                    ));
                    continue;
                };

                let staged_path = dir.join(&staged_rel);
                let body = match fs::read_to_string(&staged_path) {
                    Ok(s) => s,
                    Err(e) => {
                        p.status = "failed".to_string();
                        p.applied = false;
                        p.result = format!("ERROR: failed to read staged file: {e}");
                        messages.push(format!(
                            "#{} [write_file] {} (applied=false) -> {}",
                            p.index, p.target, p.result
                        ));
                        continue;
                    }
                };

                let resolved = match policy.resolve_writable_path(&p.target) {
                    Ok(r) => r,
                    Err(e) => {
                        p.status = "failed".to_string();
                        p.applied = false;
                        p.result = format!("ERROR: {e}");
                        messages.push(format!(
                            "#{} [write_file] {} (applied=false) -> {}",
                            p.index, p.target, p.result
                        ));
                        continue;
                    }
                };

                if resolved.is_file() {
                    let current_bytes = fs::read(&resolved).with_context(|| {
                        format!("failed to read existing target {}", resolved.display())
                    })?;
                    let curr_hash = sha256_hex(&current_bytes);
                    p.existed_before = true;
                    p.before_hash = Some(curr_hash.clone());

                    if !force && curr_hash == p.content_sha256 {
                        p.after_hash = Some(curr_hash.clone());
                        p.status = "skipped_identical".to_string();
                        p.applied = true;
                        p.result = format!(
                            "skipped (already identical sha256={})",
                            short_hash(Some(&curr_hash))
                        );
                        if let Some(logger) = audit {
                            step_idx += 1;
                            let _ =
                                logger.record(step_idx, "write_file_identical", true, &p.result);
                        }
                        messages.push(format!(
                            "#{} [write_file] {} (applied=true) -> {}",
                            p.index, p.target, p.result
                        ));
                        continue;
                    }

                    fs::create_dir_all(dir.join("snapshots"))?;
                    let safe_name = sanitize_filename(&p.target);
                    let snap_rel = format!("snapshots/{:03}_{safe_name}.bak", p.index);
                    fs::write(dir.join(&snap_rel), &current_bytes)?;
                    p.snapshot_rel_path = Some(snap_rel);

                    fs::create_dir_all(dir.join("diffs"))?;
                    let diff_rel = p
                        .diff_rel_path
                        .clone()
                        .unwrap_or_else(|| format!("diffs/{:03}_{safe_name}.patch", p.index));
                    let existing_str = String::from_utf8_lossy(&current_bytes);
                    let patch = unified_diff(&p.target, Some(&existing_str), &body);
                    fs::write(dir.join(&diff_rel), patch.as_bytes())?;
                    p.diff_rel_path = Some(diff_rel);
                } else {
                    p.existed_before = false;
                    p.before_hash = None;
                    p.snapshot_rel_path = None;
                }

                step_idx += 1;
                let res = registry
                    .dispatch(
                        "write_file",
                        serde_json::json!({ "path": p.target, "content": body }),
                    )
                    .await;

                match res {
                    Ok(out) => {
                        let after_hash = fs::read(&resolved).ok().map(|b| sha256_hex(&b));
                        p.after_hash = after_hash;
                        p.status = "applied".to_string();
                        p.applied = true;
                        p.result = out;
                        if let Some(logger) = audit {
                            let _ = logger.record(step_idx, "write_file", true, &p.result);
                        }
                    }
                    Err(e) => {
                        p.status = "failed".to_string();
                        p.applied = false;
                        p.result = format!("ERROR: {e}");
                        if let Some(logger) = audit {
                            let _ = logger.record(step_idx, "write_file", false, &p.result);
                        }
                    }
                }

                messages.push(format!(
                    "#{} [write_file] {} (applied={}, before={}, after={}) -> {}",
                    p.index,
                    p.target,
                    p.applied,
                    short_hash(p.before_hash.as_deref()),
                    short_hash(p.after_hash.as_deref()),
                    p.result
                ));
            } else if p.kind == "run_shell" {
                step_idx += 1;
                let res = registry
                    .dispatch("run_shell", serde_json::json!({ "command": p.target }))
                    .await;

                match res {
                    Ok(out) => {
                        p.payload = out.lines().next().unwrap_or("").to_string();
                        p.status = "applied".to_string();
                        p.applied = true;
                        p.result = out;
                        if let Some(logger) = audit {
                            let _ = logger.record(step_idx, "run_shell", true, &p.result);
                        }
                    }
                    Err(e) => {
                        p.status = "failed".to_string();
                        p.applied = false;
                        p.result = format!("ERROR: {e}");
                        if let Some(logger) = audit {
                            let _ = logger.record(step_idx, "run_shell", false, &p.result);
                        }
                    }
                }

                messages.push(format!(
                    "#{} [run_shell] {} (applied={}) -> {}",
                    p.index, p.target, p.applied, p.result
                ));
            }
        }

        meta.updated_at_unix_secs = Self::now_unix_secs();
        self.save_meta_and_summary(meta)?;
        Ok(messages)
    }

    pub fn list_entries(
        &self,
        status_filter: Option<&str>,
        limit: usize,
    ) -> Result<Vec<RunListEntry>> {
        self.index.list_runs(status_filter, limit)
    }

    pub fn search_entries(&self, keyword: &str, limit: usize) -> Result<Vec<RunListEntry>> {
        self.index.search_runs(keyword, limit)
    }

    pub fn db_stats(&self) -> Result<DbStats> {
        self.index.stats()
    }

    pub fn resolve_id(&self, id_or_latest: &str) -> Result<String> {
        if id_or_latest == "latest" {
            return self
                .list_entries(None, 1)?
                .into_iter()
                .next()
                .map(|e| e.id)
                .context("no run or meeting logs found yet");
        }
        if self.run_dir(id_or_latest).join("meta.json").is_file()
            || self.legacy.exists(id_or_latest)
        {
            return Ok(id_or_latest.to_string());
        }
        bail!("run/meeting log not found: {id_or_latest}");
    }

    /// `--resume` 用に再開対象 Run ID を解決する (`latest` は直近の `failed` または `running` を優先選択)
    pub fn resolve_resume_target(&self, id_or_latest: &str) -> Result<String> {
        if id_or_latest == "latest" {
            if let Some(id) = self.index.find_latest_resumable_id()? {
                return Ok(id);
            }
            bail!(
                "再開可能な中断・失敗ラン (status=failed / running) が見つかりません。\n完了済みランを引き継いで追加指示を出す場合は `cargo run -- run --resume <RUN_ID> \"追加指示\"` を指定してください。"
            );
        }
        if self.run_dir(id_or_latest).join("meta.json").is_file() {
            return Ok(id_or_latest.to_string());
        }
        if self.legacy.exists(id_or_latest) {
            bail!(
                "{id_or_latest} は旧形式 (data/meetings/) のログのため `--resume` には対応していません。"
            );
        }
        bail!("指定された実行 ID が見つかりません: {id_or_latest}");
    }

    pub fn load_meta(&self, id: &str) -> Result<RunMeta> {
        let meta_path = self.run_dir(id).join("meta.json");
        let raw = fs::read_to_string(&meta_path)
            .with_context(|| format!("run meta.json not found: {}", meta_path.display()))?;
        let mut meta: RunMeta = serde_json::from_str(&raw).context("failed to parse meta.json")?;
        if meta.task_id.trim().is_empty() {
            meta.task_id = meta.id.clone();
        }
        Ok(meta)
    }

    pub fn load_turns(&self, run_id: &str) -> Result<Vec<TurnRecord>> {
        let turns_path = self.run_dir(run_id).join("turns.jsonl");
        if !turns_path.is_file() {
            return Ok(Vec::new());
        }
        let raw = fs::read_to_string(&turns_path)
            .with_context(|| format!("failed to read {}", turns_path.display()))?;
        let mut out = Vec::new();
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(rec) = serde_json::from_str::<TurnRecord>(trimmed) {
                out.push(rec);
            }
        }
        Ok(out)
    }

    pub fn load_markdown(&self, id_or_latest: &str) -> Result<String> {
        let id = self.resolve_id(id_or_latest)?;
        let summary_path = self.run_dir(&id).join("summary.md");
        if summary_path.is_file() {
            return fs::read_to_string(&summary_path)
                .with_context(|| format!("failed to read {}", summary_path.display()));
        }
        if self.legacy.exists(&id) {
            return self.legacy.load_markdown(&id);
        }
        bail!("markdown log not found for: {id}");
    }

    fn maybe_restage_unapplied(&self, meta: &mut RunMeta, policy: &PolicyEngine) -> Result<()> {
        if meta.final_summary.trim().is_empty() {
            return Ok(());
        }
        let any_applied_or_rolled_back = meta
            .proposals
            .iter()
            .any(|p| p.applied || p.status == "rolled_back");
        if any_applied_or_rolled_back {
            return Ok(());
        }
        let needs_repair = meta.proposals.is_empty()
            || meta
                .proposals
                .iter()
                .any(|p| p.status == "failed" && p.result.contains("閉じられていない"));
        if !needs_repair {
            return Ok(());
        }

        let raws = extract_raw_proposals(&meta.final_summary);
        let new_valid = raws.iter().filter(|r| r.closed).count();
        let old_valid = meta
            .proposals
            .iter()
            .filter(|p| p.status != "failed")
            .count();

        if new_valid > old_valid || raws.len() > meta.proposals.len() {
            self.stage_proposals(meta, policy, raws)?;
        }
        Ok(())
    }

    pub fn render_diffs(&self, id_or_latest: &str, policy: &PolicyEngine) -> Result<String> {
        let id = self.resolve_id(id_or_latest)?;
        let dir = self.run_dir(&id);
        if dir.join("meta.json").is_file() {
            let mut meta = self.load_meta(&id)?;
            let _ = self.maybe_restage_unapplied(&mut meta, policy);
            if meta.proposals.is_empty() {
                return Ok(format!("{id} には提案 (`file:` / `cmd`) がありません。"));
            }
            let mut out = String::new();
            out.push_str(&format!("# Diffs & Proposals for {id}\n"));
            out.push_str(&format!("Task: {}\n\n", meta.task));

            for p in &meta.proposals {
                if p.kind == "write_file" {
                    out.push_str(&format!(
                        "## #{} [write_file] `{}` (status={}, before={}, proposed={})\n\n",
                        p.index,
                        p.target,
                        p.status,
                        short_hash(p.before_hash.as_deref()),
                        short_hash(Some(&p.content_sha256))
                    ));
                    if let Some(diff_rel) = &p.diff_rel_path {
                        let patch = fs::read_to_string(dir.join(diff_rel))
                            .unwrap_or_else(|_| "(diff file missing)\n".to_string());
                        out.push_str(&patch);
                        if !patch.ends_with('\n') {
                            out.push('\n');
                        }
                    } else {
                        out.push_str(&format!("(no diff available: {})\n", p.result));
                    }
                    out.push('\n');
                } else {
                    out.push_str(&format!(
                        "## #{} [run_shell] (status={})\n  cmd: `{}`\n\n",
                        p.index, p.status, p.target
                    ));
                }
            }
            return Ok(out);
        }

        let log = self.legacy.load(&id)?;
        let raws = extract_raw_proposals(&log.final_summary);
        if raws.is_empty() {
            return Ok(format!("{id} には提案 (`file:` / `cmd`) がありません。"));
        }
        let mut out = String::new();
        out.push_str(&format!("# Diffs & Proposals for {id} (legacy meeting)\n"));
        out.push_str(&format!("Task: {}\n\n", log.task));
        for (i, raw) in raws.iter().enumerate() {
            let idx = i + 1;
            if raw.kind == "write_file" {
                out.push_str(&format!("## #{idx} [write_file] `{}`\n\n", raw.target));
                if !raw.closed {
                    out.push_str("(ERROR: unclosed code fence)\n\n");
                    continue;
                }
                let patch = match policy.resolve_writable_path(&raw.target) {
                    Ok(resolved) if resolved.is_file() => {
                        let bytes = fs::read(&resolved).unwrap_or_default();
                        let existing = String::from_utf8_lossy(&bytes);
                        unified_diff(&raw.target, Some(&existing), &raw.content)
                    }
                    Ok(_) => unified_diff(&raw.target, None, &raw.content),
                    Err(e) => format!("(ERROR: {e})\n"),
                };
                out.push_str(&patch);
                out.push('\n');
            } else {
                out.push_str(&format!(
                    "## #{idx} [run_shell]\n  cmd: `{}`\n\n",
                    raw.target
                ));
            }
        }
        Ok(out)
    }

    pub async fn apply_by_id(
        &self,
        id_or_latest: &str,
        policy: &PolicyEngine,
        registry: &ToolRegistry,
        audit: Option<&AuditLogger>,
        force: bool,
    ) -> Result<ApplyOutcome> {
        let id = self.resolve_id(id_or_latest)?;
        let dir = self.run_dir(&id);

        if dir.join("meta.json").is_file() {
            let mut meta = self.load_meta(&id)?;
            self.maybe_restage_unapplied(&mut meta, policy)?;
            if meta.proposals.is_empty() {
                return Ok(ApplyOutcome {
                    saved_dir: dir,
                    lines: vec![format!(
                        "{} には適用可能な `file:` / `cmd` ブロックがありません。",
                        meta.id
                    )],
                });
            }

            let all_done = meta
                .proposals
                .iter()
                .all(|p| matches!(p.status.as_str(), "applied" | "skipped_identical"));
            if all_done && !force {
                bail!(
                    "{} の提案はすべて適用済みです。再適用する場合は `--force` を付けてください。",
                    meta.id
                );
            }

            let lines = self
                .apply_run_proposals(&mut meta, policy, registry, audit, force)
                .await?;
            return Ok(ApplyOutcome {
                saved_dir: dir,
                lines,
            });
        }

        let mut log = self.legacy.load(&id)?;
        if !log.proposals.is_empty() && log.proposals.iter().all(|p| p.applied) && !force {
            bail!(
                "{} の提案はすべて適用済みです。再適用する場合は `--force` を付けてください。",
                log.id
            );
        }

        let raws = extract_raw_proposals(&log.final_summary);
        if raws.is_empty() {
            return Ok(ApplyOutcome {
                saved_dir: PathBuf::from(format!("./data/meetings/{id}")),
                lines: vec![format!(
                    "{} には適用可能な `file:` / `cmd` ブロックがありません。",
                    log.id
                )],
            });
        }

        let mut legacy_proposals = Vec::new();
        let mut lines = Vec::new();
        for (i, raw) in raws.into_iter().enumerate() {
            let step = i + 1;
            if !raw.closed {
                let msg = "ERROR: 提案コードブロックが閉じられていないためスキップしました"
                    .to_string();
                lines.push(format!(
                    "[{}] {} (applied=false) -> {}",
                    raw.kind, raw.target, msg
                ));
                legacy_proposals.push(ActionProposal {
                    kind: raw.kind,
                    target: raw.target,
                    payload: "unclosed".to_string(),
                    applied: false,
                    result: msg,
                });
                continue;
            }
            if raw.kind == "write_file" {
                let res = registry
                    .dispatch(
                        "write_file",
                        serde_json::json!({ "path": raw.target, "content": raw.content }),
                    )
                    .await;
                match res {
                    Ok(out) => {
                        if let Some(logger) = audit {
                            let _ = logger.record(step, "write_file", true, &out);
                        }
                        lines.push(format!(
                            "[write_file] {} (applied=true) -> {}",
                            raw.target, out
                        ));
                        legacy_proposals.push(ActionProposal {
                            kind: "write_file".to_string(),
                            target: raw.target,
                            payload: format!("{} bytes", raw.content.len()),
                            applied: true,
                            result: out,
                        });
                    }
                    Err(e) => {
                        let msg = format!("ERROR: {e}");
                        if let Some(logger) = audit {
                            let _ = logger.record(step, "write_file", false, &msg);
                        }
                        lines.push(format!(
                            "[write_file] {} (applied=false) -> {}",
                            raw.target, msg
                        ));
                        legacy_proposals.push(ActionProposal {
                            kind: "write_file".to_string(),
                            target: raw.target,
                            payload: format!("{} bytes", raw.content.len()),
                            applied: false,
                            result: msg,
                        });
                    }
                }
            } else if raw.kind == "run_shell" {
                let res = registry
                    .dispatch("run_shell", serde_json::json!({ "command": raw.target }))
                    .await;
                match res {
                    Ok(out) => {
                        if let Some(logger) = audit {
                            let _ = logger.record(step, "run_shell", true, &out);
                        }
                        lines.push(format!(
                            "[run_shell] {} (applied=true) -> {}",
                            raw.target, out
                        ));
                        legacy_proposals.push(ActionProposal {
                            kind: "run_shell".to_string(),
                            target: raw.target,
                            payload: out.lines().next().unwrap_or("").to_string(),
                            applied: true,
                            result: out,
                        });
                    }
                    Err(e) => {
                        let msg = format!("ERROR: {e}");
                        if let Some(logger) = audit {
                            let _ = logger.record(step, "run_shell", false, &msg);
                        }
                        lines.push(format!(
                            "[run_shell] {} (applied=false) -> {}",
                            raw.target, msg
                        ));
                        legacy_proposals.push(ActionProposal {
                            kind: "run_shell".to_string(),
                            target: raw.target,
                            payload: String::new(),
                            applied: false,
                            result: msg,
                        });
                    }
                }
            }
        }

        log.proposals = legacy_proposals;
        let saved_dir = self.legacy.save(&log)?;
        let _ = self.index.import_legacy_meeting(&log);
        Ok(ApplyOutcome { saved_dir, lines })
    }

    pub fn rollback_by_id(
        &self,
        id_or_latest: &str,
        policy: &PolicyEngine,
        audit: Option<&AuditLogger>,
        force: bool,
    ) -> Result<(PathBuf, Vec<String>)> {
        let id = self.resolve_id(id_or_latest)?;
        let dir = self.run_dir(&id);
        if !dir.join("meta.json").is_file() {
            bail!(
                "{id} は旧形式 (data/meetings/) のログで適用前スナップショットが無いため、自動ロールバックできません。"
            );
        }

        let mut meta = self.load_meta(&id)?;
        let has_rollback_targets = meta
            .proposals
            .iter()
            .any(|p| p.kind == "write_file" && p.status == "applied");
        if !has_rollback_targets {
            bail!("{id} にはロールバック可能な適用済みファイル編集がありません。");
        }

        let mut messages = Vec::new();
        let mut step_idx = 0usize;

        for p in meta.proposals.iter_mut().rev() {
            if p.kind != "write_file" || p.status != "applied" {
                continue;
            }

            let resolved = policy.resolve_writable_path(&p.target)?;

            if !force && resolved.is_file() {
                let curr_bytes = fs::read(&resolved)?;
                let curr_hash = sha256_hex(&curr_bytes);
                if let Some(expected_after) = &p.after_hash {
                    if &curr_hash != expected_after {
                        bail!(
                            "`{}` は適用後に変更されています (expected={}, current={})。上書きして戻す場合は `--force` を指定してください。",
                            p.target,
                            short_hash(Some(expected_after)),
                            short_hash(Some(&curr_hash))
                        );
                    }
                }
            }

            step_idx += 1;
            if p.existed_before {
                let snap_rel = p.snapshot_rel_path.as_ref().with_context(|| {
                    format!(
                        "snapshot path missing for proposal #{} ({})",
                        p.index, p.target
                    )
                })?;
                let snap_bytes = fs::read(dir.join(snap_rel)).with_context(|| {
                    format!("failed to read snapshot {}", dir.join(snap_rel).display())
                })?;
                if let Some(parent) = resolved.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&resolved, &snap_bytes)?;
                let restored_hash = sha256_hex(&snap_bytes);
                p.after_hash = Some(restored_hash.clone());
                p.status = "rolled_back".to_string();
                p.applied = false;
                p.result = format!(
                    "rolled back to snapshot (sha256={})",
                    short_hash(Some(&restored_hash))
                );
            } else {
                if resolved.is_file() {
                    fs::remove_file(&resolved)?;
                }
                p.after_hash = None;
                p.status = "rolled_back".to_string();
                p.applied = false;
                p.result = "rolled back (removed newly created file)".to_string();
            }

            if let Some(logger) = audit {
                let _ = logger.record(
                    step_idx,
                    "rollback_file",
                    true,
                    &format!("{}: {}", p.target, p.result),
                );
            }
            messages.push(format!(
                "#{} [rollback] {} -> {}",
                p.index, p.target, p.result
            ));
        }

        meta.updated_at_unix_secs = Self::now_unix_secs();
        self.save_meta_and_summary(&meta)?;
        Ok((dir, messages))
    }

    fn save_meta_and_summary(&self, meta: &RunMeta) -> Result<()> {
        let dir = self.run_dir(&meta.id);
        fs::create_dir_all(&dir)?;

        let meta_path = dir.join("meta.json");
        fs::write(&meta_path, serde_json::to_string_pretty(meta)?)
            .with_context(|| format!("failed to write {}", meta_path.display()))?;

        let turns = self.load_turns(&meta.id).unwrap_or_default();
        let md = Self::render_summary_markdown(meta, &turns);
        let summary_path = dir.join("summary.md");
        fs::write(&summary_path, md)
            .with_context(|| format!("failed to write {}", summary_path.display()))?;

        self.index.upsert_run(meta)?;
        Ok(())
    }

    fn render_summary_markdown(meta: &RunMeta, turns: &[TurnRecord]) -> String {
        let mut out = String::new();
        out.push_str(&format!("# {}\n\n", meta.id));
        out.push_str(&format!(
            "- Task ID: `{}`\n- Mode: `{}`\n- Status: `{}`\n- Workspace: `{}`\n- Resumed Count: `{}`\n",
            if meta.task_id.is_empty() {
                meta.id.as_str()
            } else {
                meta.task_id.as_str()
            },
            meta.mode,
            meta.status,
            meta.workspace_root,
            meta.resume_count,
        ));
        if let Some(parent_run) = &meta.resume_from_run_id {
            out.push_str(&format!("- Resumed From: `{parent_run}`\n"));
        }
        if let Some(cp_rel) = &meta.checkpoint_rel_path {
            out.push_str(&format!("- Latest Checkpoint: `{cp_rel}`\n"));
        }
        out.push_str(&format!(
            "- Created (unix): `{}`\n- Updated (unix): `{}`\n- Task: {}\n\n",
            meta.created_at_unix_secs, meta.updated_at_unix_secs, meta.task
        ));

        if let Some(err) = &meta.error {
            out.push_str(&format!("## エラー情報\n\n```\n{err}\n```\n\n"));
        }

        if !turns.is_empty() {
            out.push_str("## 実行ターンログ (`turns.jsonl`)\n\n");
            for t in turns {
                let trunc_note = if t.truncated_by_repetition {
                    " [repetition-truncated]"
                } else {
                    ""
                };
                out.push_str(&format!(
                    "### Turn #{} (Round {}) — {} (`{}`){}\n\n{}\n\n",
                    t.seq, t.round, t.role, t.model, trunc_note, t.content
                ));
            }
        }

        if !meta.proposals.is_empty() {
            out.push_str("## 提案・ハッシュ・実行記録\n\n");
            for p in &meta.proposals {
                out.push_str(&format!(
                    "- **#{} {}** `{}` (`status={}`, `applied={}`)\n  - proposed_sha256: `{}`\n  - before_hash: `{}` / after_hash: `{}`\n",
                    p.index,
                    p.kind,
                    p.target,
                    p.status,
                    p.applied,
                    short_hash(Some(&p.content_sha256)),
                    short_hash(p.before_hash.as_deref()),
                    short_hash(p.after_hash.as_deref()),
                ));
                if let Some(diff_rel) = &p.diff_rel_path {
                    out.push_str(&format!("  - diff: `{diff_rel}`\n"));
                }
                if let Some(snap_rel) = &p.snapshot_rel_path {
                    out.push_str(&format!("  - snapshot: `{snap_rel}`\n"));
                }
                out.push_str(&format!(
                    "  - result: `{}`\n",
                    p.result.replace('\n', " / ")
                ));
            }
            out.push('\n');
        }

        if !meta.final_summary.is_empty() {
            out.push_str("## 最終まとめ\n\n");
            out.push_str(&meta.final_summary);
            if !meta.final_summary.ends_with('\n') {
                out.push('\n');
            }
        }

        out
    }
}

fn sanitize_filename(rel_path: &str) -> String {
    let mut s = String::with_capacity(rel_path.len());
    for ch in rel_path.chars() {
        if ch.is_ascii_alphanumeric() || matches!(ch, '.' | '-' | '_') {
            s.push(ch);
        } else {
            s.push('_');
        }
    }
    let trimmed = s.trim_matches('_');
    if trimmed.is_empty() {
        "target".to_string()
    } else {
        trimmed.chars().take(80).collect()
    }
}

const KNOWN_CODE_LANGS: &[&str] = &[
    "rust", "rs", "toml", "json", "markdown", "md", "powershell", "ps1", "sh", "bash", "bat",
    "txt", "yaml", "yml", "python", "py", "javascript", "js", "typescript", "ts", "html", "css",
    "sql", "c", "cpp", "h", "hpp", "java", "go",
];

fn count_leading_backticks(s: &str) -> usize {
    s.bytes().take_while(|&b| b == b'`').count()
}

fn pure_backtick_count(trimmed: &str) -> Option<usize> {
    let ticks = count_leading_backticks(trimmed);
    if ticks >= 3 && trimmed.len() == ticks {
        Some(ticks)
    } else {
        None
    }
}

fn is_markdown_or_text_target(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    lower.ends_with(".md")
        || lower.ends_with(".markdown")
        || lower.ends_with(".mdx")
        || lower.ends_with(".txt")
}

fn is_known_code_lang(s: &str) -> bool {
    let low = s.trim().to_ascii_lowercase();
    KNOWN_CODE_LANGS.contains(&low.as_str())
}

fn file_extension_lower(path: &str) -> String {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

fn is_trailing_prose_or_hr(trimmed: &str) -> bool {
    if matches!(trimmed, "---" | "***" | "___") {
        return true;
    }
    trimmed
        .chars()
        .next()
        .is_some_and(|ch| !ch.is_ascii())
}

fn trim_unclosed_tail_lines(lines: &[&str]) -> usize {
    let mut end = lines.len();
    while end > 0 && lines[end - 1].trim().is_empty() {
        end -= 1;
    }
    while end > 1 {
        let last_s = lines[end - 1].trim();
        if is_trailing_prose_or_hr(last_s) {
            end -= 1;
            while end > 0 && lines[end - 1].trim().is_empty() {
                end -= 1;
            }
        } else {
            break;
        }
    }
    end
}

/// 閉じバッククォートが省略された C/Rust/JSON/JS 等のコードが構文的に完結しているか検証する。
/// 途中でトークン上限に達して切れたコード（括弧や文字列が未閉鎖）は `None` を返して安全に拒否する。
fn check_balanced_code_prefix(lines: &[&str], ext: &str) -> Option<usize> {
    let end = trim_unclosed_tail_lines(lines);
    if end == 0 {
        return None;
    }

    let joined = lines[..end].join("\n");
    let chars: Vec<char> = joined.chars().collect();
    let n = chars.len();
    let mut stack: Vec<char> = Vec::new();
    let mut saw_structure = false;
    let mut last_sig_char: Option<char> = None;
    let mut i = 0usize;
    let is_rust = ext == "rs";

    while i < n {
        let ch = chars[i];
        let nxt = if i + 1 < n { chars[i + 1] } else { '\0' };

        if ch.is_whitespace() {
            i += 1;
            continue;
        }

        // 行コメント `// ...`
        if ch == '/' && nxt == '/' {
            i += 2;
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }

        // ブロックコメント `/* ... */`（Rust のネスト対応）
        if ch == '/' && nxt == '*' {
            let mut depth = 1usize;
            i += 2;
            while i < n && depth > 0 {
                if chars[i] == '/' && i + 1 < n && chars[i + 1] == '*' {
                    depth += 1;
                    i += 2;
                } else if chars[i] == '*' && i + 1 < n && chars[i + 1] == '/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            if depth != 0 {
                return None;
            }
            continue;
        }

        let prev_is_ident =
            i > 0 && (chars[i - 1].is_alphanumeric() || chars[i - 1] == '_');

        // Rust 生文字列 `r"..."` / `r#"..."#` / `br#"..."#` / `cr#"..."#`
        if is_rust && !prev_is_ident && matches!(ch, 'r' | 'b' | 'c') {
            let hashes_start = if matches!(ch, 'b' | 'c') && nxt == 'r' {
                Some(i + 2)
            } else if ch == 'r' {
                Some(i + 1)
            } else {
                None
            };

            if let Some(hs) = hashes_start {
                let mut k = hs;
                while k < n && chars[k] == '#' {
                    k += 1;
                }
                if k < n && chars[k] == '"' {
                    let num_hashes = k - hs;
                    i = k + 1;
                    let mut closed_raw = false;
                    while i < n {
                        if chars[i] == '"' {
                            let mut matched = true;
                            for h_idx in 0..num_hashes {
                                if i + 1 + h_idx >= n || chars[i + 1 + h_idx] != '#' {
                                    matched = false;
                                    break;
                                }
                            }
                            if matched {
                                i += 1 + num_hashes;
                                closed_raw = true;
                                break;
                            }
                        }
                        i += 1;
                    }
                    if !closed_raw {
                        return None;
                    }
                    last_sig_char = Some('"');
                    continue;
                }
            }
        }

        // 通常の文字列リテラル `"..."`（および Rust `b"..."` / `c"..."`）
        if ch == '"' || (is_rust && !prev_is_ident && matches!(ch, 'b' | 'c') && nxt == '"') {
            i += if ch == '"' { 1 } else { 2 };
            let mut closed_str = false;
            while i < n {
                if chars[i] == '\\' {
                    i += 2;
                } else if chars[i] == '"' {
                    i += 1;
                    closed_str = true;
                    break;
                } else {
                    i += 1;
                }
            }
            if !closed_str {
                return None;
            }
            last_sig_char = Some('"');
            continue;
        }

        // 文字リテラル / シングルクォート文字列 / Rust ライフタイム
        if ch == '\'' || (is_rust && !prev_is_ident && ch == 'b' && nxt == '\'') {
            if ch == 'b' {
                i += 2;
                if i < n && chars[i] == '\\' {
                    let mut k = i + 2;
                    let limit = n.min(i + 14);
                    let mut end_q = None;
                    while k < limit && chars[k] != '\n' {
                        if chars[k] == '\'' {
                            end_q = Some(k);
                            break;
                        }
                        k += 1;
                    }
                    let q = end_q?;
                    i = q + 1;
                } else if i + 1 < n && chars[i] != '\n' && chars[i + 1] == '\'' {
                    i += 2;
                } else {
                    return None;
                }
                last_sig_char = Some('\'');
                continue;
            } else if is_rust {
                if i + 2 < n && chars[i + 1] != '\\' && chars[i + 1] != '\n' && chars[i + 2] == '\''
                {
                    i += 3;
                    last_sig_char = Some('\'');
                    continue;
                } else if i + 1 < n && chars[i + 1] == '\\' {
                    let mut k = i + 3;
                    let limit = n.min(i + 16);
                    let mut end_q = None;
                    while k < limit && chars[k] != '\n' {
                        if chars[k] == '\'' {
                            end_q = Some(k);
                            break;
                        }
                        k += 1;
                    }
                    let q = end_q?;
                    i = q + 1;
                    last_sig_char = Some('\'');
                    continue;
                }
                // Rust ライフタイム (`'a`, `'_`, `'static` 等)
                i += 1;
                last_sig_char = Some('\'');
                continue;
            } else {
                i += 1;
                let mut closed_sq = false;
                while i < n {
                    if chars[i] == '\\' {
                        i += 2;
                    } else if chars[i] == '\'' {
                        i += 1;
                        closed_sq = true;
                        break;
                    } else if chars[i] == '\n' {
                        return None;
                    } else {
                        i += 1;
                    }
                }
                if !closed_sq {
                    return None;
                }
                last_sig_char = Some('\'');
                continue;
            }
        }

        match ch {
            '{' | '(' | '[' => {
                stack.push(ch);
                if matches!(ch, '{' | '[') {
                    saw_structure = true;
                }
                last_sig_char = Some(ch);
                i += 1;
            }
            '}' | ')' | ']' => {
                let expected = match ch {
                    '}' => '{',
                    ')' => '(',
                    ']' => '[',
                    _ => unreachable!(),
                };
                if stack.pop() != Some(expected) {
                    return None;
                }
                last_sig_char = Some(ch);
                i += 1;
            }
            ';' => {
                saw_structure = true;
                last_sig_char = Some(';');
                i += 1;
            }
            other => {
                last_sig_char = Some(other);
                i += 1;
            }
        }
    }

    if !stack.is_empty() || !saw_structure {
        return None;
    }

    let last = last_sig_char?;
    let valid_end = match ext {
        "rs" | "c" | "cpp" | "h" | "hpp" | "java" | "go" | "css" => matches!(last, '}' | ';'),
        "json" => matches!(last, '}' | ']'),
        _ => matches!(last, '}' | ';' | ']' | ')'),
    };

    valid_end.then_some(end)
}

/// 閉じバッククォートが省略された TOML (`Cargo.toml` 等) が構文的に完結しているか検証する
fn check_valid_toml_prefix(lines: &[&str]) -> Option<usize> {
    let end = trim_unclosed_tail_lines(lines);
    if end == 0 {
        return None;
    }

    let mut bracket_depth = 0i32;
    let mut brace_depth = 0i32;
    let mut saw_item = false;
    let mut last_code_line = "";

    for &raw_line in &lines[..end] {
        let s = raw_line.trim();
        if s.is_empty() || s.starts_with('#') {
            continue;
        }

        let chars: Vec<char> = s.chars().collect();
        let mut in_dq = false;
        let mut in_sq = false;
        let mut comment_idx = s.len();
        let mut byte_pos = 0usize;
        let mut j = 0usize;

        while j < chars.len() {
            let c = chars[j];
            let c_len = c.len_utf8();
            if in_dq {
                if c == '\\' {
                    if j + 1 < chars.len() {
                        byte_pos += c_len + chars[j + 1].len_utf8();
                        j += 2;
                        continue;
                    } else {
                        return None;
                    }
                } else if c == '"' {
                    in_dq = false;
                }
            } else if in_sq {
                if c == '\'' {
                    in_sq = false;
                }
            } else {
                match c {
                    '#' => {
                        comment_idx = byte_pos;
                        break;
                    }
                    '"' => in_dq = true,
                    '\'' => in_sq = true,
                    '[' => bracket_depth += 1,
                    ']' => {
                        bracket_depth -= 1;
                        if bracket_depth < 0 {
                            return None;
                        }
                    }
                    '{' => brace_depth += 1,
                    '}' => {
                        brace_depth -= 1;
                        if brace_depth < 0 {
                            return None;
                        }
                    }
                    _ => {}
                }
            }
            byte_pos += c_len;
            j += 1;
        }

        if in_dq || in_sq {
            return None;
        }

        let code_part = s[..comment_idx].trim();
        if code_part.is_empty() {
            continue;
        }
        last_code_line = code_part;

        if bracket_depth == 0 && brace_depth == 0 {
            if (code_part.starts_with('[') && code_part.ends_with(']'))
                || code_part.contains('=')
            {
                if code_part.ends_with('=') {
                    return None;
                }
                saw_item = true;
            } else if !matches!(code_part, "]" | "}") {
                return None;
            }
        }
    }

    if !saw_item || bracket_depth != 0 || brace_depth != 0 {
        return None;
    }
    if last_code_line.ends_with('=') || last_code_line.ends_with(',') {
        return None;
    }
    Some(end)
}

/// 閉じバッククォートが省略されたシェルコマンド提案が完結しているか検証する
fn check_valid_shell_cmd(lines: &[&str]) -> Option<usize> {
    let end = trim_unclosed_tail_lines(lines);
    if end == 0 || end > 20 {
        return None;
    }

    let mut last_cmd = "";
    for &raw_line in &lines[..end] {
        let s = raw_line.trim();
        if s.is_empty() || s.starts_with('#') {
            continue;
        }
        if s.chars().next().is_some_and(|ch| !ch.is_ascii()) {
            return None;
        }

        let chars: Vec<char> = s.chars().collect();
        let mut in_dq = false;
        let mut in_sq = false;
        let mut j = 0usize;
        while j < chars.len() {
            let c = chars[j];
            if in_dq {
                if c == '\\' {
                    j += 2;
                    continue;
                } else if c == '"' {
                    in_dq = false;
                }
            } else if in_sq {
                if c == '\'' {
                    in_sq = false;
                }
            } else if c == '"' {
                in_dq = true;
            } else if c == '\'' {
                in_sq = true;
            }
            j += 1;
        }
        if in_dq || in_sq {
            return None;
        }
        last_cmd = s;
    }

    if last_cmd.is_empty()
        || last_cmd.ends_with('\\')
        || last_cmd.ends_with('^')
        || last_cmd.ends_with('|')
        || last_cmd.ends_with('&')
    {
        return None;
    }

    Some(end)
}

fn validate_unclosed_file_lines(
    target_path: &str,
    lines: &[&str],
    followed_by_next_proposal: bool,
) -> Option<usize> {
    let ext = file_extension_lower(target_path);
    match ext.as_str() {
        "rs" | "json" | "js" | "ts" | "jsx" | "tsx" | "c" | "cpp" | "h" | "hpp" | "java"
        | "go" | "css" => check_balanced_code_prefix(lines, &ext),
        "toml" => check_valid_toml_prefix(lines),
        _ => {
            if followed_by_next_proposal {
                let end = lines.len();
                (end > 0 && lines.iter().any(|l| !l.trim().is_empty())).then_some(end)
            } else {
                None
            }
        }
    }
}

/// 提案コードブロックの開始行を判定する。
/// `file:path` / `cmd` に加え、空白入りや `<lang>:file:<path>` / `<lang>:<path>` 形式も許容する。
fn parse_proposal_open(trimmed: &str) -> Option<(usize, &'static str, String)> {
    let ticks = count_leading_backticks(trimmed);
    if ticks < 3 {
        return None;
    }
    let rest = trimmed[ticks..].trim();
    if rest.is_empty() {
        return None;
    }
    let rest_clean = rest.trim_end_matches('`').trim();
    if rest_clean.is_empty() {
        return None;
    }

    if let Some(after_file) = rest_clean.strip_prefix("file:") {
        let path = after_file.trim().trim_matches('"').trim_matches('\'');
        if !path.is_empty() {
            return Some((ticks, "write_file", path.to_string()));
        }
        return None;
    }

    if rest_clean == "cmd" {
        return Some((ticks, "run_shell", String::new()));
    }

    if let Some((lang, after)) = rest_clean.split_once(':') {
        let after_clean = after.trim().trim_matches('"').trim_matches('\'');
        if let Some(after_file) = after_clean.strip_prefix("file:") {
            let p = after_file.trim().trim_matches('"').trim_matches('\'');
            if !p.is_empty() {
                return Some((ticks, "write_file", p.to_string()));
            }
        } else if is_known_code_lang(lang)
            && !after_clean.is_empty()
            && !after_clean.contains(' ')
            && (after_clean.contains('/')
                || after_clean.contains('\\')
                || after_clean.contains('.'))
        {
            return Some((ticks, "write_file", after_clean.to_string()));
        }
    }

    None
}

/// LLM 出力テキストから `file:` および `cmd` の提案コードブロックを抽出する。
/// バッククォート数の不一致、Markdown 内ネスト、および小型モデルによる閉じフェンス省略（構文完結検証付き）に対応する。
pub fn extract_raw_proposals(text: &str) -> Vec<RawProposal> {
    let lines: Vec<&str> = text.lines().collect();
    let n = lines.len();
    let mut out = Vec::new();
    let mut i = 0usize;

    while i < n {
        let trimmed = lines[i].trim();
        let Some((open_ticks, kind, header_target)) = parse_proposal_open(trimmed) else {
            i += 1;
            continue;
        };

        let allow_nested_md = kind == "write_file" && is_markdown_or_text_target(&header_target);

        let mut seg_end = n;
        let mut inner_ticks: Option<usize> = None;
        for (k, &line_k) in lines.iter().enumerate().skip(i + 1) {
            let tk = line_k.trim();
            let pure = pure_backtick_count(tk);
            if allow_nested_md {
                if let Some(it) = inner_ticks {
                    if pure.is_some_and(|p| p >= it) {
                        inner_ticks = None;
                    }
                    continue;
                }
            }
            if parse_proposal_open(tk).is_some() {
                seg_end = k;
                break;
            }
            if allow_nested_md && pure.is_none() {
                let k_ticks = count_leading_backticks(tk);
                if (3..=open_ticks).contains(&k_ticks) && tk.len() > k_ticks {
                    inner_ticks = Some(k_ticks);
                }
            }
        }

        let followed_by_next_proposal = seg_end < n;

        let has_strict_outer_close = if allow_nested_md && open_ticks >= 4 {
            lines[(i + 1)..seg_end]
                .iter()
                .any(|l| pure_backtick_count(l.trim()).is_some_and(|p| p >= open_ticks))
        } else {
            false
        };

        let mut body_lines: Vec<&str> = Vec::new();
        let mut closed = false;
        let mut inner_md_ticks: Option<usize> = None;
        let mut j = i + 1;

        let mut skipped_redundant_inner_lang = false;
        if !allow_nested_md && j < seg_end {
            let first_t = lines[j].trim();
            let ft = count_leading_backticks(first_t);
            if ft >= 3
                && pure_backtick_count(first_t).is_none()
                && parse_proposal_open(first_t).is_none()
                && is_known_code_lang(&first_t[ft..])
            {
                skipped_redundant_inner_lang = true;
                j += 1;
            }
        }

        while j < seg_end {
            let tj = lines[j].trim();
            let pure = pure_backtick_count(tj);

            if !allow_nested_md {
                if pure.is_some() {
                    closed = true;
                    j += 1;
                    if skipped_redundant_inner_lang {
                        while j < seg_end && lines[j].trim().is_empty() {
                            j += 1;
                        }
                        if j < seg_end && pure_backtick_count(lines[j].trim()).is_some() {
                            j += 1;
                        }
                    }
                    break;
                }
                body_lines.push(lines[j]);
                j += 1;
            } else if has_strict_outer_close {
                if pure.is_some_and(|p| p >= open_ticks) {
                    closed = true;
                    j += 1;
                    break;
                }
                body_lines.push(lines[j]);
                j += 1;
            } else {
                if let Some(it) = inner_md_ticks {
                    if pure.is_some_and(|p| p >= it) {
                        inner_md_ticks = None;
                    }
                    body_lines.push(lines[j]);
                    j += 1;
                    continue;
                }

                if pure.is_some() {
                    closed = true;
                    j += 1;
                    break;
                }

                let j_ticks = count_leading_backticks(tj);
                if (3..=open_ticks).contains(&j_ticks) && tj.len() > j_ticks {
                    inner_md_ticks = Some(j_ticks);
                }

                body_lines.push(lines[j]);
                j += 1;
            }
        }

        // フォールバック1: 最終行末尾にバッククォート3個以上が改行なしで連結された場合
        if !closed && !body_lines.is_empty() {
            let last_r = body_lines[body_lines.len() - 1].trim_end();
            let without_ticks = last_r.trim_end_matches('`');
            let trail_ticks = last_r.len().saturating_sub(without_ticks.len());
            if trail_ticks >= 3 {
                if without_ticks.trim().is_empty() {
                    body_lines.pop();
                } else {
                    let last_idx = body_lines.len() - 1;
                    body_lines[last_idx] = without_ticks;
                }
                closed = true;
            }
        }

        // フォールバック2: モデルが閉じバッククォート行自体を省略して次ブロックまたは末尾へ進んだ場合、
        // 構文的な完結性（括弧バランス・文字列閉鎖・終端トークン）を満たす場合のみ安全にクローズ扱いにする
        if !closed && !body_lines.is_empty() {
            let valid_len = if kind == "write_file" {
                validate_unclosed_file_lines(
                    &header_target,
                    &body_lines,
                    followed_by_next_proposal,
                )
            } else if kind == "run_shell" {
                check_valid_shell_cmd(&body_lines)
            } else {
                None
            };

            if let Some(keep_n) = valid_len {
                body_lines.truncate(keep_n);
                closed = true;
            }
        }

        let mut body = body_lines.join("\n");
        if !body_lines.is_empty() {
            body.push('\n');
        }

        if kind == "write_file" {
            out.push(RawProposal {
                kind: "write_file".to_string(),
                target: header_target,
                content: body,
                closed,
            });
        } else if kind == "run_shell" {
            let cmd = body.trim().to_string();
            if !cmd.is_empty() {
                out.push(RawProposal {
                    kind: "run_shell".to_string(),
                    target: cmd.clone(),
                    content: cmd,
                    closed,
                });
            }
        }

        i = j;
    }

    out
}

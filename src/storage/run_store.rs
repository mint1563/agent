use super::audit::AuditLogger;
use super::checkpoint::{
    reconstruct_agent_checkpoint, reconstruct_council_checkpoint, AgentLoopCheckpoint,
    CouncilCheckpoint, RunCheckpoint,
};
use super::council_log::CouncilLogStore;
use super::diff::unified_diff;
use super::hash::{sha256_hex, sha256_str, short_hash};
use super::legacy_bridge::{apply_legacy_meeting, render_legacy_diffs};
use super::sqlite_index::{DbStats, SqliteIndex};
use super::types::{format_unix_jst, sanitize_filename};
use crate::guardrails::policy::PolicyEngine;
use crate::guardrails::scoped_tier1::CallSiteContext;
use crate::ollama::types::Message;
use crate::tools::calc_tool;
use crate::tools::registry::ToolRegistry;
use anyhow::{bail, Context, Result};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub use super::proposal_parser::extract_raw_proposals;
pub use super::types::{
    ApplyOutcome, ProposalKind, ProposalRecord, ProposalStatus, RawProposal, RunListEntry, RunMeta,
    RunMode, RunStatus, TurnRecord,
};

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

    fn sync_existing_filesystem(&self) -> Result<()> {
        if self.runs_dir.exists() {
            for item in fs::read_dir(&self.runs_dir)? {
                let item = item?;
                if !item.file_type()?.is_dir() {
                    continue;
                }
                let id = item.file_name().to_string_lossy().to_string();
                if validate_safe_run_id(&id).is_err() || self.index.has_run(&id)? {
                    continue;
                }
                let meta_path = item.path().join("meta.json");
                if let Ok(raw) = fs::read_to_string(&meta_path) {
                    if let Ok(mut meta) = serde_json::from_str::<RunMeta>(&raw) {
                        if validate_safe_run_id(&meta.id).is_err() {
                            continue;
                        }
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
            if validate_safe_run_id(&legacy_id).is_err() || self.index.has_run(&legacy_id)? {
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

    pub fn create_run(
        &self,
        mode: impl Into<RunMode>,
        workspace_root: &str,
        task: &str,
    ) -> Result<RunMeta> {
        self.create_run_with_parent(mode, workspace_root, task, None, None)
    }

    pub fn create_run_with_parent(
        &self,
        mode: impl Into<RunMode>,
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
            mode: mode.into(),
            status: RunStatus::Running,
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

    pub fn prepare_in_place_resume(
        &self,
        meta: &mut RunMeta,
        extra_note: Option<&str>,
    ) -> Result<()> {
        if meta.task_id.trim().is_empty() {
            meta.task_id = meta.id.clone();
        }
        meta.schema_version = meta.schema_version.max(2);
        meta.status = RunStatus::Running;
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
        let latest_path = self
            .run_dir(&meta.id)
            .join("checkpoints")
            .join("latest.json");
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
        let turns = self.load_turns(&meta.id)?;
        Ok(reconstruct_council_checkpoint(
            &meta.id,
            &meta.task,
            workspace_context,
            total_rounds,
            turns,
            Self::now_unix_secs(),
        ))
    }

    pub fn load_or_reconstruct_agent_checkpoint(
        &self,
        meta: &RunMeta,
        system_prompt: &str,
        max_steps: usize,
        extra_note: Option<&str>,
    ) -> Result<AgentLoopCheckpoint> {
        let latest_path = self
            .run_dir(&meta.id)
            .join("checkpoints")
            .join("latest.json");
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
        Ok(reconstruct_agent_checkpoint(
            &meta.id,
            &meta.task,
            system_prompt,
            max_steps,
            turns,
            Self::now_unix_secs(),
        ))
    }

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
        let has_file_proposal = raw_proposals
            .iter()
            .any(|p| p.kind == ProposalKind::WriteFile);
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
                    status: ProposalStatus::Failed,
                    applied: false,
                    result: "ERROR: 提案コードブロックが閉じられていないため適用対象外にしました"
                        .to_string(),
                });
                continue;
            }

            match raw.kind {
                ProposalKind::WriteFile => {
                    let safe_name = sanitize_filename(&raw.target);
                    let staged_rel = format!("staged/{index:03}_{safe_name}");
                    let diff_rel = format!("diffs/{index:03}_{safe_name}.patch");

                    fs::write(dir.join(&staged_rel), raw.content.as_bytes()).with_context(
                        || {
                            format!(
                                "failed to write staged file: {}",
                                dir.join(&staged_rel).display()
                            )
                        },
                    )?;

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
                                kind: ProposalKind::WriteFile,
                                target: raw.target,
                                payload: format!("{} bytes", raw.content.len()),
                                content_sha256,
                                before_hash,
                                after_hash: None,
                                staged_rel_path: Some(staged_rel),
                                diff_rel_path: Some(diff_rel),
                                snapshot_rel_path: None,
                                existed_before,
                                status: ProposalStatus::Proposed,
                                applied: false,
                                result: note.to_string(),
                            });
                        }
                        Err(e) => {
                            records.push(ProposalRecord {
                                index,
                                kind: ProposalKind::WriteFile,
                                target: raw.target,
                                payload: format!("{} bytes", raw.content.len()),
                                content_sha256,
                                before_hash: None,
                                after_hash: None,
                                staged_rel_path: Some(staged_rel),
                                diff_rel_path: None,
                                snapshot_rel_path: None,
                                existed_before: false,
                                status: ProposalStatus::Failed,
                                applied: false,
                                result: format!("ERROR: {e}"),
                            });
                        }
                    }
                }
                ProposalKind::RunShell => {
                    records.push(ProposalRecord {
                        index,
                        kind: ProposalKind::RunShell,
                        target: raw.target.clone(),
                        payload: raw.target,
                        content_sha256,
                        before_hash: None,
                        after_hash: None,
                        staged_rel_path: None,
                        diff_rel_path: None,
                        snapshot_rel_path: None,
                        existed_before: false,
                        status: ProposalStatus::Proposed,
                        applied: false,
                        result: "pending (check with `logs show` and run `logs apply`)".to_string(),
                    });
                }
                ProposalKind::PureCalc => {
                    records.push(ProposalRecord {
                        index,
                        kind: ProposalKind::PureCalc,
                        target: raw.target.clone(),
                        payload: raw.target,
                        content_sha256,
                        before_hash: None,
                        after_hash: None,
                        staged_rel_path: None,
                        diff_rel_path: None,
                        snapshot_rel_path: None,
                        existed_before: false,
                        status: ProposalStatus::Proposed,
                        applied: false,
                        result: "pending (unconditional Tier-1 pure calculation)".to_string(),
                    });
                }
            }
        }

        meta.proposals = records;
        meta.updated_at_unix_secs = Self::now_unix_secs();
        self.save_meta_and_summary(meta)
    }

    pub fn complete_run(&self, meta: &mut RunMeta, final_summary: String) -> Result<PathBuf> {
        meta.status = RunStatus::Completed;
        meta.final_summary = final_summary;
        meta.error = None;
        meta.updated_at_unix_secs = Self::now_unix_secs();
        self.save_meta_and_summary(meta)?;
        Ok(self.run_dir(&meta.id))
    }

    pub fn fail_run(&self, meta: &mut RunMeta, err_msg: &str) -> Result<PathBuf> {
        meta.status = RunStatus::Failed;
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
            if !force && p.status.is_done() {
                messages.push(format!(
                    "#{} [{}] {} -> skipped (already {})",
                    p.index, p.kind, p.target, p.status
                ));
                continue;
            }

            let site = CallSiteContext::new(format!("council::slot_{}", p.index));

            match p.kind {
                ProposalKind::WriteFile => {
                    let Some(staged_rel) = p.staged_rel_path.clone() else {
                        messages.push(format!(
                            "#{} [write_file] {} -> skipped ({})",
                            p.index, p.target, p.result
                        ));
                        continue;
                    };

                    let staged_path = match resolve_confined_run_subpath(&dir, &staged_rel) {
                        Ok(sp) => sp,
                        Err(e) => {
                            p.status = ProposalStatus::Failed;
                            p.applied = false;
                            p.result = format!("ERROR: {e}");
                            messages.push(format!(
                                "#{} [write_file] {} (applied=false) -> {}",
                                p.index, p.target, p.result
                            ));
                            continue;
                        }
                    };

                    let body = match fs::read_to_string(&staged_path) {
                        Ok(s) => s,
                        Err(e) => {
                            p.status = ProposalStatus::Failed;
                            p.applied = false;
                            p.result = format!("ERROR: failed to read staged file: {e}");
                            messages.push(format!(
                                "#{} [write_file] {} (applied=false) -> {}",
                                p.index, p.target, p.result
                            ));
                            continue;
                        }
                    };

                    if sha256_str(&body) != p.content_sha256 {
                        p.status = ProposalStatus::Failed;
                        p.applied = false;
                        p.result =
                            "ERROR: SECURITY ALERT: staged file hash mismatch against meta.json"
                                .to_string();
                        messages.push(format!(
                            "#{} [write_file] {} (applied=false) -> {}",
                            p.index, p.target, p.result
                        ));
                        continue;
                    }

                    let resolved = match policy.resolve_writable_path(&p.target) {
                        Ok(r) => r,
                        Err(e) => {
                            p.status = ProposalStatus::Failed;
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

                        if !force {
                            if !p.existed_before {
                                p.status = ProposalStatus::Failed;
                                p.applied = false;
                                p.result = format!(
                                    "ERROR: `{}` was created after staging; pass `--force` to overwrite",
                                    p.target
                                );
                                messages.push(format!(
                                    "#{} [write_file] {} (applied=false) -> {}",
                                    p.index, p.target, p.result
                                ));
                                continue;
                            }
                            if let Some(expected_before) = &p.before_hash {
                                if &curr_hash != expected_before {
                                    p.status = ProposalStatus::Failed;
                                    p.applied = false;
                                    p.result = format!(
                                        "ERROR: `{}` changed after staging (expected={}, actual={}); review `logs diff` or pass `--force`",
                                        p.target,
                                        short_hash(Some(expected_before)),
                                        short_hash(Some(&curr_hash))
                                    );
                                    messages.push(format!(
                                        "#{} [write_file] {} (applied=false) -> {}",
                                        p.index, p.target, p.result
                                    ));
                                    continue;
                                }
                            }
                        }

                        p.existed_before = true;
                        p.before_hash = Some(curr_hash.clone());

                        if !force && curr_hash == p.content_sha256 {
                            p.after_hash = Some(curr_hash.clone());
                            p.status = ProposalStatus::SkippedIdentical;
                            p.applied = true;
                            p.result = format!(
                                "skipped (already identical sha256={})",
                                short_hash(Some(&curr_hash))
                            );
                            if let Some(logger) = audit {
                                step_idx += 1;
                                let _ = logger.record(
                                    step_idx,
                                    "write_file_identical",
                                    true,
                                    &p.result,
                                );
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
                        let diff_rel = format!("diffs/{:03}_{safe_name}.patch", p.index);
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
                        .dispatch_at_site(
                            &site,
                            "write_file",
                            serde_json::json!({ "path": p.target, "content": body }),
                        )
                        .await;

                    match res {
                        Ok(out) => {
                            p.after_hash = fs::read(&resolved).ok().map(|b| sha256_hex(&b));
                            p.status = ProposalStatus::Applied;
                            p.applied = true;
                            p.result = out;
                            if let Some(logger) = audit {
                                let _ = logger.record(step_idx, "write_file", true, &p.result);
                            }
                        }
                        Err(e) => {
                            p.status = ProposalStatus::Failed;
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
                }
                ProposalKind::RunShell => {
                    step_idx += 1;
                    let res = registry
                        .dispatch_at_site(
                            &site,
                            "run_shell",
                            serde_json::json!({ "command": p.target }),
                        )
                        .await;

                    match res {
                        Ok(out) => {
                            p.payload = out.lines().next().unwrap_or("").to_string();
                            p.status = ProposalStatus::Applied;
                            p.applied = true;
                            p.result = out;
                            if let Some(logger) = audit {
                                let _ = logger.record(step_idx, "run_shell", true, &p.result);
                            }
                        }
                        Err(e) => {
                            p.status = ProposalStatus::Failed;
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
                ProposalKind::PureCalc => {
                    step_idx += 1;
                    match calc_tool::exec_eval_pure_raw(&p.target) {
                        Ok(out) => {
                            p.payload = out.clone();
                            p.status = ProposalStatus::Applied;
                            p.applied = true;
                            p.result = out;
                            if let Some(logger) = audit {
                                let _ = logger.record(step_idx, "eval_pure", true, &p.result);
                            }
                        }
                        Err(e) => {
                            p.status = ProposalStatus::Failed;
                            p.applied = false;
                            p.result = format!("ERROR: {e}");
                            if let Some(logger) = audit {
                                let _ = logger.record(step_idx, "eval_pure", false, &p.result);
                            }
                        }
                    }
                    messages.push(format!(
                        "#{} [pure_calc] {} (applied={}) -> {}",
                        p.index, p.target, p.applied, p.result
                    ));
                }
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
        validate_safe_run_id(id_or_latest)?;
        if self.run_dir(id_or_latest).join("meta.json").is_file()
            || self.legacy.exists(id_or_latest)
        {
            return Ok(id_or_latest.to_string());
        }
        bail!("run/meeting log not found: {id_or_latest}");
    }

    pub fn resolve_resume_target(&self, id_or_latest: &str) -> Result<String> {
        if id_or_latest == "latest" {
            if let Some(id) = self.index.find_latest_resumable_id()? {
                return Ok(id);
            }
            bail!(
                "再開可能な中断・失敗ラン (status=failed / running) が見つかりません。\n完了済みランを引き継いで追加指示を出す場合は `cargo run -- run --resume <RUN_ID> \"追加指示\"` を指定してください。"
            );
        }
        validate_safe_run_id(id_or_latest)?;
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
        validate_safe_run_id(id)?;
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
        validate_safe_run_id(run_id)?;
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
            .any(|p| p.applied || p.status == ProposalStatus::RolledBack);
        if any_applied_or_rolled_back {
            return Ok(());
        }
        let needs_repair = meta.proposals.is_empty()
            || meta.proposals.iter().any(|p| {
                p.status == ProposalStatus::Failed && p.result.contains("閉じられていない")
            });
        if !needs_repair {
            return Ok(());
        }

        let raws = extract_raw_proposals(&meta.final_summary);
        let new_valid = raws.iter().filter(|r| r.closed).count();
        let old_valid = meta
            .proposals
            .iter()
            .filter(|p| p.status != ProposalStatus::Failed)
            .count();

        if new_valid > old_valid || raws.len() > meta.proposals.len() {
            self.stage_proposals(meta, policy, raws)?;
        }
        Ok(())
    }

    pub fn render_diffs(&self, id_or_latest: &str, policy: &PolicyEngine) -> Result<String> {
        let id = self.resolve_id(id_or_latest)?;
        let dir = self.run_dir(&id);
        if !dir.join("meta.json").is_file() {
            return render_legacy_diffs(&self.legacy, &id, policy);
        }

        let mut meta = self.load_meta(&id)?;
        let _ = self.maybe_restage_unapplied(&mut meta, policy);
        if meta.proposals.is_empty() {
            return Ok(format!(
                "{id} には提案 (`file:` / `cmd` / `calc`) がありません。"
            ));
        }

        let mut out = String::new();
        out.push_str(&format!("# Diffs & Proposals for {id}\n"));
        out.push_str(&format!("Task: {}\n\n", meta.task));

        for p in &meta.proposals {
            match p.kind {
                ProposalKind::WriteFile => {
                    out.push_str(&format!(
                        "## #{} [write_file] `{}` (status={}, staged_before={}, proposed={})\n\n",
                        p.index,
                        p.target,
                        p.status,
                        short_hash(p.before_hash.as_deref()),
                        short_hash(Some(&p.content_sha256))
                    ));
                    let live_patch = if !p.applied {
                        p.staged_rel_path
                            .as_deref()
                            .and_then(|rel| resolve_confined_run_subpath(&dir, rel).ok())
                            .and_then(|sp| fs::read_to_string(sp).ok())
                            .map(
                                |staged_body| match policy.resolve_writable_path(&p.target) {
                                    Ok(resolved) if resolved.is_file() => {
                                        let curr = fs::read(&resolved).unwrap_or_default();
                                        unified_diff(
                                            &p.target,
                                            Some(&String::from_utf8_lossy(&curr)),
                                            &staged_body,
                                        )
                                    }
                                    Ok(_) => unified_diff(&p.target, None, &staged_body),
                                    Err(e) => format!("(ERROR: {e})\n"),
                                },
                            )
                    } else {
                        None
                    };

                    if let Some(patch) = live_patch {
                        out.push_str(&patch);
                    } else if let Some(diff_rel) = &p.diff_rel_path {
                        let patch = resolve_confined_run_subpath(&dir, diff_rel)
                            .and_then(|dp| Ok(fs::read_to_string(dp)?))
                            .unwrap_or_else(|_| "(diff file missing)\n".to_string());
                        out.push_str(&patch);
                        if !patch.ends_with('\n') {
                            out.push('\n');
                        }
                    } else {
                        out.push_str(&format!("(no diff available: {})\n", p.result));
                    }
                    out.push('\n');
                }
                ProposalKind::RunShell => {
                    out.push_str(&format!(
                        "## #{} [run_shell] (status={})\n  cmd: `{}`\n\n",
                        p.index, p.status, p.target
                    ));
                }
                ProposalKind::PureCalc => {
                    out.push_str(&format!(
                        "## #{} [pure_calc] (Tier-1 Pure Computation, status={})\n  expr: `{}`\n\n",
                        p.index, p.status, p.target
                    ));
                }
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

        if !dir.join("meta.json").is_file() {
            return apply_legacy_meeting(&self.legacy, &self.index, &id, registry, audit, force)
                .await;
        }

        let mut meta = self.load_meta(&id)?;
        self.maybe_restage_unapplied(&mut meta, policy)?;
        if meta.proposals.is_empty() {
            return Ok(ApplyOutcome {
                saved_dir: dir,
                lines: vec![format!(
                    "{} には適用可能な `file:` / `cmd` / `calc` ブロックがありません。",
                    meta.id
                )],
            });
        }

        let all_done = meta.proposals.iter().all(|p| p.status.is_done());
        if all_done && !force {
            bail!(
                "{} の提案はすべて適用済みです。再適用する場合は `--force` を付けてください。",
                meta.id
            );
        }

        let lines = self
            .apply_run_proposals(&mut meta, policy, registry, audit, force)
            .await?;
        Ok(ApplyOutcome {
            saved_dir: dir,
            lines,
        })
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
            .any(|p| p.kind == ProposalKind::WriteFile && p.status == ProposalStatus::Applied);
        if !has_rollback_targets {
            bail!("{id} にはロールバック可能な適用済みファイル編集がありません。");
        }

        let mut messages = Vec::new();
        let mut step_idx = 0usize;

        for p in meta.proposals.iter_mut().rev() {
            if p.kind != ProposalKind::WriteFile || p.status != ProposalStatus::Applied {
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
                let snap_path = resolve_confined_run_subpath(&dir, snap_rel)?;
                let snap_bytes = fs::read(&snap_path)
                    .with_context(|| format!("failed to read snapshot {}", snap_path.display()))?;
                if let Some(parent) = resolved.parent() {
                    fs::create_dir_all(parent)?;
                }
                fs::write(&resolved, &snap_bytes)?;
                let restored_hash = sha256_hex(&snap_bytes);
                p.after_hash = Some(restored_hash.clone());
                p.status = ProposalStatus::RolledBack;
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
                p.status = ProposalStatus::RolledBack;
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
            "- Created: {} (`{}`)\n- Updated: {} (`{}`)\n- Task: {}\n\n",
            format_unix_jst(meta.created_at_unix_secs),
            meta.created_at_unix_secs,
            format_unix_jst(meta.updated_at_unix_secs),
            meta.updated_at_unix_secs,
            meta.task
        ));

        if let Some(err) = &meta.error {
            let fence = "`".repeat(3);
            out.push_str(&format!("## エラー情報\n\n{fence}\n{err}\n{fence}\n\n"));
        }

        if !turns.is_empty() {
            out.push_str("## 実行ターンログ (`turns.jsonl`)\n\n");
            for t in turns {
                let trunc_note = if t.truncated_by_repetition {
                    " [repetition-truncated]"
                } else {
                    ""
                };
                let token_note = match (t.prompt_eval_count, t.eval_count) {
                    (Some(p), Some(e)) => format!(" [tokens: prompt={p}, out={e}]"),
                    (None, Some(e)) => format!(" [tokens: out={e}]"),
                    _ => String::new(),
                };
                out.push_str(&format!(
                    "### Turn #{} (Round {}) — {} (`{}`) @ {}{}{}\n\n{}\n\n",
                    t.seq,
                    t.round,
                    t.role,
                    t.model,
                    format_unix_jst(t.ts_unix_secs),
                    token_note,
                    trunc_note,
                    t.content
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

fn validate_safe_run_id(id: &str) -> Result<()> {
    anyhow::ensure!(
        !id.is_empty()
            && id.len() <= 64
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "SECURITY: invalid run/meeting ID `{id}`"
    );
    Ok(())
}

fn resolve_confined_run_subpath(run_dir: &Path, rel: &str) -> Result<PathBuf> {
    let p = Path::new(rel);
    anyhow::ensure!(
        !rel.is_empty()
            && !p.is_absolute()
            && !p.has_root()
            && p.components()
                .all(|c| matches!(c, std::path::Component::Normal(_))),
        "SECURITY: relative artifact path escapes run directory: `{rel}`"
    );
    let canon_run = fs::canonicalize(run_dir)?;
    let joined = canon_run.join(p);
    if joined.exists() {
        let canon_target = fs::canonicalize(&joined)?;
        anyhow::ensure!(
            canon_target.starts_with(&canon_run),
            "SECURITY: symlink escape in run artifact path: `{rel}`"
        );
        Ok(canon_target)
    } else {
        Ok(joined)
    }
}

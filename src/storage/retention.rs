use super::audit::AuditLogger;
use super::council_log::MeetingLog;
use super::run_store::RunStore;
use super::types::{ProposalStatus, RunMeta, RunStatus};
use crate::config::StorageConfig;
use anyhow::{Context, Result};
use rusqlite::{params, Connection};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

#[derive(Debug, Clone)]
pub struct PruneOptions {
    pub keep_runs: usize,
    pub max_run_age_days: u64,
    pub keep_backups: usize,
    pub max_backup_age_days: u64,
    pub protect_unapplied_runs: bool,
    pub include_failed: bool,
    pub include_legacy: bool,
    pub vacuum: bool,
}

impl PruneOptions {
    pub fn from_storage_config(cfg: &StorageConfig) -> Self {
        Self {
            keep_runs: cfg.keep_runs,
            max_run_age_days: cfg.max_run_age_days,
            keep_backups: cfg.keep_backups,
            max_backup_age_days: cfg.max_backup_age_days,
            protect_unapplied_runs: cfg.protect_unapplied_runs,
            include_failed: false,
            include_legacy: false,
            vacuum: true,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PruneTargetKind {
    Run,
    Backup,
    LegacyMeeting,
}

impl PruneTargetKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Run => "run",
            Self::Backup => "backup",
            Self::LegacyMeeting => "legacy",
        }
    }
}

#[derive(Debug, Clone)]
pub struct ProtectedItem {
    pub id: String,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct PruneCandidate {
    pub kind: PruneTargetKind,
    pub id: String,
    pub path: PathBuf,
    pub age_days: u64,
    pub bytes: u64,
    pub reason: String,
}

#[derive(Debug, Clone)]
pub struct PrunePlan {
    pub runs_scanned: usize,
    pub runs_kept: usize,
    pub backups_scanned: usize,
    pub backups_kept: usize,
    pub legacy_scanned: usize,
    pub legacy_kept: usize,
    pub protected: Vec<ProtectedItem>,
    pub candidates: Vec<PruneCandidate>,
    pub total_reclaim_bytes: u64,
}

#[derive(Debug, Clone)]
pub struct PruneSummary {
    pub removed_runs: usize,
    pub removed_backups: usize,
    pub removed_legacy: usize,
    pub freed_bytes: u64,
    pub orphan_tasks_removed: usize,
    pub vacuumed: bool,
}

struct ScannedRunDir {
    id: String,
    path: PathBuf,
    ts_secs: u64,
    status: Option<RunStatus>,
    has_unapplied: bool,
}

fn base_data_dir(storage_cfg: &StorageConfig) -> PathBuf {
    storage_cfg
        .db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("./data"))
        .to_path_buf()
}

fn dir_mtime_secs(path: &Path) -> u64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn dir_size_bytes(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    if !meta.is_dir() {
        return 0;
    }
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0u64;
    for entry in entries.flatten() {
        total = total.saturating_add(dir_size_bytes(&entry.path()));
    }
    total
}

pub fn format_bytes(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = 1024.0 * 1024.0;
    const GB: f64 = 1024.0 * 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.2} GB", b / GB)
    } else if b >= MB {
        format!("{:.2} MB", b / MB)
    } else if b >= KB {
        format!("{:.1} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

fn build_reason(over_count: bool, keep_limit: usize, over_age: bool, max_days: u64, age_days: u64) -> String {
    match (over_count, over_age) {
        (true, true) => format!("exceeded keep={keep_limit} & age {age_days}d > {max_days}d"),
        (true, false) => format!("exceeded keep={keep_limit}"),
        (false, true) => format!("age {age_days}d > {max_days}d"),
        (false, false) => "policy".to_string(),
    }
}

pub fn build_prune_plan(storage_cfg: &StorageConfig, opts: &PruneOptions) -> Result<PrunePlan> {
    let now = RunStore::now_unix_secs();
    let base_dir = base_data_dir(storage_cfg);
    let runs_dir = base_dir.join("runs");
    let backups_dir = base_dir.join("backups");
    let meetings_dir = base_dir.join("meetings");

    let mut protected = Vec::new();
    let mut candidates = Vec::new();

    // 1. Scan data/runs/
    let mut scanned_runs: Vec<ScannedRunDir> = Vec::new();
    if runs_dir.is_dir() {
        for entry in fs::read_dir(&runs_dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().to_string();
            let path = entry.path();
            let meta_path = path.join("meta.json");
            let (ts_secs, status, has_unapplied) = if let Ok(raw) = fs::read_to_string(&meta_path) {
                if let Ok(meta) = serde_json::from_str::<RunMeta>(&raw) {
                    let ts = meta.updated_at_unix_secs.max(meta.created_at_unix_secs);
                    let unapplied = meta
                        .proposals
                        .iter()
                        .any(|p| p.status == ProposalStatus::Proposed);
                    (ts, Some(meta.status), unapplied)
                } else {
                    (dir_mtime_secs(&path), None, false)
                }
            } else {
                (dir_mtime_secs(&path), None, false)
            };
            scanned_runs.push(ScannedRunDir {
                id,
                path,
                ts_secs,
                status,
                has_unapplied,
            });
        }
    }

    scanned_runs.sort_by(|a, b| b.ts_secs.cmp(&a.ts_secs).then_with(|| b.id.cmp(&a.id)));
    let runs_scanned = scanned_runs.len();
    let latest_failed_id = scanned_runs
        .iter()
        .find(|r| r.status == Some(RunStatus::Failed))
        .map(|r| r.id.clone());

    let mut runs_kept = 0usize;
    for r in scanned_runs {
        if r.status == Some(RunStatus::Running) {
            protected.push(ProtectedItem {
                id: r.id,
                reason: "status=running (active or interrupted)".to_string(),
            });
            runs_kept += 1;
            continue;
        }
        if !opts.include_failed && latest_failed_id.as_deref() == Some(r.id.as_str()) {
            protected.push(ProtectedItem {
                id: r.id,
                reason: "latest failed run (resumable)".to_string(),
            });
            runs_kept += 1;
            continue;
        }
        if opts.protect_unapplied_runs && r.has_unapplied {
            protected.push(ProtectedItem {
                id: r.id,
                reason: "has unapplied proposals".to_string(),
            });
            runs_kept += 1;
            continue;
        }

        let age_secs = now.saturating_sub(r.ts_secs);
        let age_days = age_secs / 86_400;
        let over_count = opts.keep_runs > 0 && runs_kept >= opts.keep_runs;
        let over_age =
            opts.max_run_age_days > 0 && age_secs > opts.max_run_age_days.saturating_mul(86_400);

        if over_count || over_age {
            let bytes = dir_size_bytes(&r.path);
            let reason = build_reason(
                over_count,
                opts.keep_runs,
                over_age,
                opts.max_run_age_days,
                age_days,
            );
            candidates.push(PruneCandidate {
                kind: PruneTargetKind::Run,
                id: r.id,
                path: r.path,
                age_days,
                bytes,
                reason,
            });
        } else {
            runs_kept += 1;
        }
    }

    // 2. Scan data/backups/
    let mut backup_items: Vec<(String, PathBuf, u64)> = Vec::new();
    if backups_dir.is_dir() {
        for entry in fs::read_dir(&backups_dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().to_string();
            let path = entry.path();
            let ts = dir_mtime_secs(&path);
            backup_items.push((id, path, ts));
        }
    }
    backup_items.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| b.0.cmp(&a.0)));
    let backups_scanned = backup_items.len();
    let mut backups_kept = 0usize;

    for (id, path, ts) in backup_items {
        let age_secs = now.saturating_sub(ts);
        let age_days = age_secs / 86_400;
        let over_count = opts.keep_backups > 0 && backups_kept >= opts.keep_backups;
        let over_age = opts.max_backup_age_days > 0
            && age_secs > opts.max_backup_age_days.saturating_mul(86_400);

        if over_count || over_age {
            let bytes = dir_size_bytes(&path);
            let reason = build_reason(
                over_count,
                opts.keep_backups,
                over_age,
                opts.max_backup_age_days,
                age_days,
            );
            candidates.push(PruneCandidate {
                kind: PruneTargetKind::Backup,
                id,
                path,
                age_days,
                bytes,
                reason,
            });
        } else {
            backups_kept += 1;
        }
    }

    // 3. Scan data/meetings/ (legacy)
    let mut legacy_items: Vec<(String, PathBuf, u64)> = Vec::new();
    if meetings_dir.is_dir() {
        for entry in fs::read_dir(&meetings_dir)? {
            let entry = entry?;
            if !entry.file_type()?.is_dir() {
                continue;
            }
            let id = entry.file_name().to_string_lossy().to_string();
            let path = entry.path();
            let log_path = path.join("log.json");
            let ts = if let Ok(raw) = fs::read_to_string(&log_path) {
                serde_json::from_str::<MeetingLog>(&raw)
                    .map(|m| m.created_at_unix_secs)
                    .unwrap_or_else(|_| dir_mtime_secs(&path))
            } else {
                dir_mtime_secs(&path)
            };
            legacy_items.push((id, path, ts));
        }
    }
    legacy_items.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| b.0.cmp(&a.0)));
    let legacy_scanned = legacy_items.len();
    let mut legacy_kept = 0usize;

    if opts.include_legacy {
        for (id, path, ts) in legacy_items {
            let age_secs = now.saturating_sub(ts);
            let age_days = age_secs / 86_400;
            let over_count = opts.keep_runs > 0 && (runs_kept + legacy_kept) >= opts.keep_runs;
            let over_age = opts.max_run_age_days > 0
                && age_secs > opts.max_run_age_days.saturating_mul(86_400);

            if over_count || over_age {
                let bytes = dir_size_bytes(&path);
                let reason = build_reason(
                    over_count,
                    opts.keep_runs,
                    over_age,
                    opts.max_run_age_days,
                    age_days,
                );
                candidates.push(PruneCandidate {
                    kind: PruneTargetKind::LegacyMeeting,
                    id,
                    path,
                    age_days,
                    bytes,
                    reason,
                });
            } else {
                legacy_kept += 1;
            }
        }
    } else {
        legacy_kept = legacy_scanned;
    }

    let total_reclaim_bytes = candidates.iter().map(|c| c.bytes).sum();

    Ok(PrunePlan {
        runs_scanned,
        runs_kept,
        backups_scanned,
        backups_kept,
        legacy_scanned,
        legacy_kept,
        protected,
        candidates,
        total_reclaim_bytes,
    })
}

pub fn render_prune_plan(plan: &PrunePlan, opts: &PruneOptions, executing: bool) -> String {
    let mode_label = if executing {
        "EXECUTE"
    } else {
        "DRY-RUN (preview only)"
    };
    let fmt_limit = |v: usize| {
        if v == 0 {
            "unlimited".to_string()
        } else {
            v.to_string()
        }
    };
    let fmt_days = |d: u64| {
        if d == 0 {
            "unlimited".to_string()
        } else {
            format!("{d}d")
        }
    };

    let mut out = String::new();
    out.push_str(&format!("=== Storage Prune Plan [{mode_label}] ===\n"));
    out.push_str(&format!(
        "Policy  : keep_runs={}, max_run_age={}, keep_backups={}, max_backup_age={}, protect_unapplied={}\n",
        fmt_limit(opts.keep_runs),
        fmt_days(opts.max_run_age_days),
        fmt_limit(opts.keep_backups),
        fmt_days(opts.max_backup_age_days),
        opts.protect_unapplied_runs
    ));
    out.push_str(&format!(
        "Scanned : runs={} (keep {}), backups={} (keep {}), legacy={} (keep {})\n",
        plan.runs_scanned,
        plan.runs_kept,
        plan.backups_scanned,
        plan.backups_kept,
        plan.legacy_scanned,
        plan.legacy_kept
    ));

    if !plan.protected.is_empty() {
        out.push_str("\nProtected runs:\n");
        for p in &plan.protected {
            out.push_str(&format!("  - {:<22} ({})\n", p.id, p.reason));
        }
    }

    if plan.candidates.is_empty() {
        out.push_str("\n削除対象の古いログやバックアップはありません。\n");
    } else {
        out.push_str(&format!(
            "\nCandidates to remove ({} items, reclaimable ~{}):\n",
            plan.candidates.len(),
            format_bytes(plan.total_reclaim_bytes)
        ));
        for c in &plan.candidates {
            out.push_str(&format!(
                "  - [{:<6}] {:<30} {:>9}  age={}d  ({})\n",
                c.kind.label(),
                c.id,
                format_bytes(c.bytes),
                c.age_days,
                c.reason
            ));
        }
        if !executing {
            out.push_str(
                "\n※上記はプレビューです。実際に削除するには `--execute` を付けて実行してください:\n  cargo run -- logs prune --execute\n",
            );
        }
    }

    out
}

pub fn execute_prune(
    plan: &PrunePlan,
    storage_cfg: &StorageConfig,
    vacuum: bool,
    audit: Option<&AuditLogger>,
) -> Result<PruneSummary> {
    let mut removed_runs = 0usize;
    let mut removed_backups = 0usize;
    let mut removed_legacy = 0usize;
    let mut freed_bytes = 0u64;

    let conn = if storage_cfg.db_path.is_file() {
        let c = Connection::open(&storage_cfg.db_path).with_context(|| {
            format!(
                "failed to open sqlite db for prune: {}",
                storage_cfg.db_path.display()
            )
        })?;
        c.busy_timeout(Duration::from_secs(5))?;
        Some(c)
    } else {
        None
    };

    for item in &plan.candidates {
        if item.path.exists() {
            fs::remove_dir_all(&item.path)
                .with_context(|| format!("failed to remove directory: {}", item.path.display()))?;
        }
        freed_bytes = freed_bytes.saturating_add(item.bytes);

        match item.kind {
            PruneTargetKind::Run => {
                removed_runs += 1;
                if let Some(c) = &conn {
                    delete_run_from_sqlite(c, &item.id)?;
                }
            }
            PruneTargetKind::LegacyMeeting => {
                removed_legacy += 1;
                if let Some(c) = &conn {
                    delete_run_from_sqlite(c, &item.id)?;
                }
            }
            PruneTargetKind::Backup => {
                removed_backups += 1;
            }
        }
    }

    let mut orphan_tasks_removed = 0usize;
    let mut vacuumed = false;

    if let Some(c) = &conn {
        orphan_tasks_removed = c.execute(
            "DELETE FROM tasks WHERE NOT EXISTS (SELECT 1 FROM runs WHERE runs.task_id = tasks.id)",
            [],
        )?;
        if vacuum && (removed_runs + removed_legacy + orphan_tasks_removed) > 0 {
            c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE); VACUUM;")
                .context("failed to VACUUM sqlite database")?;
            vacuumed = true;
        }
    }

    if let Some(logger) = audit {
        let detail = format!(
            "removed_runs={removed_runs}, removed_backups={removed_backups}, removed_legacy={removed_legacy}, freed_bytes={freed_bytes}, vacuumed={vacuumed}"
        );
        let _ = logger.record(0, "storage_prune", true, &detail);
    }

    Ok(PruneSummary {
        removed_runs,
        removed_backups,
        removed_legacy,
        freed_bytes,
        orphan_tasks_removed,
        vacuumed,
    })
}

fn delete_run_from_sqlite(conn: &Connection, run_id: &str) -> Result<()> {
    conn.execute("DELETE FROM artifacts WHERE run_id = ?1", params![run_id])?;
    conn.execute("DELETE FROM proposals WHERE run_id = ?1", params![run_id])?;
    conn.execute("DELETE FROM steps WHERE run_id = ?1", params![run_id])?;
    conn.execute("DELETE FROM runs WHERE id = ?1", params![run_id])?;
    Ok(())
}

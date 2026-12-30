use super::council_log::MeetingLog;
use super::hash::sha256_str;
use super::types::{RunListEntry, RunMeta, RunMode, RunStatus, TurnRecord};
use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

#[derive(Debug, Clone)]
pub struct DbStats {
    pub db_path: String,
    pub tasks_total: usize,
    pub runs_total: usize,
    pub runs_completed: usize,
    pub runs_failed: usize,
    pub runs_running: usize,
    pub runs_legacy: usize,
    pub steps_total: usize,
    pub proposals_total: usize,
    pub proposals_applied: usize,
    pub artifacts_total: usize,
}

pub struct SqliteIndex {
    db_path: PathBuf,
    conn: Connection,
}

impl SqliteIndex {
    pub fn open(db_path: &Path) -> Result<Self> {
        if let Some(parent) = db_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            fs::create_dir_all(parent).with_context(|| {
                format!("failed to create sqlite parent dir: {}", parent.display())
            })?;
        }

        let conn = Connection::open(db_path)
            .with_context(|| format!("failed to open sqlite db: {}", db_path.display()))?;
        conn.busy_timeout(Duration::from_secs(5))
            .context("failed to configure sqlite busy_timeout")?;

        conn.execute_batch(
            r#"
            PRAGMA journal_mode = WAL;
            PRAGMA synchronous = NORMAL;
            PRAGMA foreign_keys = ON;

            CREATE TABLE IF NOT EXISTS tasks (
                id TEXT PRIMARY KEY,
                workspace_root TEXT NOT NULL,
                prompt TEXT NOT NULL,
                status TEXT NOT NULL,
                created_at_unix_secs INTEGER NOT NULL,
                updated_at_unix_secs INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS runs (
                id TEXT PRIMARY KEY,
                task_id TEXT NOT NULL,
                mode TEXT NOT NULL,
                status TEXT NOT NULL,
                workspace_root TEXT NOT NULL,
                task TEXT NOT NULL,
                turn_count INTEGER NOT NULL DEFAULT 0,
                proposal_total INTEGER NOT NULL DEFAULT 0,
                proposal_applied INTEGER NOT NULL DEFAULT 0,
                resume_from_run_id TEXT,
                resume_count INTEGER NOT NULL DEFAULT 0,
                checkpoint_rel_path TEXT,
                error TEXT,
                created_at_unix_secs INTEGER NOT NULL,
                updated_at_unix_secs INTEGER NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_runs_created
                ON runs(created_at_unix_secs DESC, id DESC);
            CREATE INDEX IF NOT EXISTS idx_runs_status
                ON runs(status, updated_at_unix_secs DESC);

            CREATE TABLE IF NOT EXISTS steps (
                run_id TEXT NOT NULL,
                seq INTEGER NOT NULL,
                round INTEGER NOT NULL,
                role TEXT NOT NULL,
                model TEXT NOT NULL,
                ts_unix_secs INTEGER NOT NULL,
                prompt_eval_count INTEGER,
                eval_count INTEGER,
                truncated_by_repetition INTEGER NOT NULL DEFAULT 0,
                output_path TEXT NOT NULL,
                content_preview TEXT NOT NULL,
                PRIMARY KEY (run_id, seq)
            );

            CREATE TABLE IF NOT EXISTS proposals (
                run_id TEXT NOT NULL,
                idx INTEGER NOT NULL,
                kind TEXT NOT NULL,
                target TEXT NOT NULL,
                payload TEXT NOT NULL,
                content_sha256 TEXT NOT NULL,
                before_hash TEXT,
                after_hash TEXT,
                status TEXT NOT NULL,
                applied INTEGER NOT NULL DEFAULT 0,
                result TEXT NOT NULL,
                PRIMARY KEY (run_id, idx)
            );

            CREATE INDEX IF NOT EXISTS idx_proposals_target
                ON proposals(target, content_sha256);

            CREATE TABLE IF NOT EXISTS artifacts (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                run_id TEXT NOT NULL,
                step_seq INTEGER NOT NULL,
                kind TEXT NOT NULL,
                rel_path TEXT NOT NULL,
                byte_len INTEGER NOT NULL,
                sha256 TEXT NOT NULL,
                created_at_unix_secs INTEGER NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_artifacts_run
                ON artifacts(run_id);
            "#,
        )
        .context("failed to initialize sqlite schema")?;

        Ok(Self {
            db_path: db_path.to_path_buf(),
            conn,
        })
    }

    pub fn has_run(&self, run_id: &str) -> Result<bool> {
        let found = self
            .conn
            .query_row(
                "SELECT 1 FROM runs WHERE id = ?1 LIMIT 1",
                params![run_id],
                |row| row.get::<_, i64>(0),
            )
            .optional()
            .context("failed to query runs existence")?;
        Ok(found.is_some())
    }

    pub fn upsert_run(&self, meta: &RunMeta) -> Result<()> {
        let task_id = if meta.task_id.trim().is_empty() {
            meta.id.as_str()
        } else {
            meta.task_id.as_str()
        };

        let task_status = match meta.status.as_str() {
            "completed" | "legacy" => "done",
            "failed" => "blocked",
            _ => "open",
        };

        self.conn
            .execute(
                r#"
                INSERT INTO tasks (id, workspace_root, prompt, status, created_at_unix_secs, updated_at_unix_secs)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                ON CONFLICT(id) DO UPDATE SET
                    status = excluded.status,
                    updated_at_unix_secs = excluded.updated_at_unix_secs
                "#,
                params![
                    task_id,
                    meta.workspace_root,
                    meta.task,
                    task_status,
                    meta.created_at_unix_secs as i64,
                    meta.updated_at_unix_secs as i64,
                ],
            )
            .context("failed to upsert task into sqlite")?;

        let proposal_total = meta.proposals.len() as i64;
        let proposal_applied = meta.proposals.iter().filter(|p| p.applied).count() as i64;

        self.conn
            .execute(
                r#"
                INSERT INTO runs (
                    id, task_id, mode, status, workspace_root, task,
                    turn_count, proposal_total, proposal_applied,
                    resume_from_run_id, resume_count, checkpoint_rel_path, error,
                    created_at_unix_secs, updated_at_unix_secs
                )
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
                ON CONFLICT(id) DO UPDATE SET
                    task_id = excluded.task_id,
                    mode = excluded.mode,
                    status = excluded.status,
                    workspace_root = excluded.workspace_root,
                    task = excluded.task,
                    turn_count = excluded.turn_count,
                    proposal_total = excluded.proposal_total,
                    proposal_applied = excluded.proposal_applied,
                    resume_from_run_id = excluded.resume_from_run_id,
                    resume_count = excluded.resume_count,
                    checkpoint_rel_path = excluded.checkpoint_rel_path,
                    error = excluded.error,
                    updated_at_unix_secs = excluded.updated_at_unix_secs
                "#,
                params![
                    meta.id,
                    task_id,
                    meta.mode.as_str(),
                    meta.status.as_str(),
                    meta.workspace_root,
                    meta.task,
                    meta.turn_count as i64,
                    proposal_total,
                    proposal_applied,
                    meta.resume_from_run_id,
                    meta.resume_count as i64,
                    meta.checkpoint_rel_path,
                    meta.error,
                    meta.created_at_unix_secs as i64,
                    meta.updated_at_unix_secs as i64,
                ],
            )
            .context("failed to upsert run into sqlite")?;

        self.conn
            .execute("DELETE FROM proposals WHERE run_id = ?1", params![meta.id])
            .context("failed to clear old proposals in sqlite")?;

        for p in &meta.proposals {
            self.conn
                .execute(
                    r#"
                    INSERT INTO proposals (
                        run_id, idx, kind, target, payload, content_sha256,
                        before_hash, after_hash, status, applied, result
                    )
                    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                    "#,
                    params![
                        meta.id,
                        p.index as i64,
                        p.kind.as_str(),
                        p.target,
                        p.payload,
                        p.content_sha256,
                        p.before_hash,
                        p.after_hash,
                        p.status.as_str(),
                        i64::from(p.applied),
                        p.result,
                    ],
                )
                .context("failed to insert proposal into sqlite")?;
        }

        Ok(())
    }

    pub fn upsert_step(&self, run_id: &str, turn: &TurnRecord, output_path: &str) -> Result<()> {
        let preview: String = turn
            .content
            .replace('\n', " ")
            .chars()
            .take(240)
            .collect();

        self.conn
            .execute(
                r#"
                INSERT OR REPLACE INTO steps (
                    run_id, seq, round, role, model, ts_unix_secs,
                    prompt_eval_count, eval_count, truncated_by_repetition,
                    output_path, content_preview
                )
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
                "#,
                params![
                    run_id,
                    turn.seq as i64,
                    turn.round as i64,
                    turn.role,
                    turn.model,
                    turn.ts_unix_secs as i64,
                    turn.prompt_eval_count.map(|v| v as i64),
                    turn.eval_count.map(|v| v as i64),
                    i64::from(turn.truncated_by_repetition),
                    output_path,
                    preview,
                ],
            )
            .context("failed to upsert step into sqlite")?;
        Ok(())
    }

    pub fn insert_artifact(
        &self,
        run_id: &str,
        step_seq: usize,
        kind: &str,
        rel_path: &str,
        byte_len: usize,
        sha256: &str,
        created_at_unix_secs: u64,
    ) -> Result<()> {
        self.conn
            .execute(
                r#"
                INSERT INTO artifacts (run_id, step_seq, kind, rel_path, byte_len, sha256, created_at_unix_secs)
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                "#,
                params![
                    run_id,
                    step_seq as i64,
                    kind,
                    rel_path,
                    byte_len as i64,
                    sha256,
                    created_at_unix_secs as i64,
                ],
            )
            .context("failed to insert artifact into sqlite")?;
        Ok(())
    }

    pub fn import_legacy_meeting(&self, log: &MeetingLog) -> Result<()> {
        self.conn
            .execute(
                r#"
                INSERT OR IGNORE INTO tasks (id, workspace_root, prompt, status, created_at_unix_secs, updated_at_unix_secs)
                VALUES (?1, '.', ?2, 'done', ?3, ?3)
                "#,
                params![log.id, log.task, log.created_at_unix_secs as i64],
            )?;

        let proposal_total = log.proposals.len() as i64;
        let proposal_applied = log.proposals.iter().filter(|p| p.applied).count() as i64;

        self.conn.execute(
            r#"
            INSERT OR REPLACE INTO runs (
                id, task_id, mode, status, workspace_root, task,
                turn_count, proposal_total, proposal_applied,
                resume_from_run_id, resume_count, checkpoint_rel_path, error,
                created_at_unix_secs, updated_at_unix_secs
            )
            VALUES (?1, ?1, 'council', 'legacy', '.', ?2, ?3, ?4, ?5, NULL, 0, NULL, NULL, ?6, ?6)
            "#,
            params![
                log.id,
                log.task,
                log.turns.len() as i64,
                proposal_total,
                proposal_applied,
                log.created_at_unix_secs as i64,
            ],
        )?;

        for (i, t) in log.turns.iter().enumerate() {
            let preview: String = t.content.replace('\n', " ").chars().take(240).collect();
            let out_path = format!("meetings/{}/log.json", log.id);
            self.conn.execute(
                r#"
                INSERT OR REPLACE INTO steps (
                    run_id, seq, round, role, model, ts_unix_secs,
                    prompt_eval_count, eval_count, truncated_by_repetition,
                    output_path, content_preview
                )
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, NULL, 0, ?7, ?8)
                "#,
                params![
                    log.id,
                    (i + 1) as i64,
                    t.round as i64,
                    t.role,
                    t.model,
                    log.created_at_unix_secs as i64,
                    out_path,
                    preview,
                ],
            )?;
        }

        self.conn
            .execute("DELETE FROM proposals WHERE run_id = ?1", params![log.id])?;
        for (i, p) in log.proposals.iter().enumerate() {
            let status = if p.applied { "applied" } else { "proposed" };
            let hash = sha256_str(&p.payload);
            self.conn.execute(
                r#"
                INSERT INTO proposals (
                    run_id, idx, kind, target, payload, content_sha256,
                    before_hash, after_hash, status, applied, result
                )
                VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, NULL, ?7, ?8, ?9)
                "#,
                params![
                    log.id,
                    (i + 1) as i64,
                    p.kind,
                    p.target,
                    p.payload,
                    hash,
                    status,
                    i64::from(p.applied),
                    p.result,
                ],
            )?;
        }

        Ok(())
    }

    pub fn list_runs(
        &self,
        status_filter: Option<&str>,
        limit: usize,
    ) -> Result<Vec<RunListEntry>> {
        let cap = limit.max(1) as i64;
        let mut out = Vec::new();

        if let Some(st) = status_filter {
            let mut stmt = self.conn.prepare(
                r#"
                SELECT id, mode, status, turn_count,
                       proposal_total, proposal_applied, resume_count, task
                FROM runs
                WHERE status = ?1
                ORDER BY created_at_unix_secs DESC, id DESC
                LIMIT ?2
                "#,
            )?;
            let rows = stmt.query_map(params![st, cap], map_run_list_row)?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let mut stmt = self.conn.prepare(
                r#"
                SELECT id, mode, status, turn_count,
                       proposal_total, proposal_applied, resume_count, task
                FROM runs
                ORDER BY created_at_unix_secs DESC, id DESC
                LIMIT ?1
                "#,
            )?;
            let rows = stmt.query_map(params![cap], map_run_list_row)?;
            for r in rows {
                out.push(r?);
            }
        }

        Ok(out)
    }

    pub fn search_runs(&self, keyword: &str, limit: usize) -> Result<Vec<RunListEntry>> {
        let pattern = format!("%{}%", keyword.trim());
        let cap = limit.max(1) as i64;
        let mut stmt = self.conn.prepare(
            r#"
            SELECT DISTINCT r.id, r.mode, r.status, r.turn_count,
                            r.proposal_total, r.proposal_applied, r.resume_count, r.task
            FROM runs r
            LEFT JOIN proposals p ON p.run_id = r.id
            LEFT JOIN steps s ON s.run_id = r.id
            WHERE r.id LIKE ?1
               OR r.task LIKE ?1
               OR IFNULL(r.error, '') LIKE ?1
               OR IFNULL(p.target, '') LIKE ?1
               OR IFNULL(p.result, '') LIKE ?1
               OR IFNULL(s.content_preview, '') LIKE ?1
            ORDER BY r.created_at_unix_secs DESC, r.id DESC
            LIMIT ?2
            "#,
        )?;
        let rows = stmt.query_map(params![pattern, cap], map_run_list_row)?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn find_latest_resumable_id(&self) -> Result<Option<String>> {
        self.conn
            .query_row(
                r#"
                SELECT id
                FROM runs
                WHERE status IN ('failed', 'running')
                ORDER BY updated_at_unix_secs DESC, created_at_unix_secs DESC, id DESC
                LIMIT 1
                "#,
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .context("failed to query latest resumable run")
    }

    pub fn stats(&self) -> Result<DbStats> {
        let count = |sql: &str| -> Result<usize> {
            let v: i64 = self.conn.query_row(sql, [], |r| r.get(0))?;
            Ok(v.max(0) as usize)
        };

        Ok(DbStats {
            db_path: self.db_path.display().to_string(),
            tasks_total: count("SELECT COUNT(*) FROM tasks")?,
            runs_total: count("SELECT COUNT(*) FROM runs")?,
            runs_completed: count("SELECT COUNT(*) FROM runs WHERE status = 'completed'")?,
            runs_failed: count("SELECT COUNT(*) FROM runs WHERE status = 'failed'")?,
            runs_running: count("SELECT COUNT(*) FROM runs WHERE status = 'running'")?,
            runs_legacy: count("SELECT COUNT(*) FROM runs WHERE status = 'legacy'")?,
            steps_total: count("SELECT COUNT(*) FROM steps")?,
            proposals_total: count("SELECT COUNT(*) FROM proposals")?,
            proposals_applied: count("SELECT COUNT(*) FROM proposals WHERE applied = 1")?,
            artifacts_total: count("SELECT COUNT(*) FROM artifacts")?,
        })
    }
}

fn map_run_list_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RunListEntry> {
    let mode_raw = row.get::<_, String>(1)?;
    let status_raw = row.get::<_, String>(2)?;
    Ok(RunListEntry {
        id: row.get::<_, String>(0)?,
        mode: RunMode::from_str_lossy(&mode_raw),
        status: RunStatus::from_str_lossy(&status_raw),
        turn_count: row.get::<_, i64>(3)?.max(0) as usize,
        proposal_total: row.get::<_, i64>(4)?.max(0) as usize,
        proposal_applied: row.get::<_, i64>(5)?.max(0) as usize,
        resume_count: row.get::<_, i64>(6)?.max(0) as usize,
        task: row.get::<_, String>(7)?,
    })
}

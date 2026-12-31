use crate::guardrails::policy::PolicyEngine;
use crate::storage::hash::{sha256_hex, short_hash};
use anyhow::{bail, ensure, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 「その箇所のみ」を識別する呼び出し箇所コンテキスト
#[derive(Debug, Clone)]
pub struct CallSiteContext {
    pub site_key: String,
}

impl CallSiteContext {
    pub fn new(site_key: impl Into<String>) -> Self {
        Self {
            site_key: site_key.into(),
        }
    }

    pub fn scoped_id(&self, action_kind: &str, canonical_target: &str) -> String {
        format!("{}::{}::{}", self.site_key, action_kind, canonical_target)
    }
}

/// フィールド連結の境界曖昧性を防ぐ長さプレフィックス付きハッシュビルダー
#[derive(Default)]
pub struct DomainHasher {
    buf: Vec<u8>,
}

impl DomainHasher {
    pub fn new(domain_tag: &str) -> Self {
        let mut h = Self {
            buf: Vec::with_capacity(1024),
        };
        h.update_field("domain", domain_tag.as_bytes());
        h
    }

    pub fn update_field(&mut self, tag: &str, data: &[u8]) {
        self.buf
            .extend_from_slice(&(tag.len() as u64).to_le_bytes());
        self.buf.extend_from_slice(tag.as_bytes());
        self.buf
            .extend_from_slice(&(data.len() as u64).to_le_bytes());
        self.buf.extend_from_slice(data);
    }

    pub fn finalize_hex(&self) -> String {
        sha256_hex(&self.buf)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedFingerprint {
    pub scoped_site_id: String,
    pub code_sha256: String,
    pub input_sha256: String,
}

/// GUI や管理画面から Tier-1 降格済みレコードを閲覧・取り消しするためのエントリ情報
#[derive(Debug, Clone)]
pub struct ApprovalGrantEntry {
    pub scoped_site_id: String,
    pub code_sha256: String,
    pub input_sha256: String,
    pub workspace_root: String,
    pub summary: String,
    pub approved_at_unix_secs: u64,
}

/// ワークスペース外の保護領域に保持する承認レコードストア
#[derive(Debug, Clone)]
pub struct ApprovalGrantStore {
    db_path: PathBuf,
}

impl ApprovalGrantStore {
    pub fn default_outside_workspace(workspace_root: &Path) -> Result<Self> {
        let base = if cfg!(target_os = "windows") {
            std::env::var_os("LOCALAPPDATA")
                .map(PathBuf::from)
                .or_else(|| {
                    std::env::var_os("USERPROFILE").map(|p| PathBuf::from(p).join(".local"))
                })
        } else {
            std::env::var_os("XDG_DATA_HOME")
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("HOME").map(|p| PathBuf::from(p).join(".local/share")))
        }
        .context("failed to determine OS user data directory for approval store")?;

        let dir = base.join("ollama-agent-rs").join("guardrails");
        fs::create_dir_all(&dir)?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&dir, fs::Permissions::from_mode(0o700));
        }

        let canon_dir = fs::canonicalize(&dir)?;
        let canon_ws = fs::canonicalize(workspace_root)?;
        ensure!(
            !canon_dir.starts_with(&canon_ws),
            "SECURITY: approval store ({}) must reside outside workspace_dir ({})",
            canon_dir.display(),
            canon_ws.display()
        );

        let db_path = canon_dir.join("tier1_approvals.sqlite");
        let store = Self { db_path };
        store.init_schema()?;
        Ok(store)
    }

    pub fn db_path_display(&self) -> String {
        let raw = self.db_path.display().to_string();
        raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_string()
    }

    fn open_conn(&self) -> Result<Connection> {
        let conn = Connection::open(&self.db_path)?;
        conn.busy_timeout(Duration::from_secs(5))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&self.db_path, fs::Permissions::from_mode(0o600));
        }
        Ok(conn)
    }

    fn init_schema(&self) -> Result<()> {
        let conn = self.open_conn()?;
        conn.execute_batch(
            r#"
            PRAGMA journal_mode = WAL;
            CREATE TABLE IF NOT EXISTS tier1_approvals (
                scoped_site_id TEXT NOT NULL,
                code_sha256    TEXT NOT NULL,
                input_sha256   TEXT NOT NULL,
                workspace_root TEXT NOT NULL,
                summary        TEXT NOT NULL,
                approved_at    INTEGER NOT NULL,
                PRIMARY KEY (scoped_site_id, code_sha256, input_sha256)
            );
            "#,
        )?;
        Ok(())
    }

    pub fn is_approved(&self, fp: &ScopedFingerprint, workspace_root: &str) -> Result<bool> {
        let conn = self.open_conn()?;
        let found = conn
            .query_row(
                r#"
                SELECT 1 FROM tier1_approvals
                WHERE scoped_site_id = ?1
                  AND code_sha256 = ?2
                  AND input_sha256 = ?3
                  AND workspace_root = ?4
                LIMIT 1
                "#,
                params![
                    fp.scoped_site_id,
                    fp.code_sha256,
                    fp.input_sha256,
                    workspace_root
                ],
                |r| r.get::<_, i64>(0),
            )
            .optional()?;
        Ok(found.is_some())
    }

    pub fn record_approval(
        &self,
        fp: &ScopedFingerprint,
        workspace_root: &str,
        summary: &str,
    ) -> Result<()> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        let conn = self.open_conn()?;
        conn.execute(
            r#"
            INSERT OR REPLACE INTO tier1_approvals
                (scoped_site_id, code_sha256, input_sha256, workspace_root, summary, approved_at)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            "#,
            params![
                fp.scoped_site_id,
                fp.code_sha256,
                fp.input_sha256,
                workspace_root,
                summary,
                now
            ],
        )?;
        Ok(())
    }

    /// Tier-1 に降格済みの承認レコード一覧を取得する（`workspace_root` 指定時はそのワークスペースのみ）
    pub fn list_grants(
        &self,
        workspace_root: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ApprovalGrantEntry>> {
        let conn = self.open_conn()?;
        let cap = limit.max(1) as i64;
        let mut out = Vec::new();

        if let Some(ws) = workspace_root {
            let mut stmt = conn.prepare(
                r#"
                SELECT scoped_site_id, code_sha256, input_sha256, workspace_root, summary, approved_at
                FROM tier1_approvals
                WHERE workspace_root = ?1
                ORDER BY approved_at DESC, scoped_site_id ASC
                LIMIT ?2
                "#,
            )?;
            let rows = stmt.query_map(params![ws, cap], map_grant_row)?;
            for r in rows {
                out.push(r?);
            }
        } else {
            let mut stmt = conn.prepare(
                r#"
                SELECT scoped_site_id, code_sha256, input_sha256, workspace_root, summary, approved_at
                FROM tier1_approvals
                ORDER BY approved_at DESC, scoped_site_id ASC
                LIMIT ?1
                "#,
            )?;
            let rows = stmt.query_map(params![cap], map_grant_row)?;
            for r in rows {
                out.push(r?);
            }
        }
        Ok(out)
    }

    /// 指定した Tier-1 降格レコードを取り消し、次回実行時に再び Tier-2（人の手による確認）へ戻す
    pub fn revoke_grant(
        &self,
        scoped_site_id: &str,
        code_sha256: &str,
        input_sha256: &str,
    ) -> Result<bool> {
        let conn = self.open_conn()?;
        let affected = conn.execute(
            r#"
            DELETE FROM tier1_approvals
            WHERE scoped_site_id = ?1
              AND code_sha256 = ?2
              AND input_sha256 = ?3
            "#,
            params![scoped_site_id, code_sha256, input_sha256],
        )?;
        Ok(affected > 0)
    }
}

fn map_grant_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<ApprovalGrantEntry> {
    Ok(ApprovalGrantEntry {
        scoped_site_id: row.get::<_, String>(0)?,
        code_sha256: row.get::<_, String>(1)?,
        input_sha256: row.get::<_, String>(2)?,
        workspace_root: row.get::<_, String>(3)?,
        summary: row.get::<_, String>(4)?,
        approved_at_unix_secs: row.get::<_, i64>(5)?.max(0) as u64,
    })
}

/// 対象クレート（およびローカル path 依存クレート）の全ソースツリーから決定論的ハッシュを算出する
pub fn compute_project_code_hash(
    policy: &PolicyEngine,
    project_dir: &Path,
    prog_norm: &str,
    subcmd: &str,
) -> Result<String> {
    let mut hasher = DomainHasher::new("code_tree:v1");
    hasher.update_field("prog", prog_norm.as_bytes());
    hasher.update_field("subcmd", subcmd.as_bytes());

    let mut queue = vec![fs::canonicalize(project_dir).with_context(|| {
        format!(
            "failed to canonicalize project dir: {}",
            project_dir.display()
        )
    })?];
    let mut visited_roots = BTreeSet::new();

    while let Some(root) = queue.pop() {
        if !visited_roots.insert(root.clone()) {
            continue;
        }
        let manifest = root.join("Cargo.toml");
        if manifest.is_file() {
            if let Ok(raw_toml) = fs::read_to_string(&manifest) {
                for dep_rel in extract_local_path_deps(&raw_toml) {
                    let dep_dir = policy.resolve_existing_path_from(&root, &dep_rel)?;
                    queue.push(dep_dir);
                }
            }
        }
    }

    for root in visited_roots {
        hasher.update_field("crate_root", root.to_string_lossy().as_bytes());
        let mut files: Vec<(String, PathBuf)> = Vec::new();
        collect_code_files(&root, &root, 0, &mut files)?;
        files.sort_by(|a, b| a.0.cmp(&b.0));

        for (rel, full) in files {
            let bytes = fs::read(&full).with_context(|| {
                format!("failed to read source file for hashing: {}", full.display())
            })?;
            hasher.update_field("file_path", rel.as_bytes());
            hasher.update_field("file_bytes", &bytes);
        }
    }

    Ok(hasher.finalize_hex())
}

fn extract_local_path_deps(raw_toml: &str) -> Vec<String> {
    let Ok(val) = toml::from_str::<toml::Value>(raw_toml) else {
        return Vec::new();
    };
    let mut paths = Vec::new();
    for section in ["dependencies", "dev-dependencies", "build-dependencies"] {
        if let Some(table) = val.get(section).and_then(|v| v.as_table()) {
            for (_, spec) in table {
                if let Some(p) = spec.get("path").and_then(|v| v.as_str()) {
                    paths.push(p.to_string());
                }
            }
        }
    }
    paths
}

fn collect_code_files(
    root: &Path,
    dir: &Path,
    depth: usize,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<()> {
    if depth > 12 {
        return Ok(());
    }
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            bail!(
                "SECURITY: symlink inside code tree is prohibited for Tier-1 hashing: {}",
                entry.path().display()
            );
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if matches!(name.as_str(), "target" | ".git" | "data" | "old_update") {
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            collect_code_files(root, &path, depth + 1, out)?;
        } else if ft.is_file() {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            out.push((rel, path));
        }
    }
    Ok(())
}

/// コマンド実行セグメントの (箇所 + コードツリー + 入力データ) フィンガープリントを計算
pub fn fingerprint_shell_segment(
    policy: &PolicyEngine,
    site: &CallSiteContext,
    seg_index: usize,
    prog_norm: &str,
    args: &[String],
    cwd: &Path,
    stdin_bytes: &[u8],
    sanitized_env: &BTreeMap<String, String>,
) -> Result<ScopedFingerprint> {
    let mut project_dir = cwd.to_path_buf();
    let mut i = 0usize;
    while i < args.len() {
        if args[i] == "--manifest-path" && i + 1 < args.len() {
            let mp = policy.resolve_existing_path_from(cwd, &args[i + 1])?;
            if let Some(parent) = mp.parent() {
                project_dir = parent.to_path_buf();
            }
            break;
        } else if let Some(val) = args[i].strip_prefix("--manifest-path=") {
            let mp = policy.resolve_existing_path_from(cwd, val)?;
            if let Some(parent) = mp.parent() {
                project_dir = parent.to_path_buf();
            }
            break;
        }
        i += 1;
    }

    let subcmd = args.first().map(String::as_str).unwrap_or("");
    let code_sha256 = compute_project_code_hash(policy, &project_dir, prog_norm, subcmd)?;

    let mut in_hasher = DomainHasher::new("shell_input:v1");
    let canon_cwd = fs::canonicalize(cwd)?;
    in_hasher.update_field("cwd", canon_cwd.to_string_lossy().as_bytes());
    for a in args {
        in_hasher.update_field("arg", a.as_bytes());
        if !a.starts_with('-') {
            match policy.resolve_existing_path_from(cwd, a) {
                Ok(existing) if existing.is_file() => {
                    let fbytes = fs::read(&existing)?;
                    in_hasher.update_field("arg_state", b"file");
                    in_hasher.update_field("arg_file_bytes", &fbytes);
                }
                Ok(_) => in_hasher.update_field("arg_state", b"dir"),
                Err(_) => in_hasher.update_field("arg_state", b"non_file"),
            }
        }
    }
    in_hasher.update_field("stdin", stdin_bytes);
    for (k, v) in sanitized_env {
        in_hasher.update_field("env_k", k.as_bytes());
        in_hasher.update_field("env_v", v.as_bytes());
    }
    let input_sha256 = in_hasher.finalize_hex();

    let target_key = format!(
        "{}#seg{}::{}:{}",
        fs::canonicalize(&project_dir)?.display(),
        seg_index,
        prog_norm,
        subcmd
    );

    Ok(ScopedFingerprint {
        scoped_site_id: site.scoped_id("run_shell", &target_key),
        code_sha256,
        input_sha256,
    })
}

/// ファイル書き込みの (箇所 + 書き込む新コード + 変更前ファイル状態) フィンガープリントを計算
pub fn fingerprint_file_write(
    site: &CallSiteContext,
    resolved_target: &Path,
    new_content: &[u8],
) -> Result<ScopedFingerprint> {
    let mut code_h = DomainHasher::new("write_code:v1");
    code_h.update_field("new_content", new_content);

    let mut input_h = DomainHasher::new("write_input:v1");
    input_h.update_field("target", resolved_target.to_string_lossy().as_bytes());
    if resolved_target.is_file() {
        let existing = fs::read(resolved_target)?;
        input_h.update_field("existing_present", &[1]);
        input_h.update_field("existing_bytes", &existing);
    } else {
        input_h.update_field("existing_present", &[0]);
    }

    Ok(ScopedFingerprint {
        scoped_site_id: site.scoped_id("write_file", &resolved_target.to_string_lossy()),
        code_sha256: code_h.finalize_hex(),
        input_sha256: input_h.finalize_hex(),
    })
}

/// ファイル・ディレクトリ読み取りの (箇所 + 操作パラメータ + 対象データ) フィンガープリントを計算
pub fn fingerprint_fs_read(
    site: &CallSiteContext,
    op_name: &str,
    resolved_target: &Path,
    param_tag: &str,
) -> Result<ScopedFingerprint> {
    let mut code_h = DomainHasher::new("read_op:v1");
    code_h.update_field("op", op_name.as_bytes());
    code_h.update_field("param", param_tag.as_bytes());

    let mut input_h = DomainHasher::new("read_input:v1");
    input_h.update_field("target", resolved_target.to_string_lossy().as_bytes());
    if resolved_target.is_file() {
        let bytes = fs::read(resolved_target)?;
        input_h.update_field("file_bytes", &bytes);
    } else if resolved_target.is_dir() {
        let mut names = Vec::new();
        for e in fs::read_dir(resolved_target)?.flatten() {
            names.push(e.file_name().to_string_lossy().to_string());
        }
        names.sort();
        for n in names {
            input_h.update_field("entry", n.as_bytes());
        }
    }

    Ok(ScopedFingerprint {
        scoped_site_id: site.scoped_id(op_name, &resolved_target.to_string_lossy()),
        code_sha256: code_h.finalize_hex(),
        input_sha256: input_h.finalize_hex(),
    })
}

pub fn format_fp_brief(fp: &ScopedFingerprint) -> String {
    format!(
        "site=`{}`, code={}, input={}",
        fp.scoped_site_id,
        short_hash(Some(&fp.code_sha256)),
        short_hash(Some(&fp.input_sha256))
    )
}

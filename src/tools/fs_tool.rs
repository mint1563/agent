use crate::guardrails::approval::{
    confirm_scoped_read_decision, confirm_scoped_write_decision, ApprovalBroker, ApprovalMode,
};
use crate::guardrails::policy::{PolicyEngine, ZoneKind};
use crate::guardrails::scoped_tier1::{
    fingerprint_file_write, fingerprint_fs_read, ApprovalGrantStore, CallSiteContext,
};
use crate::storage::diff::unified_diff;
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use tokio::sync::Mutex as AsyncMutex;

const MAX_READ_BYTES: usize = 64 * 1024;
const MAX_MEMORY_SEARCH_FILE_BYTES: u64 = 256 * 1024;

/// 並列ワーカー間で同一ファイルへの同時書き込み競合を防ぐパス単位の非同期ロック管理
#[derive(Clone, Default)]
pub struct PathLockManager {
    locks: Arc<Mutex<HashMap<String, Arc<AsyncMutex<()>>>>>,
}

impl PathLockManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn lock_for(&self, resolved_path: &Path) -> Arc<AsyncMutex<()>> {
        let key = if cfg!(windows) {
            resolved_path
                .to_string_lossy()
                .replace('/', "\\")
                .to_ascii_lowercase()
        } else {
            resolved_path.to_string_lossy().to_string()
        };
        let mut map = self.locks.lock().unwrap_or_else(|e| e.into_inner());
        Arc::clone(
            map.entry(key)
                .or_insert_with(|| Arc::new(AsyncMutex::new(()))),
        )
    }
}

#[derive(Deserialize)]
struct ReadArgs {
    path: String,
    #[serde(default = "default_max_lines")]
    max_lines: usize,
}

fn default_max_lines() -> usize {
    400
}

#[derive(Deserialize)]
struct WriteArgs {
    path: String,
    content: String,
}

#[derive(Deserialize)]
struct ListArgs {
    #[serde(default = "default_dir")]
    path: String,
}

#[derive(Deserialize)]
struct MemoryListArgs {
    #[serde(default = "default_dir")]
    path: String,
    #[serde(default)]
    query: String,
}

#[derive(Deserialize)]
struct MemorySaveArgs {
    path: String,
    content: String,
    /// `"overwrite"` (default) または `"append"`
    #[serde(default = "default_overwrite_mode")]
    mode: String,
}

#[derive(Deserialize)]
struct MemoryDeleteArgs {
    path: String,
    #[serde(default)]
    reason: String,
}

fn default_dir() -> String {
    ".".to_string()
}

fn default_overwrite_mode() -> String {
    "overwrite".to_string()
}

// ============================================================================
// JSON Schemas
// ============================================================================

pub fn read_file_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": { "type": "string", "description": "Workspace-relative file path (code & verification zone)" },
            "max_lines": { "type": "integer", "description": "Maximum lines to return", "default": 400 }
        },
        "required": ["path"]
    })
}

pub fn write_file_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": { "type": "string", "description": "Workspace-relative file path for code handoff, build, and verification" },
            "content": { "type": "string", "description": "UTF-8 content to write" }
        },
        "required": ["path", "content"]
    })
}

pub fn list_dir_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": { "type": "string", "description": "Workspace-relative directory path", "default": "." }
        }
    })
}

pub fn memory_list_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": { "type": "string", "description": "Memory-relative directory path", "default": "." },
            "query": { "type": "string", "description": "Optional keyword to filter memory notes by path or content", "default": "" }
        }
    })
}

pub fn memory_read_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": { "type": "string", "description": "Memory-relative file path (e.g. `INDEX.md` or `rust/patterns.md`)" },
            "max_lines": { "type": "integer", "description": "Maximum lines to return", "default": 400 }
        },
        "required": ["path"]
    })
}

pub fn memory_save_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": { "type": "string", "description": "Memory-relative file path (e.g. `conventions.md`, `recipes/matrix.md`)" },
            "content": { "type": "string", "description": "Reusable knowledge, conventions, or verified findings in UTF-8" },
            "mode": {
                "type": "string",
                "enum": ["overwrite", "append"],
                "description": "`overwrite` (default) replaces the note; `append` adds to the end of an existing note",
                "default": "overwrite"
            }
        },
        "required": ["path", "content"]
    })
}

pub fn memory_delete_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": { "type": "string", "description": "Memory-relative file path to delete after merging or obsolescence" },
            "reason": { "type": "string", "description": "Short reason why this memory note is being removed", "default": "" }
        },
        "required": ["path"]
    })
}

pub fn write_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": { "type": "string", "description": "Output-relative file path for final deliverables (e.g. `report.md`, `diagram.svg`, `result.json`)" },
            "content": { "type": "string", "description": "Final verified deliverable UTF-8 content" }
        },
        "required": ["path", "content"]
    })
}

pub fn read_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": { "type": "string", "description": "Output-relative file path" },
            "max_lines": { "type": "integer", "description": "Maximum lines to return", "default": 400 }
        },
        "required": ["path"]
    })
}

pub fn list_output_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": { "type": "string", "description": "Output-relative directory path", "default": "." }
        }
    })
}

// ============================================================================
// Workspace Zone Tools (コード受け渡し・ビルド・テスト検証)
// ============================================================================

pub async fn exec_read_file(
    policy: &PolicyEngine,
    grant_store: &ApprovalGrantStore,
    broker: &ApprovalBroker,
    site: &CallSiteContext,
    approval_mode: ApprovalMode,
    args: Value,
) -> Result<String> {
    let parsed: ReadArgs = serde_json::from_value(args).context("invalid read_file arguments")?;
    exec_zone_read_file(
        policy,
        grant_store,
        broker,
        site,
        approval_mode,
        ZoneKind::Workspace,
        "read_file",
        "READ FILE",
        &parsed.path,
        parsed.max_lines,
    )
    .await
}

pub async fn exec_write_file(
    policy: &PolicyEngine,
    grant_store: &ApprovalGrantStore,
    broker: &ApprovalBroker,
    path_locks: &PathLockManager,
    site: &CallSiteContext,
    approval_mode: ApprovalMode,
    args: Value,
) -> Result<String> {
    let parsed: WriteArgs = serde_json::from_value(args).context("invalid write_file arguments")?;
    exec_zone_write_file(
        policy,
        grant_store,
        broker,
        path_locks,
        site,
        approval_mode,
        ZoneKind::Workspace,
        &parsed.path,
        &parsed.content,
        false,
    )
    .await
}

pub async fn exec_list_dir(
    policy: &PolicyEngine,
    grant_store: &ApprovalGrantStore,
    broker: &ApprovalBroker,
    site: &CallSiteContext,
    approval_mode: ApprovalMode,
    args: Value,
) -> Result<String> {
    let parsed: ListArgs = serde_json::from_value(args).context("invalid list_dir arguments")?;
    exec_zone_list_dir(
        policy,
        grant_store,
        broker,
        site,
        approval_mode,
        ZoneKind::Workspace,
        "list_dir",
        "LIST DIR",
        &parsed.path,
    )
    .await
}

// ============================================================================
// Memory Zone Tools (再利用知識の保管・検索・整理)
// ============================================================================

pub async fn exec_memory_list(
    policy: &PolicyEngine,
    grant_store: &ApprovalGrantStore,
    broker: &ApprovalBroker,
    site: &CallSiteContext,
    approval_mode: ApprovalMode,
    args: Value,
) -> Result<String> {
    let parsed: MemoryListArgs =
        serde_json::from_value(args).context("invalid memory_list arguments")?;
    let dir_path = policy.resolve_existing_in_zone(ZoneKind::Memory, &parsed.path)?;
    let param_tag = format!("entries:query={}", parsed.query.trim());
    let fp = fingerprint_fs_read(site, "memory_list", &dir_path, &param_tag)?;
    let display_target = format!("memory:{}", parsed.path);

    confirm_scoped_read_decision(
        broker,
        approval_mode,
        grant_store,
        &policy.workspace_root_display(),
        &site.site_key,
        "LIST MEMORY",
        &display_target,
        &fp,
    )
    .await?;

    let q_low = parsed.query.trim().to_ascii_lowercase();
    let mut rows = Vec::new();
    collect_memory_entries(
        policy.memory_root(),
        &dir_path,
        0,
        &q_low,
        policy,
        &mut rows,
    )?;
    rows.sort();

    if rows.is_empty() {
        if q_low.is_empty() {
            Ok("(memory zone is currently empty)".to_string())
        } else {
            Ok(format!(
                "(no memory notes matched query `{}`)",
                parsed.query.trim()
            ))
        }
    } else {
        Ok(rows.join("\n"))
    }
}

fn collect_memory_entries(
    mem_root: &Path,
    dir: &Path,
    depth: usize,
    query_low: &str,
    policy: &PolicyEngine,
    out: &mut Vec<String>,
) -> Result<()> {
    if depth > 4 || !dir.is_dir() {
        return Ok(());
    }
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        if ft.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        let low = name.to_ascii_lowercase();
        if matches!(low.as_str(), ".git" | ".cargo" | "data")
            || low == ".env"
            || low.starts_with(".env.")
            || low.ends_with(".local.toml")
        {
            continue;
        }
        let path = entry.path();
        if ft.is_dir() {
            collect_memory_entries(mem_root, &path, depth + 1, query_low, policy, out)?;
        } else if ft.is_file() {
            let rel = path
                .strip_prefix(mem_root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let meta = std::fs::metadata(&path).ok();
            let size = meta.map(|m| m.len()).unwrap_or(0);

            let raw_text = if size <= MAX_MEMORY_SEARCH_FILE_BYTES {
                std::fs::read_to_string(&path).ok()
            } else {
                None
            };

            if !query_low.is_empty() {
                let path_hit = rel.to_ascii_lowercase().contains(query_low);
                let body_hit = raw_text
                    .as_deref()
                    .is_some_and(|t| t.to_ascii_lowercase().contains(query_low));
                if !path_hit && !body_hit {
                    continue;
                }
            }

            let title_hint = raw_text
                .as_deref()
                .and_then(|t| {
                    t.lines()
                        .map(str::trim)
                        .find(|l| !l.is_empty())
                        .map(|l| policy.mask_secrets(l))
                })
                .unwrap_or_default();
            let clean_hint: String = title_hint.replace('\n', " ").chars().take(72).collect();

            if clean_hint.is_empty() {
                out.push(format!("{rel}\t({size} B)"));
            } else {
                out.push(format!("{rel}\t({size} B)\t{clean_hint}"));
            }
        }
    }
    Ok(())
}

pub async fn exec_memory_read(
    policy: &PolicyEngine,
    grant_store: &ApprovalGrantStore,
    broker: &ApprovalBroker,
    site: &CallSiteContext,
    approval_mode: ApprovalMode,
    args: Value,
) -> Result<String> {
    let parsed: ReadArgs = serde_json::from_value(args).context("invalid memory_read arguments")?;
    exec_zone_read_file(
        policy,
        grant_store,
        broker,
        site,
        approval_mode,
        ZoneKind::Memory,
        "memory_read",
        "READ MEMORY",
        &parsed.path,
        parsed.max_lines,
    )
    .await
}

pub async fn exec_memory_save(
    policy: &PolicyEngine,
    grant_store: &ApprovalGrantStore,
    broker: &ApprovalBroker,
    path_locks: &PathLockManager,
    site: &CallSiteContext,
    approval_mode: ApprovalMode,
    args: Value,
) -> Result<String> {
    let parsed: MemorySaveArgs =
        serde_json::from_value(args).context("invalid memory_save arguments")?;
    let append = parsed.mode.trim().eq_ignore_ascii_case("append");
    exec_zone_write_file(
        policy,
        grant_store,
        broker,
        path_locks,
        site,
        approval_mode,
        ZoneKind::Memory,
        &parsed.path,
        &parsed.content,
        append,
    )
    .await
}

pub async fn exec_memory_delete(
    policy: &PolicyEngine,
    grant_store: &ApprovalGrantStore,
    broker: &ApprovalBroker,
    path_locks: &PathLockManager,
    site: &CallSiteContext,
    approval_mode: ApprovalMode,
    args: Value,
) -> Result<String> {
    let parsed: MemoryDeleteArgs =
        serde_json::from_value(args).context("invalid memory_delete arguments")?;
    let (path, mut decision) = policy.evaluate_memory_delete(&parsed.path)?;

    if !parsed.reason.trim().is_empty() {
        decision = crate::guardrails::policy::WriteDecision::NeedsApproval(format!(
            "memory delete ({})",
            parsed.reason.trim()
        ));
    }

    let file_mutex = path_locks.lock_for(&path);
    let _file_guard = file_mutex.lock().await;

    if !path.is_file() {
        bail!("memory file no longer exists on disk: {}", parsed.path);
    }

    let fp = fingerprint_file_write(site, &path, b"__DELETE_MEMORY_FILE__")?;
    let existing = std::fs::read(&path).unwrap_or_default();
    let existing_str = String::from_utf8_lossy(&existing);
    let rel_clean = path
        .strip_prefix(policy.memory_root())
        .unwrap_or(&path)
        .to_string_lossy()
        .replace('\\', "/");
    let display_target = format!("memory_delete:{rel_clean}");
    let diff_preview = unified_diff(&display_target, Some(&existing_str), "");
    let preview_capped = diff_preview.lines().take(60).collect::<Vec<_>>().join("\n") + "\n";

    confirm_scoped_write_decision(
        broker,
        approval_mode,
        grant_store,
        &policy.workspace_root_display(),
        &site.site_key,
        &display_target,
        &preview_capped,
        &decision,
        &fp,
    )
    .await?;

    let verify_fp = fingerprint_file_write(site, &path, b"__DELETE_MEMORY_FILE__")?;
    if verify_fp != fp {
        bail!(
            "SECURITY ALERT (TOCTOU): memory file `{rel_clean}` changed on disk before deletion completed"
        );
    }

    std::fs::remove_file(&path)
        .with_context(|| format!("failed to delete memory file {}", path.display()))?;

    // 空になったサブディレクトリのみ memory_root 配下で安全に整理
    let mut cur = path.parent();
    while let Some(dir) = cur {
        if dir == policy.memory_root() || !dir.starts_with(policy.memory_root()) {
            break;
        }
        let is_empty = std::fs::read_dir(dir)
            .ok()
            .is_some_and(|mut it| it.next().is_none());
        if is_empty {
            let _ = std::fs::remove_dir(dir);
            cur = dir.parent();
        } else {
            break;
        }
    }

    Ok(format!("deleted memory file memory:{rel_clean}"))
}

// ============================================================================
// Output Zone Tools (検証済み成果物の出力・確認)
// ============================================================================

pub async fn exec_write_output(
    policy: &PolicyEngine,
    grant_store: &ApprovalGrantStore,
    broker: &ApprovalBroker,
    path_locks: &PathLockManager,
    site: &CallSiteContext,
    approval_mode: ApprovalMode,
    args: Value,
) -> Result<String> {
    let parsed: WriteArgs =
        serde_json::from_value(args).context("invalid write_output arguments")?;
    exec_zone_write_file(
        policy,
        grant_store,
        broker,
        path_locks,
        site,
        approval_mode,
        ZoneKind::Output,
        &parsed.path,
        &parsed.content,
        false,
    )
    .await
}

pub async fn exec_read_output(
    policy: &PolicyEngine,
    grant_store: &ApprovalGrantStore,
    broker: &ApprovalBroker,
    site: &CallSiteContext,
    approval_mode: ApprovalMode,
    args: Value,
) -> Result<String> {
    let parsed: ReadArgs = serde_json::from_value(args).context("invalid read_output arguments")?;
    exec_zone_read_file(
        policy,
        grant_store,
        broker,
        site,
        approval_mode,
        ZoneKind::Output,
        "read_output",
        "READ OUTPUT",
        &parsed.path,
        parsed.max_lines,
    )
    .await
}

pub async fn exec_list_output(
    policy: &PolicyEngine,
    grant_store: &ApprovalGrantStore,
    broker: &ApprovalBroker,
    site: &CallSiteContext,
    approval_mode: ApprovalMode,
    args: Value,
) -> Result<String> {
    let parsed: ListArgs = serde_json::from_value(args).context("invalid list_output arguments")?;
    exec_zone_list_dir(
        policy,
        grant_store,
        broker,
        site,
        approval_mode,
        ZoneKind::Output,
        "list_output",
        "LIST OUTPUT",
        &parsed.path,
    )
    .await
}

// ============================================================================
// Zone-Common Validated Helpers
// ============================================================================

#[allow(clippy::too_many_arguments)]
async fn exec_zone_read_file(
    policy: &PolicyEngine,
    grant_store: &ApprovalGrantStore,
    broker: &ApprovalBroker,
    site: &CallSiteContext,
    approval_mode: ApprovalMode,
    zone: ZoneKind,
    op_name: &str,
    op_label: &str,
    raw_path: &str,
    max_lines: usize,
) -> Result<String> {
    let path = policy.resolve_existing_in_zone(zone, raw_path)?;
    let param_tag = format!("max_lines={max_lines}");
    let fp = fingerprint_fs_read(site, op_name, &path, &param_tag)?;
    let display_target = format_zone_display_target(zone, raw_path);

    confirm_scoped_read_decision(
        broker,
        approval_mode,
        grant_store,
        &policy.workspace_root_display(),
        &site.site_key,
        op_label,
        &display_target,
        &fp,
    )
    .await?;

    let verify_fp = fingerprint_fs_read(site, op_name, &path, &param_tag)?;
    if verify_fp != fp {
        bail!("SECURITY ALERT (TOCTOU): `{display_target}` changed on disk after verification");
    }

    let bytes =
        std::fs::read(&path).with_context(|| format!("failed to read {}", path.display()))?;

    let truncated_bytes = bytes.len() > MAX_READ_BYTES;
    let slice = if truncated_bytes {
        &bytes[..MAX_READ_BYTES]
    } else {
        &bytes[..]
    };
    let text = String::from_utf8_lossy(slice);

    let mut out = String::new();
    for (i, line) in text.lines().take(max_lines).enumerate() {
        out.push_str(&format!("{:>4}: {}\n", i + 1, line));
    }
    if truncated_bytes {
        out.push_str("\n[TRUNCATED: exceeded 64KB limit]\n");
    }
    Ok(policy.mask_secrets(&out))
}

#[allow(clippy::too_many_arguments)]
async fn exec_zone_list_dir(
    policy: &PolicyEngine,
    grant_store: &ApprovalGrantStore,
    broker: &ApprovalBroker,
    site: &CallSiteContext,
    approval_mode: ApprovalMode,
    zone: ZoneKind,
    op_name: &str,
    op_label: &str,
    raw_path: &str,
) -> Result<String> {
    let path = policy.resolve_existing_in_zone(zone, raw_path)?;
    let fp = fingerprint_fs_read(site, op_name, &path, "entries")?;
    let display_target = format_zone_display_target(zone, raw_path);

    confirm_scoped_read_decision(
        broker,
        approval_mode,
        grant_store,
        &policy.workspace_root_display(),
        &site.site_key,
        op_label,
        &display_target,
        &fp,
    )
    .await?;

    let mut entries = Vec::new();
    for entry in std::fs::read_dir(&path)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
        let low = name.to_ascii_lowercase();
        if matches!(low.as_str(), ".git" | ".cargo" | "data")
            || low == ".env"
            || low.starts_with(".env.")
            || low.ends_with(".local.toml")
        {
            continue;
        }
        let kind = if entry.file_type()?.is_dir() {
            "dir"
        } else {
            "file"
        };
        entries.push(format!("{kind}\t{name}"));
    }
    entries.sort();
    Ok(entries.join("\n"))
}

#[allow(clippy::too_many_arguments)]
async fn exec_zone_write_file(
    policy: &PolicyEngine,
    grant_store: &ApprovalGrantStore,
    broker: &ApprovalBroker,
    path_locks: &PathLockManager,
    site: &CallSiteContext,
    approval_mode: ApprovalMode,
    zone: ZoneKind,
    raw_path: &str,
    raw_content: &str,
    append_if_exists: bool,
) -> Result<String> {
    let prelim_path = policy.resolve_writable_in_zone(zone, raw_path)?;
    let file_mutex = path_locks.lock_for(&prelim_path);
    let _file_guard = file_mutex.lock().await;

    let existing_opt = if prelim_path.is_file() {
        Some(std::fs::read(&prelim_path).unwrap_or_default())
    } else {
        None
    };

    let final_content = if append_if_exists {
        if let Some(ref existing_bytes) = existing_opt {
            let mut base = String::from_utf8_lossy(existing_bytes).to_string();
            if !base.is_empty() && !base.ends_with('\n') {
                base.push('\n');
            }
            base.push_str(raw_content);
            base
        } else {
            raw_content.to_string()
        }
    } else {
        raw_content.to_string()
    };

    let (path, decision) = policy.evaluate_write_in_zone(zone, raw_path, &final_content)?;
    let fp = fingerprint_file_write(site, &path, final_content.as_bytes())?;

    let zroot = policy.zone_root(zone);
    let clean_rel = path
        .strip_prefix(zroot)
        .unwrap_or(&path)
        .to_string_lossy()
        .replace('\\', "/");
    let display_target = format_zone_display_target(zone, &clean_rel);

    let diff_preview = match &existing_opt {
        Some(bytes) => {
            let existing_str = String::from_utf8_lossy(bytes);
            unified_diff(&display_target, Some(&existing_str), &final_content)
        }
        None => unified_diff(&display_target, None, &final_content),
    };
    let preview_capped: String =
        diff_preview.lines().take(60).collect::<Vec<_>>().join("\n") + "\n";

    confirm_scoped_write_decision(
        broker,
        approval_mode,
        grant_store,
        &policy.workspace_root_display(),
        &site.site_key,
        &display_target,
        &preview_capped,
        &decision,
        &fp,
    )
    .await?;

    let verify_fp = fingerprint_file_write(site, &path, final_content.as_bytes())?;
    if verify_fp != fp {
        bail!(
            "SECURITY ALERT (TOCTOU): target `{display_target}` changed on disk before write completed"
        );
    }

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    std::fs::write(&path, final_content.as_bytes())
        .with_context(|| format!("failed to write {}", path.display()))?;

    Ok(format!(
        "wrote {} bytes to {display_target}",
        final_content.len()
    ))
}

fn format_zone_display_target(zone: ZoneKind, rel_path: &str) -> String {
    match zone {
        ZoneKind::Workspace => rel_path.to_string(),
        ZoneKind::Memory => format!("memory:{rel_path}"),
        ZoneKind::Output => format!("output:{rel_path}"),
    }
}

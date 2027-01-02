use super::builtins::{
    BUILTIN_AUTO_WHITELIST, BUILTIN_HARD_DENY_PATTERNS, BUILTIN_PROMPT_WHITELIST,
    IMMUTABLE_AGENT_CORE_ITEMS, IMMUTABLE_BLOCKED_EXTENSIONS,
};
use super::shell_lexer::{
    matches_deny_pattern, normalize_prog_name, split_safe_and_chain, split_shell_tokens,
    tokens_eq_ci,
};
use crate::config::{derive_default_memory_dir, derive_default_output_dir, GuardrailsConfig};
use crate::storage::hash::{sha256_hex, short_hash};
use anyhow::{bail, ensure, Context, Result};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use tracing::{debug, warn};

/// エージェントが扱う 3 つの分離ストレージゾーン
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ZoneKind {
    /// 今後の実行でも再利用する知識・設計規約・レシピの保管領域
    Memory,
    /// コードの受け渡し・ビルド・テスト検証を行う作業領域
    Workspace,
    /// 検証済みの最終成果物を出力する専用領域
    Output,
}

impl ZoneKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Memory => "memory",
            Self::Workspace => "workspace",
            Self::Output => "output",
        }
    }
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteDecision {
    AutoApproved,
    NeedsApproval(String),
}

#[allow(dead_code)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandDecision {
    AutoApproved {
        matched_rules: Vec<String>,
    },
    NeedsApproval {
        reason: String,
        matched_rules: Vec<String>,
    },
    Denied(String),
}

#[derive(Debug, Clone)]
pub struct PolicySummary {
    pub workspace_root: String,
    pub memory_root: String,
    pub output_root: String,
    pub sealed_config_path: Option<String>,
    pub sealed_config_sha256: Option<String>,
    pub tier1_auto_commands: Vec<String>,
    pub tier2_prompt_commands: Vec<String>,
    pub rejected_config_commands: Vec<String>,
    pub immutable_locked_paths: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct PolicyEngine {
    workspace_root: PathBuf,
    memory_root: PathBuf,
    output_root: PathBuf,
    config_seal: Option<(PathBuf, String)>,
    denied_commands: Vec<String>,
    effective_auto_whitelist: Vec<(String, Vec<String>)>,
    effective_prompt_whitelist: Vec<(String, Vec<String>)>,
    rejected_config_commands: Vec<String>,
    immutable_denied_roots: Vec<(PathBuf, String)>,
    denied_write_roots: Vec<PathBuf>,
    protected_write_roots: Vec<(PathBuf, String)>,
    mask_env_patterns: Vec<String>,
}

impl PolicyEngine {
    /// 互換 API：`workspace_dir` から既定の `memory_dir` / `output_dir` を導出して初期化する
    pub fn with_agent_home(
        workspace_dir: impl AsRef<Path>,
        agent_home_dir: Option<&Path>,
        config_file_path: Option<&Path>,
        cfg: &GuardrailsConfig,
    ) -> Result<Self> {
        let ws = workspace_dir.as_ref();
        let mem = derive_default_memory_dir(ws);
        let out = derive_default_output_dir(ws);
        Self::with_zones(ws, &mem, &out, agent_home_dir, config_file_path, cfg)
    }

    /// `workspace` / `memory` / `output` の 3 ゾーンを明示指定して初期化する
    pub fn with_zones(
        workspace_dir: impl AsRef<Path>,
        memory_dir: impl AsRef<Path>,
        output_dir: impl AsRef<Path>,
        agent_home_dir: Option<&Path>,
        config_file_path: Option<&Path>,
        cfg: &GuardrailsConfig,
    ) -> Result<Self> {
        let root = ensure_and_canonicalize_zone_dir(workspace_dir.as_ref(), "workspace_dir")?;
        let memory_root = ensure_and_canonicalize_zone_dir(memory_dir.as_ref(), "memory_dir")?;
        let output_root = ensure_and_canonicalize_zone_dir(output_dir.as_ref(), "output_dir")?;

        let config_seal = if let Some(cfg_path) = config_file_path {
            let canon_cfg = std::fs::canonicalize(cfg_path).with_context(|| {
                format!("failed to canonicalize config file: {}", cfg_path.display())
            })?;
            let bytes = std::fs::read(&canon_cfg).with_context(|| {
                format!(
                    "failed to read config file for sealing: {}",
                    canon_cfg.display()
                )
            })?;
            Some((canon_cfg, sha256_hex(&bytes)))
        } else {
            None
        };

        let mut effective_auto_whitelist: Vec<(String, Vec<String>)> = Vec::new();
        let mut effective_prompt_whitelist: Vec<(String, Vec<String>)> = Vec::new();
        let mut rejected_config_commands: Vec<String> = Vec::new();

        for rule in &cfg.allowed_commands {
            let trimmed = rule.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some(toks) = split_shell_tokens(trimmed) else {
                warn!("ignoring malformed allowed_commands entry `{trimmed}`");
                rejected_config_commands.push(format!("{trimmed} (malformed)"));
                continue;
            };
            if toks.is_empty() {
                continue;
            }

            if matches_builtin_ceiling(&toks, BUILTIN_AUTO_WHITELIST) {
                push_unique_rule(&mut effective_auto_whitelist, trimmed, toks);
            } else if matches_builtin_ceiling(&toks, BUILTIN_PROMPT_WHITELIST) {
                debug!(
                    "guardrails.allowed_commands entry `{trimmed}` placed in initial Tier-2 (demotes to Tier-1 after human approval when site/code/input unchanged)"
                );
                push_unique_rule(&mut effective_prompt_whitelist, trimmed, toks);
            } else {
                warn!(
                    "SECURITY: ignoring guardrails.allowed_commands entry `{trimmed}` (not in compiled master whitelist)"
                );
                rejected_config_commands.push(format!("{trimmed} (blocked by Layer-2 ceiling)"));
            }
        }

        for rule in &cfg.prompt_commands {
            let trimmed = rule.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some(toks) = split_shell_tokens(trimmed) else {
                warn!("ignoring malformed prompt_commands entry `{trimmed}`");
                rejected_config_commands.push(format!("{trimmed} (malformed)"));
                continue;
            };
            if toks.is_empty() {
                continue;
            }

            if matches_builtin_ceiling(&toks, BUILTIN_PROMPT_WHITELIST)
                || matches_builtin_ceiling(&toks, BUILTIN_AUTO_WHITELIST)
            {
                if !effective_auto_whitelist
                    .iter()
                    .any(|(_, existing)| tokens_eq_ci(existing, &toks))
                {
                    push_unique_rule(&mut effective_prompt_whitelist, trimmed, toks);
                }
            } else {
                warn!(
                    "SECURITY: ignoring guardrails.prompt_commands entry `{trimmed}` (not in compiled master whitelist)"
                );
                rejected_config_commands.push(format!("{trimmed} (blocked by Layer-2 ceiling)"));
            }
        }

        let immutable_denied_roots = Self::collect_agent_core_roots(&config_seal, agent_home_dir);

        let denied_write_roots = cfg
            .denied_paths
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .filter_map(|rel| normalize_under_base(&root, rel).ok())
            .collect();

        let protected_write_roots = cfg
            .protected_paths
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .filter_map(|rel| {
                normalize_under_base(&root, rel)
                    .ok()
                    .map(|p| (p, format!("protected_paths (`{rel}`)")))
            })
            .collect();

        Ok(Self {
            workspace_root: root,
            memory_root,
            output_root,
            config_seal,
            denied_commands: cfg.denied_commands.clone(),
            effective_auto_whitelist,
            effective_prompt_whitelist,
            rejected_config_commands,
            immutable_denied_roots,
            denied_write_roots,
            protected_write_roots,
            mask_env_patterns: cfg.mask_env_patterns.clone(),
        })
    }

    /// ホストアプリ（`agent-gui` 等）から追加の Layer-1 書き込み禁止パスを登録する
    pub fn add_immutable_locked_path(&mut self, path: impl AsRef<Path>, label: impl Into<String>) {
        let raw = path.as_ref();
        let resolved = std::fs::canonicalize(raw).unwrap_or_else(|_| {
            if raw.is_absolute() {
                raw.to_path_buf()
            } else {
                self.workspace_root.join(raw)
            }
        });
        if !self
            .immutable_denied_roots
            .iter()
            .any(|(existing, _)| existing == &resolved)
        {
            self.immutable_denied_roots.push((resolved, label.into()));
        }
    }

    fn collect_agent_core_roots(
        config_seal: &Option<(PathBuf, String)>,
        agent_home_dir: Option<&Path>,
    ) -> Vec<(PathBuf, String)> {
        let mut roots: Vec<(PathBuf, String)> = Vec::new();
        if let Some((sealed_cfg, _)) = config_seal {
            roots.push((
                sealed_cfg.clone(),
                "active config.toml (immutable Layer-1 lock)".to_string(),
            ));
        }

        let mut candidate_homes: Vec<PathBuf> = Vec::new();
        if let Some(home_raw) = agent_home_dir {
            if let Ok(home_canon) = std::fs::canonicalize(home_raw) {
                candidate_homes.push(home_canon);
            }
        }

        let mut exe_crate_root: Option<PathBuf> = None;
        if let Ok(exe) = std::env::current_exe().and_then(std::fs::canonicalize) {
            for anc in exe.ancestors().skip(1).take(4) {
                if anc.join("Cargo.toml").is_file() && anc.join("src").is_dir() {
                    let anc_buf = anc.to_path_buf();
                    exe_crate_root = Some(anc_buf.clone());
                    if !candidate_homes.contains(&anc_buf) {
                        candidate_homes.push(anc_buf);
                    }
                    break;
                }
            }
        }

        let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
        if let Ok(manifest_canon) = std::fs::canonicalize(manifest_dir) {
            if let Some(ref host_root) = exe_crate_root {
                if &manifest_canon != host_root && path_starts_with_ci(&manifest_canon, host_root) {
                    if !roots.iter().any(|(p, _)| p == &manifest_canon) {
                        roots.push((
                            manifest_canon.clone(),
                            "embedded agent submodule root (immutable Layer-1 lock)".to_string(),
                        ));
                    }
                }
            }
            if !candidate_homes.contains(&manifest_canon) {
                candidate_homes.push(manifest_canon);
            }
        }

        for home_canon in candidate_homes {
            for item in IMMUTABLE_AGENT_CORE_ITEMS {
                let locked_path = home_canon.join(item);
                if !roots.iter().any(|(p, _)| p == &locked_path) {
                    roots.push((
                        locked_path,
                        format!("agent core `{item}` (immutable Layer-1 lock)"),
                    ));
                }
            }
        }
        roots
    }

    pub fn verify_config_seal(&self) -> Result<()> {
        let Some((cfg_path, expected_hash)) = &self.config_seal else {
            return Ok(());
        };
        let bytes = std::fs::read(cfg_path).with_context(|| {
            format!(
                "SECURITY ALERT: sealed config file became unreadable during execution: {}",
                strip_win_verbatim(cfg_path)
            )
        })?;
        let actual_hash = sha256_hex(&bytes);
        if &actual_hash != expected_hash {
            bail!(
                "SECURITY ALERT: config.toml tamper detected during execution (expected sha256={}, actual={}). Aborting operation.",
                short_hash(Some(expected_hash)),
                short_hash(Some(&actual_hash))
            );
        }
        Ok(())
    }

    pub fn summary(&self) -> PolicySummary {
        let (sealed_path, sealed_sha) = match &self.config_seal {
            Some((p, h)) => (Some(strip_win_verbatim(p)), Some(h.clone())),
            None => (None, None),
        };
        PolicySummary {
            workspace_root: self.workspace_root_display(),
            memory_root: self.memory_root_display(),
            output_root: self.output_root_display(),
            sealed_config_path: sealed_path,
            sealed_config_sha256: sealed_sha,
            tier1_auto_commands: self
                .effective_auto_whitelist
                .iter()
                .map(|(l, _)| l.clone())
                .collect(),
            tier2_prompt_commands: self
                .effective_prompt_whitelist
                .iter()
                .map(|(l, _)| l.clone())
                .collect(),
            rejected_config_commands: self.rejected_config_commands.clone(),
            immutable_locked_paths: self
                .immutable_denied_roots
                .iter()
                .map(|(p, label)| format!("{} [{}]", strip_win_verbatim(p), label))
                .collect(),
        }
    }

    pub fn zone_root(&self, zone: ZoneKind) -> &Path {
        match zone {
            ZoneKind::Memory => &self.memory_root,
            ZoneKind::Workspace => &self.workspace_root,
            ZoneKind::Output => &self.output_root,
        }
    }

    pub fn zone_root_display(&self, zone: ZoneKind) -> String {
        strip_win_verbatim(self.zone_root(zone))
    }

    pub fn resolve_existing_path(&self, rel_or_abs: &str) -> Result<PathBuf> {
        self.resolve_existing_in_zone(ZoneKind::Workspace, rel_or_abs)
    }

    pub fn resolve_existing_path_from(&self, base: &Path, rel_or_abs: &str) -> Result<PathBuf> {
        self.verify_config_seal()?;
        let cleaned = strip_zone_scheme(ZoneKind::Workspace, rel_or_abs);
        let candidate = base.join(cleaned);
        let canonical = std::fs::canonicalize(&candidate)
            .with_context(|| format!("path not found or inaccessible: {rel_or_abs}"))?;
        self.ensure_inside_zone(ZoneKind::Workspace, &canonical)?;
        self.ensure_not_secret_or_denied_read(ZoneKind::Workspace, &canonical, rel_or_abs)?;
        Ok(canonical)
    }

    pub fn resolve_existing_in_zone(&self, zone: ZoneKind, rel_or_abs: &str) -> Result<PathBuf> {
        self.verify_config_seal()?;
        let zroot = self.zone_root(zone);
        let cleaned = strip_zone_scheme(zone, rel_or_abs);
        let candidate = zroot.join(cleaned);
        let canonical = std::fs::canonicalize(&candidate).with_context(|| {
            format!(
                "{} path not found or inaccessible: {rel_or_abs}",
                zone.as_str()
            )
        })?;
        self.ensure_inside_zone(zone, &canonical)?;
        self.ensure_not_secret_or_denied_read(zone, &canonical, rel_or_abs)?;
        Ok(canonical)
    }

    fn ensure_not_secret_or_denied_read(
        &self,
        zone: ZoneKind,
        canonical: &Path,
        raw_label: &str,
    ) -> Result<()> {
        let zroot = self.zone_root(zone);
        if let Ok(rel_inside) = canonical.strip_prefix(zroot) {
            for comp in rel_inside.components() {
                if let Component::Normal(os) = comp {
                    let low = os.to_string_lossy().to_ascii_lowercase();
                    if matches!(low.as_str(), ".git" | ".cargo")
                        || low == ".env"
                        || low.starts_with(".env.")
                        || low.ends_with(".local.toml")
                    {
                        bail!(
                            "[TIER-3 BLOCKED] reading secret/internal path `{low}` is prohibited: {raw_label}"
                        );
                    }
                }
            }
        }
        for (locked_root, label) in &self.immutable_denied_roots {
            let low_label = label.to_ascii_lowercase();
            if (low_label.contains("`.git`")
                || low_label.contains("`.cargo`")
                || low_label.contains("`data`"))
                && (canonical == locked_root || path_starts_with_ci(canonical, locked_root))
            {
                bail!("[TIER-3 BLOCKED] reading {label} is prohibited: {raw_label}");
            }
        }
        for denied in &self.denied_write_roots {
            if canonical == denied || path_starts_with_ci(canonical, denied) {
                bail!(
                    "[TIER-3 BLOCKED] read blocked by guardrails.denied_paths (`{}`): {raw_label}",
                    strip_win_verbatim(denied)
                );
            }
        }
        Ok(())
    }

    pub fn resolve_writable_path(&self, rel_or_abs: &str) -> Result<PathBuf> {
        self.resolve_writable_in_zone(ZoneKind::Workspace, rel_or_abs)
    }

    pub fn resolve_writable_in_zone(&self, zone: ZoneKind, rel_or_abs: &str) -> Result<PathBuf> {
        self.verify_config_seal()?;
        let zroot = self.zone_root(zone);
        let cleaned = strip_zone_scheme(zone, rel_or_abs);
        let resolved = self.resolve_candidate_inside_zone(zone, zroot, cleaned)?;
        if resolved == zroot {
            bail!(
                "[TIER-3 BLOCKED] {} target path must include a file name: {rel_or_abs}",
                zone.as_str()
            );
        }

        if let Ok(rel_inside) = resolved.strip_prefix(zroot) {
            for comp in rel_inside.components() {
                if let Component::Normal(os) = comp {
                    let part_low = os.to_string_lossy().to_ascii_lowercase();
                    if matches!(part_low.as_str(), ".git" | ".cargo") {
                        bail!(
                            "[TIER-3 BLOCKED] write to `{part_low}` directory is prohibited by immutable security policy: {rel_or_abs}"
                        );
                    }
                }
            }
        }

        let fname = resolved
            .file_name()
            .and_then(|n| n.to_str())
            .context("target path must include a file name")?;
        let fname_low = fname.to_ascii_lowercase();

        if fname_low == ".env"
            || fname_low.starts_with(".env.")
            || fname_low.ends_with(".local.toml")
            || fname_low == "rust-toolchain"
            || fname_low == "rust-toolchain.toml"
        {
            bail!(
                "[TIER-3 BLOCKED] write to secret/toolchain/override file is prohibited by immutable policy: {rel_or_abs}"
            );
        }

        if let Some(ext) = Path::new(&fname_low).extension().and_then(|e| e.to_str()) {
            if IMMUTABLE_BLOCKED_EXTENSIONS.contains(&ext) {
                bail!(
                    "[TIER-3 BLOCKED] writing executable/script file (`.{ext}`) is prohibited by immutable policy: {rel_or_abs}"
                );
            }
        }

        for (locked_root, label) in &self.immutable_denied_roots {
            if resolved == *locked_root || path_starts_with_ci(&resolved, locked_root) {
                bail!("[TIER-3 BLOCKED] write to {label} is prohibited: {rel_or_abs}");
            }
        }

        for denied in &self.denied_write_roots {
            if resolved == *denied || path_starts_with_ci(&resolved, denied) {
                bail!(
                    "[TIER-3 BLOCKED] write blocked by guardrails.denied_paths (`{}`): {rel_or_abs}",
                    strip_win_verbatim(denied)
                );
            }
        }

        Ok(resolved)
    }

    pub fn evaluate_write(
        &self,
        rel_or_abs: &str,
        content: &str,
    ) -> Result<(PathBuf, WriteDecision)> {
        self.evaluate_write_in_zone(ZoneKind::Workspace, rel_or_abs, content)
    }

    pub fn evaluate_write_in_zone(
        &self,
        zone: ZoneKind,
        rel_or_abs: &str,
        content: &str,
    ) -> Result<(PathBuf, WriteDecision)> {
        let resolved = self.resolve_writable_in_zone(zone, rel_or_abs)?;
        let fname_low = resolved
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        let zone_note = match zone {
            ZoneKind::Memory => {
                "memory store write: initial Tier-2 human review required (demotes to Tier-1 while unchanged)"
            }
            ZoneKind::Workspace => {
                "initial Tier-2 human review required (demotes to Tier-1 at this site while code/input unchanged)"
            }
            ZoneKind::Output => {
                "output deliverable write: initial Tier-2 human review required (demotes to Tier-1 while unchanged)"
            }
        };
        let mut notes = vec![zone_note.to_string()];

        for (prot_root, label) in &self.protected_write_roots {
            if resolved == *prot_root || path_starts_with_ci(&resolved, prot_root) {
                notes.push(format!("matches {label}"));
            }
        }

        if fname_low == "build.rs" {
            notes.push("WARNING: Cargo `build.rs` executes host code at compile time".to_string());
        }

        if fname_low == "cargo.toml" {
            let compact: String = content
                .to_ascii_lowercase()
                .chars()
                .filter(|c| !c.is_whitespace() && *c != '"')
                .collect();
            if compact.contains("proc-macro=true") || compact.contains("build=") {
                notes.push(
                    "WARNING: Cargo.toml defines custom `build` script or `proc-macro`".to_string(),
                );
            }
        }

        if fname_low.ends_with(".rs")
            && (content.contains("Command")
                || content.contains("std::fs")
                || content.contains("std::net")
                || content.contains("unsafe")
                || content.contains("\"../")
                || content.contains("\"..\\"))
        {
            notes.push(
                "WARNING: Rust source references process/fs/net/unsafe or parent path".to_string(),
            );
        }

        Ok((resolved, WriteDecision::NeedsApproval(notes.join("; "))))
    }

    /// `memory` 整理モード用：統合・不要化された既存メモリファイルの削除可否を判定する
    pub fn evaluate_memory_delete(&self, rel_or_abs: &str) -> Result<(PathBuf, WriteDecision)> {
        let resolved = self.resolve_writable_in_zone(ZoneKind::Memory, rel_or_abs)?;
        if !resolved.exists() {
            bail!("memory file to delete does not exist: {rel_or_abs}");
        }
        if !resolved.is_file() {
            bail!(
                "[TIER-3 BLOCKED] memory_delete only permits deleting individual files, not directories: {rel_or_abs}"
            );
        }
        Ok((
            resolved,
            WriteDecision::NeedsApproval(
                "memory organization: deleting obsolete/merged memory note (Tier-2 review required)"
                    .to_string(),
            ),
        ))
    }

    fn resolve_candidate_inside_zone(
        &self,
        zone: ZoneKind,
        base: &Path,
        rel_or_abs: &str,
    ) -> Result<PathBuf> {
        let trimmed = rel_or_abs.trim();
        if trimmed.is_empty() {
            bail!("target path must not be empty");
        }

        let normalized = normalize_under_base(base, trimmed)?;
        let mut cursor: &Path = normalized.as_path();
        let mut missing_tail: Vec<OsString> = Vec::new();
        while !cursor.exists() {
            let name = cursor
                .file_name()
                .with_context(|| format!("cannot resolve ancestor for path: {rel_or_abs}"))?;
            missing_tail.push(name.to_os_string());
            cursor = cursor
                .parent()
                .with_context(|| format!("cannot resolve parent for path: {rel_or_abs}"))?;
        }

        let canonical_base = std::fs::canonicalize(cursor).with_context(|| {
            format!(
                "failed to canonicalize ancestor directory: {}",
                cursor.display()
            )
        })?;
        self.ensure_inside_zone(zone, &canonical_base)?;

        let mut resolved = canonical_base;
        for part in missing_tail.into_iter().rev() {
            resolved.push(part);
        }
        self.ensure_inside_zone(zone, &resolved)?;
        Ok(resolved)
    }

    fn ensure_inside_zone(&self, zone: ZoneKind, path: &Path) -> Result<()> {
        let zroot = self.zone_root(zone);
        if !path_starts_with_ci(path, zroot) {
            bail!(
                "[TIER-3 BLOCKED] access denied outside {} ({}): {}",
                zone.as_str(),
                strip_win_verbatim(zroot),
                strip_win_verbatim(path)
            );
        }
        Ok(())
    }

    fn check_command(&self, cmd: &str) -> Result<()> {
        let normalized = cmd.trim().to_ascii_lowercase();
        for &builtin_pat in BUILTIN_HARD_DENY_PATTERNS {
            if matches_deny_pattern(&normalized, builtin_pat) {
                bail!(
                    "matched compiled-in hard denylist (`{}`)",
                    builtin_pat.trim()
                );
            }
        }
        for pattern in &self.denied_commands {
            if matches_deny_pattern(&normalized, pattern) {
                bail!("matched guardrails.denied_commands (`{}`)", pattern.trim());
            }
        }
        Ok(())
    }

    pub fn evaluate_command(&self, cmd: &str) -> CommandDecision {
        if let Err(e) = self.verify_config_seal() {
            return CommandDecision::Denied(e.to_string());
        }

        let trimmed = cmd.trim();
        if trimmed.is_empty() {
            return CommandDecision::Denied("command must not be empty".to_string());
        }

        if let Err(e) = self.check_command(trimmed) {
            return CommandDecision::Denied(e.to_string());
        }

        let segments = match split_safe_and_chain(trimmed) {
            Ok(segs) => segs,
            Err(reason) => return CommandDecision::Denied(reason),
        };

        let mut virtual_cwd = self.workspace_root.clone();
        let mut matched_rules = Vec::new();
        let mut prompt_reasons = Vec::new();

        for seg in segments {
            let Some(tokens) = split_shell_tokens(&seg) else {
                return CommandDecision::Denied("unclosed quote in command".to_string());
            };
            if tokens.is_empty() {
                return CommandDecision::Denied("empty command segment".to_string());
            }

            if tokens[0].contains('/') || tokens[0].contains('\\') || tokens[0].contains(':') {
                return CommandDecision::Denied(format!(
                    "path-qualified executable `{}` is prohibited by whitelist policy",
                    tokens[0]
                ));
            }

            let prog_norm = normalize_prog_name(&tokens[0]);

            if prog_norm == "cd" {
                let target_arg = if tokens.len() == 2 {
                    Some(tokens[1].as_str())
                } else if tokens.len() == 3 && tokens[1].eq_ignore_ascii_case("/d") {
                    Some(tokens[2].as_str())
                } else {
                    None
                };

                let Some(dir_arg) = target_arg else {
                    return CommandDecision::Denied(format!(
                        "`cd` syntax `{seg}` is not allowed by whitelist policy"
                    ));
                };

                if dir_arg == "~" || dir_arg.starts_with("~/") || dir_arg.starts_with("~\\") {
                    return CommandDecision::Denied(format!(
                        "`cd {dir_arg}` escapes workspace ({})",
                        self.workspace_root_display()
                    ));
                }

                match self.resolve_candidate_inside_zone(ZoneKind::Workspace, &virtual_cwd, dir_arg)
                {
                    Ok(next_cwd) => {
                        virtual_cwd = next_cwd;
                        matched_rules.push("cd (inside workspace)".to_string());
                        continue;
                    }
                    Err(_) => {
                        return CommandDecision::Denied(format!(
                            "`cd {dir_arg}` escapes workspace ({})",
                            self.workspace_root_display()
                        ));
                    }
                }
            }

            if let Err(deny_reason) =
                self.validate_segment_arguments(&prog_norm, &tokens[1..], &virtual_cwd)
            {
                return CommandDecision::Denied(deny_reason);
            }

            if let Some(rule_label) =
                match_rule_list(&prog_norm, &tokens, &self.effective_auto_whitelist)
            {
                matched_rules.push(rule_label.clone());
                prompt_reasons.push(format!("initial Tier-2 verification for `{rule_label}`"));
            } else if let Some(rule_label) =
                match_rule_list(&prog_norm, &tokens, &self.effective_prompt_whitelist)
            {
                prompt_reasons.push(format!("Tier-2 manual-confirm rule `{rule_label}`"));
                matched_rules.push(rule_label);
            } else {
                return CommandDecision::Denied(format!(
                    "command `{seg}` is not in the command whitelist (default-deny)"
                ));
            }
        }

        CommandDecision::NeedsApproval {
            reason: if prompt_reasons.is_empty() {
                "non-pure shell command requires human verification".to_string()
            } else {
                prompt_reasons.join("; ")
            },
            matched_rules,
        }
    }

    fn validate_segment_arguments(
        &self,
        prog_norm: &str,
        args: &[String],
        virtual_cwd: &Path,
    ) -> std::result::Result<(), String> {
        for arg in args {
            let flag_head = arg.split_once('=').map(|(f, _)| f).unwrap_or(arg.as_str());
            if flag_head.starts_with('-') && flag_head.contains('\\') {
                return Err(format!(
                    "backslash inside flag name `{flag_head}` is prohibited"
                ));
            }

            let low = arg.to_ascii_lowercase();

            if prog_norm == "cargo"
                && (low == "--config"
                    || low.starts_with("--config=")
                    || low == "-z"
                    || low.starts_with("-z")
                    || low == "-c"
                    || low.starts_with("-c"))
            {
                return Err(format!(
                    "cargo flag `{arg}` is prohibited by whitelist policy"
                ));
            }

            if prog_norm == "git"
                && (low == "-c"
                    || low.starts_with("-c")
                    || low == "--ext-diff"
                    || low == "--output"
                    || low.starts_with("--output=")
                    || low == "--file"
                    || low.starts_with("--file=")
                    || low.starts_with("--config-env")
                    || low.starts_with("--exec-path")
                    || low.starts_with("--upload-pack")
                    || low.starts_with("--receive-pack")
                    || low.starts_with("--work-tree")
                    || low.starts_with("--git-dir")
                    || low == "-f"
                    || low.starts_with("-f"))
            {
                return Err(format!(
                    "git flag `{arg}` is prohibited by whitelist policy"
                ));
            }

            if prog_norm == "rustc"
                && (low.starts_with("-o") || low.starts_with("-l") || low.starts_with("--out-dir"))
            {
                let attached = if let Some((_, v)) = arg.split_once('=') {
                    v
                } else if arg.len() > 2 && (low.starts_with("-o") || low.starts_with("-l")) {
                    &arg[2..]
                } else {
                    continue;
                };
                self.check_arg_confined(attached, virtual_cwd)?;
                continue;
            }

            let candidate_val = if arg.starts_with('-') {
                match arg.split_once('=') {
                    Some((_, val)) => val,
                    None => {
                        if arg.contains('/')
                            || arg.contains('\\')
                            || arg.contains("..")
                            || arg.contains(':')
                        {
                            &arg[2.min(arg.len())..]
                        } else {
                            continue;
                        }
                    }
                }
            } else {
                arg.as_str()
            };

            self.check_arg_confined(candidate_val, virtual_cwd)?;
        }
        Ok(())
    }

    fn check_arg_confined(
        &self,
        raw_val: &str,
        virtual_cwd: &Path,
    ) -> std::result::Result<(), String> {
        let v = raw_val.trim();
        if v.is_empty() {
            return Ok(());
        }
        if v.contains('*') || v.contains('?') {
            return Err(format!("wildcard glob argument `{v}` is prohibited"));
        }
        if v == "~" || v.starts_with("~/") || v.starts_with("~\\") {
            return Err(format!(
                "home directory path `{v}` is outside allowed zones ({})",
                self.workspace_root_display()
            ));
        }
        if v.starts_with("\\\\") {
            return Err(format!("UNC network path `{v}` is prohibited"));
        }
        if v.contains("://") {
            return Err(format!(
                "external URL argument `{v}` is prohibited by whitelist policy"
            ));
        }

        let bytes = v.as_bytes();
        let has_win_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
        let starts_slash = v.starts_with('/') || v.starts_with('\\');

        if starts_slash && !has_win_drive {
            let is_win_short_switch = cfg!(windows)
                && v.starts_with('/')
                && v.len() == 2
                && bytes[1].is_ascii_alphabetic();
            if !is_win_short_switch && !self.is_arg_inside_any_safe_zone(virtual_cwd, v) {
                return Err(format!(
                    "rooted path `{v}` resolves outside allowed zones (workspace={}, memory={}, output={})",
                    self.workspace_root_display(),
                    self.memory_root_display(),
                    self.output_root_display()
                ));
            }
            return Ok(());
        }

        let looks_like_path =
            has_win_drive || v.contains("..") || v.contains('/') || v.contains('\\');
        if looks_like_path && !self.is_arg_inside_any_safe_zone(virtual_cwd, v) {
            return Err(format!(
                "argument path `{v}` resolves outside allowed zones or hits a protected core path",
            ));
        }

        Ok(())
    }

    /// コマンド引数パスが `workspace` / `memory` / `output` のいずれかに収まり、かつ第1層ロックや秘密パスに該当しないか検査
    fn is_arg_inside_any_safe_zone(&self, virtual_cwd: &Path, raw_arg: &str) -> bool {
        for zone in [ZoneKind::Workspace, ZoneKind::Output, ZoneKind::Memory] {
            if let Ok(resolved) = self.resolve_candidate_inside_zone(zone, virtual_cwd, raw_arg) {
                let hits_locked = self.immutable_denied_roots.iter().any(|(locked, _)| {
                    resolved == *locked || path_starts_with_ci(&resolved, locked)
                });
                let hits_denied = self
                    .denied_write_roots
                    .iter()
                    .any(|denied| resolved == *denied || path_starts_with_ci(&resolved, denied));
                let hits_secret = resolved.components().any(|c| {
                    if let Component::Normal(os) = c {
                        let low = os.to_string_lossy().to_ascii_lowercase();
                        matches!(low.as_str(), ".git" | ".cargo")
                            || low == ".env"
                            || low.starts_with(".env.")
                            || low.ends_with(".local.toml")
                    } else {
                        false
                    }
                });
                if !hits_locked && !hits_denied && !hits_secret {
                    return true;
                }
            }
        }
        false
    }

    pub fn mask_secrets(&self, text: &str) -> String {
        let mut out_lines = Vec::new();
        for line in text.lines() {
            let masked_url = redact_url_credentials(line);
            let line_up = masked_url.to_ascii_uppercase();
            let matched = self
                .mask_env_patterns
                .iter()
                .filter(|p| !p.is_empty())
                .any(|p| line_up.contains(&p.to_ascii_uppercase()));

            if matched {
                if let Some((k, _)) = masked_url.split_once('=') {
                    out_lines.push(format!("{k}=***REDACTED***"));
                    continue;
                }
                if let Some((k, _)) = masked_url.split_once(':') {
                    out_lines.push(format!("{k}: \"***REDACTED***\""));
                    continue;
                }
            }
            out_lines.push(masked_url);
        }
        let mut joined = out_lines.join("\n");
        if text.ends_with('\n') {
            joined.push('\n');
        }
        joined
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    pub fn workspace_root_display(&self) -> String {
        strip_win_verbatim(&self.workspace_root)
    }

    pub fn memory_root(&self) -> &Path {
        &self.memory_root
    }

    pub fn memory_root_display(&self) -> String {
        strip_win_verbatim(&self.memory_root)
    }

    pub fn output_root(&self) -> &Path {
        &self.output_root
    }

    pub fn output_root_display(&self) -> String {
        strip_win_verbatim(&self.output_root)
    }
}

fn ensure_and_canonicalize_zone_dir(dir: &Path, field_name: &str) -> Result<PathBuf> {
    ensure!(
        !dir.as_os_str().is_empty(),
        "{field_name} must not be empty"
    );
    if !dir.exists() {
        std::fs::create_dir_all(dir).with_context(|| {
            format!("failed to create {field_name} directory: {}", dir.display())
        })?;
    }
    let canon = std::fs::canonicalize(dir)
        .with_context(|| format!("failed to canonicalize {field_name}: {}", dir.display()))?;
    ensure!(
        canon.parent().is_some(),
        "{field_name} must not be a filesystem root directory: {}",
        strip_win_verbatim(&canon)
    );
    Ok(canon)
}

/// LLM が誤って `memory:foo.md` や `output:bar.md` のスキーム付きでツールに渡した場合に安全に除去する（Windows ドライブ文字 `D:\...` は維持）
fn strip_zone_scheme(zone: ZoneKind, raw: &str) -> &str {
    let t = raw.trim();
    let prefixes: &[&str] = match zone {
        ZoneKind::Memory => &["memory:", "agent-memory:"],
        ZoneKind::Workspace => &["workspace:", "agent-workspace:"],
        ZoneKind::Output => &["output:", "outputs:"],
    };
    for &p in prefixes {
        if t.len() > p.len() && t[..p.len()].eq_ignore_ascii_case(p) {
            return t[p.len()..].trim_start_matches(['/', '\\']);
        }
    }
    t
}

fn redact_url_credentials(line: &str) -> String {
    let Some(scheme_pos) = line.find("://") else {
        return line.to_string();
    };
    let after_scheme = &line[(scheme_pos + 3)..];
    let authority_end = after_scheme.find('/').unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    let Some(at_pos) = authority.find('@') else {
        return line.to_string();
    };
    let mut out = String::with_capacity(line.len());
    out.push_str(&line[..(scheme_pos + 3)]);
    out.push_str("***REDACTED***@");
    out.push_str(&after_scheme[(at_pos + 1)..]);
    out
}

fn push_unique_rule(list: &mut Vec<(String, Vec<String>)>, label: &str, toks: Vec<String>) {
    if !list
        .iter()
        .any(|(_, existing)| tokens_eq_ci(existing, &toks))
    {
        list.push((label.to_string(), toks));
    }
}

fn matches_builtin_ceiling(rule_tokens: &[String], ceiling: &[&[&str]]) -> bool {
    if rule_tokens.is_empty() {
        return false;
    }
    let prog = normalize_prog_name(&rule_tokens[0]);
    for allowed in ceiling {
        if rule_tokens.len() < allowed.len() || normalize_prog_name(allowed[0]) != prog {
            continue;
        }
        if allowed[1..]
            .iter()
            .zip(&rule_tokens[1..])
            .all(|(a, r)| a.eq_ignore_ascii_case(r))
        {
            return true;
        }
    }
    false
}

fn match_rule_list(
    prog_norm: &str,
    cmd_tokens: &[String],
    rules: &[(String, Vec<String>)],
) -> Option<String> {
    for (label, rule_toks) in rules {
        if cmd_tokens.len() < rule_toks.len() || normalize_prog_name(&rule_toks[0]) != prog_norm {
            continue;
        }
        if rule_toks[1..]
            .iter()
            .zip(&cmd_tokens[1..])
            .all(|(r, t)| r.eq_ignore_ascii_case(t))
        {
            return Some(label.clone());
        }
    }
    None
}

fn strip_win_verbatim(p: &Path) -> String {
    let raw = p.display().to_string();
    raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_string()
}

fn path_starts_with_ci(path: &Path, base: &Path) -> bool {
    if path.starts_with(base) {
        return true;
    }
    if cfg!(windows) {
        let p_str = strip_win_verbatim(path)
            .replace('/', "\\")
            .to_ascii_lowercase();
        let mut b_str = strip_win_verbatim(base)
            .replace('/', "\\")
            .to_ascii_lowercase();
        if p_str == b_str {
            return true;
        }
        if !b_str.ends_with('\\') {
            b_str.push('\\');
        }
        return p_str.starts_with(&b_str);
    }
    false
}

fn normalize_under_base(base: &Path, rel_or_abs: &str) -> Result<PathBuf> {
    let raw_path = Path::new(rel_or_abs);
    let mut normalized = if raw_path.is_absolute() || raw_path.has_root() {
        PathBuf::new()
    } else {
        base.to_path_buf()
    };

    for comp in raw_path.components() {
        match comp {
            Component::Prefix(p) => normalized.push(p.as_os_str()),
            Component::RootDir => normalized.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    bail!("invalid path traversal: {rel_or_abs}");
                }
            }
            Component::Normal(part) => normalized.push(part),
        }
    }
    Ok(normalized)
}

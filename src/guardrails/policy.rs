use crate::config::GuardrailsConfig;
use crate::storage::hash::{sha256_hex, short_hash};
use anyhow::{bail, ensure, Context, Result};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};
use tracing::warn;

/// 防御第2層（バイナリ内蔵・不変）: 第1段階（人手不要の自動実行）として許可し得る上限マスターホワイトリスト。
/// 万が一 `config.toml` が書き換えられても、ここに存在しないコマンドは絶対に自動実行へ昇格できない。
const BUILTIN_AUTO_WHITELIST: &[&[&str]] = &[
    &["cargo", "check"],
    &["cargo", "test"],
    &["cargo", "build"],
    &["cargo", "run"],
    &["cargo", "clippy"],
    &["cargo", "fmt"],
    &["cargo", "bench"],
    &["cargo", "doc"],
    &["cargo", "--version"],
    &["rustc", "--version"],
    &["git", "status"],
    &["git", "diff"],
    &["git", "log"],
    &["git", "branch"],
];

/// 防御第2層（バイナリ内蔵・不変）: 第2段階（人の `[y/N]` 承認付き実行）として許可し得る上限マスターホワイトリスト。
/// 第1・第2のいずれにも含まれないコマンドはすべて第3段階（即時ブロック）となる。
const BUILTIN_PROMPT_WHITELIST: &[&[&str]] = &[
    &["cargo", "add"],
    &["cargo", "remove"],
    &["cargo", "update"],
    &["cargo", "clean"],
    &["cargo", "new"],
    &["cargo", "init"],
    &["cargo", "tree"],
    &["rustc"],
    &["rustfmt"],
    &["git", "add"],
    &["git", "commit"],
    &["git", "switch"],
    &["git", "checkout"],
    &["git", "restore"],
    &["git", "stash"],
    &["mkdir"],
    &["dir"],
    &["ls"],
    &["type"],
    &["cat"],
];

/// 防御第2層（バイナリ内蔵・不変）: `config.toml` の `denied_commands` が消去されても常時ブロックする危険パターン。
const BUILTIN_HARD_DENY_PATTERNS: &[&str] = &[
    "rm -rf",
    "mkfs",
    "dd ",
    "shutdown",
    "reboot",
    "rmdir /s",
    "rd /s",
    "del /s",
    "del /f",
    "del /q",
    "erase ",
    "format ",
    "diskpart",
    "cipher /w",
    "reg delete",
    "reg add",
    "sc delete",
    "sc stop",
    "bcdedit",
    "vssadmin",
    "takeown",
    "icacls",
    "net user",
    "net localgroup",
    "invoke-expression",
    "iex ",
    "encodedcommand",
    "-enc ",
];

/// 防御第1層（バイナリ内蔵・不変）: エージェント中枢ディレクトリ配下で書き込みを無条件拒否する項目。
const IMMUTABLE_AGENT_CORE_ITEMS: &[&str] = &[
    "Cargo.toml",
    "Cargo.lock",
    "config.toml",
    "config.toml.example",
    "src",
    "prompts",
    "target",
    "data",
    "old_update",
    ".git",
    ".cargo",
];

/// 防御第1層（バイナリ内蔵・不変）: ワークスペース全域で書き込みを無条件拒否する実行形式・スクリプト拡張子。
const IMMUTABLE_BLOCKED_EXTENSIONS: &[&str] = &[
    "ps1", "psm1", "psd1", "sh", "bash", "bat", "cmd", "vbs", "wsf", "exe", "dll", "msi", "scr",
    "com",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteDecision {
    /// 第1段階: 安全なワーキングエリア内編集（人手不要で自動承認）
    AutoApproved,
    /// 第2段階: 保護対象ファイルやビルドスクリプト等（人の `[y/N]` 承認が必要）
    NeedsApproval(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandDecision {
    /// 第1段階: 自動実行ホワイトリスト一致＋領域内パス限定（人手不要で自動実行）
    AutoApproved { matched_rules: Vec<String> },
    /// 第2段階: 手動承認ホワイトリスト一致＋領域内パス限定（`[y/N]` 確認後に実行）
    NeedsApproval {
        reason: String,
        matched_rules: Vec<String>,
    },
    /// 第3段階: ホワイトリスト外・危険コマンド・メタ文字・領域外アクセス・改ざん検知（即時ブロック）
    Denied(String),
}

#[derive(Debug, Clone)]
pub struct PolicySummary {
    pub workspace_root: String,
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
    #[allow(dead_code)]
    pub fn new(workspace_dir: impl AsRef<Path>, cfg: &GuardrailsConfig) -> Result<Self> {
        Self::with_agent_home(workspace_dir, None, None, cfg)
    }

    pub fn with_agent_home(
        workspace_dir: impl AsRef<Path>,
        agent_home_dir: Option<&Path>,
        config_file_path: Option<&Path>,
        cfg: &GuardrailsConfig,
    ) -> Result<Self> {
        let root = std::fs::canonicalize(workspace_dir.as_ref()).with_context(|| {
            format!(
                "failed to canonicalize workspace_dir: {}",
                workspace_dir.as_ref().display()
            )
        })?;
        ensure!(
            root.parent().is_some(),
            "workspace_dir must not be a filesystem root directory: {}",
            strip_win_verbatim(&root)
        );

        // 防御第1層: 起動時の config.toml を SHA-256 で封印記録（実行中の書き換え検知用）
        let config_seal = if let Some(cfg_path) = config_file_path {
            let canon_cfg = std::fs::canonicalize(cfg_path)
                .with_context(|| format!("failed to canonicalize config file: {}", cfg_path.display()))?;
            let bytes = std::fs::read(&canon_cfg)
                .with_context(|| format!("failed to read config file for sealing: {}", canon_cfg.display()))?;
            Some((canon_cfg, sha256_hex(&bytes)))
        } else {
            None
        };

        // 防御第2層: config.toml のリストとバイナリ内蔵マスターホワイトリストの積集合（AND条件）を構築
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
                warn!(
                    "guardrails.allowed_commands entry `{trimmed}` exceeds compiled Tier-1 ceiling; demoted to Tier-2 [y/N] approval"
                );
                rejected_config_commands.push(format!("{trimmed} (demoted Tier-1 -> Tier-2)"));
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

            // Tier-2 設定には BUILTIN_PROMPT_WHITELIST に加え、ユーザーが Tier-1 から手動確認へ降格させたコマンドも許容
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

        // 防御第1層: エージェント中枢・設定ファイルへの不変書き込みロック
        let mut immutable_denied_roots: Vec<(PathBuf, String)> = Vec::new();
        if let Some((sealed_cfg, _)) = &config_seal {
            immutable_denied_roots.push((
                sealed_cfg.clone(),
                "active config.toml (immutable Layer-1 lock)".to_string(),
            ));
        }
        if let Some(home_raw) = agent_home_dir {
            if let Ok(home_canon) = std::fs::canonicalize(home_raw) {
                for item in IMMUTABLE_AGENT_CORE_ITEMS {
                    let locked_path = home_canon.join(item);
                    if !immutable_denied_roots.iter().any(|(p, _)| p == &locked_path) {
                        immutable_denied_roots.push((
                            locked_path,
                            format!("agent core `{item}` (immutable Layer-1 lock)"),
                        ));
                    }
                }
            }
        }

        let mut denied_write_roots = Vec::new();
        for rel in &cfg.denied_paths {
            let trimmed = rel.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(p) = normalize_under_base(&root, trimmed) {
                denied_write_roots.push(p);
            }
        }

        let mut protected_write_roots: Vec<(PathBuf, String)> = Vec::new();
        for rel in &cfg.protected_paths {
            let trimmed = rel.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Ok(p) = normalize_under_base(&root, trimmed) {
                protected_write_roots.push((p, format!("protected_paths (`{trimmed}`)")));
            }
        }

        Ok(Self {
            workspace_root: root,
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

    /// 起動時に封印した `config.toml` の SHA-256 ハッシュが現在も一致しているか検証する（実行中改ざん検知）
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

    /// 既存ファイル/ディレクトリのパスをワークスペース内に解決する
    pub fn resolve_existing_path(&self, rel_or_abs: &str) -> Result<PathBuf> {
        self.verify_config_seal()?;
        let candidate = self.workspace_root.join(rel_or_abs);
        let canonical = std::fs::canonicalize(&candidate)
            .with_context(|| format!("path not found or inaccessible: {rel_or_abs}"))?;
        self.ensure_inside_workspace(&canonical)?;
        Ok(canonical)
    }

    /// 新規作成・上書き用の書き込み先パスを検証・解決する。
    /// ワークスペース外および防御第1層（`config.toml`, `src/`, `.cargo/`, `.git/`, `.env*`, スクリプト等）は第3段階として即拒否する。
    pub fn resolve_writable_path(&self, rel_or_abs: &str) -> Result<PathBuf> {
        self.verify_config_seal()?;
        let resolved = self.resolve_candidate_inside_workspace(&self.workspace_root, rel_or_abs)?;
        if resolved == self.workspace_root {
            bail!("[TIER-3 BLOCKED] target path must include a file name: {rel_or_abs}");
        }

        // ワークスペース内のどの階層であっても `.git` / `.cargo` ディレクトリ配下への書き込みを完全遮断
        if let Ok(rel_inside) = resolved.strip_prefix(&self.workspace_root) {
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
                bail!(
                    "[TIER-3 BLOCKED] write to {label} is prohibited: {rel_or_abs}"
                );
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

    /// 書き込み先パスと内容を3段階評価し、第3段階は `Err`（即時ブロック）、第1・第2段階は `WriteDecision` を返す
    pub fn evaluate_write(&self, rel_or_abs: &str, content: &str) -> Result<(PathBuf, WriteDecision)> {
        let resolved = self.resolve_writable_path(rel_or_abs)?;

        for (prot_root, label) in &self.protected_write_roots {
            if resolved == *prot_root || path_starts_with_ci(&resolved, prot_root) {
                return Ok((
                    resolved,
                    WriteDecision::NeedsApproval(format!("target matches {label}")),
                ));
            }
        }

        let fname_low = resolved
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("")
            .to_ascii_lowercase();

        // Cargo ビルド時に自動実行されるカスタムビルドスクリプト (`build.rs`) や `proc-macro` は第2段階（手動承認）へ
        if fname_low == "build.rs" {
            return Ok((
                resolved,
                WriteDecision::NeedsApproval(
                    "Cargo build script (`build.rs`) executes host code during compilation"
                        .to_string(),
                ),
            ));
        }

        if fname_low == "cargo.toml" {
            let low_body = content.to_ascii_lowercase();
            if low_body.contains("proc-macro")
                || low_body.lines().any(|l| {
                    let t = l.trim();
                    t.starts_with("build ") || t.starts_with("build=")
                })
            {
                return Ok((
                    resolved,
                    WriteDecision::NeedsApproval(
                        "subproject Cargo.toml defines custom `build` script or `proc-macro`"
                            .to_string(),
                    ),
                ));
            }
        }

        if fname_low.ends_with(".rs")
            && (content.contains("process::Command")
                || content.contains("\"../")
                || content.contains("\"..\\"))
        {
            return Ok((
                resolved,
                WriteDecision::NeedsApproval(
                    "Rust source contains child-process execution (`process::Command`) or parent path literal (`../`)"
                        .to_string(),
                ),
            ));
        }

        Ok((resolved, WriteDecision::AutoApproved))
    }

    fn resolve_candidate_inside_workspace(&self, base: &Path, rel_or_abs: &str) -> Result<PathBuf> {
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
        self.ensure_inside_workspace(&canonical_base)?;

        let mut resolved = canonical_base;
        for part in missing_tail.into_iter().rev() {
            resolved.push(part);
        }
        self.ensure_inside_workspace(&resolved)?;
        Ok(resolved)
    }

    fn ensure_inside_workspace(&self, path: &Path) -> Result<()> {
        if !path_starts_with_ci(path, &self.workspace_root) {
            bail!(
                "[TIER-3 BLOCKED] access denied outside workspace ({}): {}",
                self.workspace_root_display(),
                strip_win_verbatim(path)
            );
        }
        Ok(())
    }

    /// バイナリ内蔵ハードコード禁止リスト ＋ `config.toml` 禁止リストの境界一致検査
    pub fn check_command(&self, cmd: &str) -> Result<()> {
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

    /// 完全ホワイトリスト制＋2重防止措置に基づく3段階コマンド判定:
    /// - Tier 1 (`AutoApproved`): 自動実行ホワイトリスト一致 ＋ 領域内パス限定
    /// - Tier 2 (`NeedsApproval`): 手動承認ホワイトリスト一致 ＋ 領域内パス限定（`[y/N]` 確認）
    /// - Tier 3 (`Denied`): ホワイトリスト外すべて・危険コマンド・演算子・領域外パス・改ざん検知（即ブロック）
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

        // パイプ `|`、リダイレクト `>` / `<`、セミコロン `;`、変数展開 `%` / `$` 等はすべて第3段階（即ブロック）
        let segments = match split_safe_and_chain(trimmed) {
            Ok(segs) => segs,
            Err(reason) => return CommandDecision::Denied(reason),
        };

        let mut virtual_cwd = self.workspace_root.clone();
        let mut matched_rules = Vec::new();
        let mut requires_manual_prompt = false;
        let mut prompt_reasons = Vec::new();

        for seg in segments {
            let Some(tokens) = split_shell_tokens(&seg) else {
                return CommandDecision::Denied("unclosed quote in command".to_string());
            };
            if tokens.is_empty() {
                return CommandDecision::Denied("empty command segment".to_string());
            }

            let prog_norm = normalize_prog_name(&tokens[0]);

            // `cd <subdir>` / `cd /d <subdir>`: 移動先がワークスペース内であれば許容し、外に出る場合は即ブロック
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

                match self.resolve_candidate_inside_workspace(&virtual_cwd, dir_arg) {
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

            // 引数内の危険フラグ（任意プログラム実行に繋がる `--config` 等）や領域外パスを検査（違反は即ブロック）
            if let Err(deny_reason) =
                self.validate_segment_arguments(&prog_norm, &tokens[1..], &virtual_cwd)
            {
                return CommandDecision::Denied(deny_reason);
            }

            // 第1段階（自動実行ホワイトリスト）→ 第2段階（手動承認ホワイトリスト）→ 第3段階（ホワイトリスト外＝即ブロック）
            if let Some(rule_label) =
                match_rule_list(&prog_norm, &tokens, &self.effective_auto_whitelist)
            {
                matched_rules.push(rule_label);
            } else if let Some(rule_label) =
                match_rule_list(&prog_norm, &tokens, &self.effective_prompt_whitelist)
            {
                requires_manual_prompt = true;
                prompt_reasons.push(format!("Tier-2 manual-confirm rule `{rule_label}`"));
                matched_rules.push(rule_label);
            } else {
                return CommandDecision::Denied(format!(
                    "command `{seg}` is not in the command whitelist (default-deny)"
                ));
            }
        }

        if requires_manual_prompt {
            CommandDecision::NeedsApproval {
                reason: prompt_reasons.join("; "),
                matched_rules,
            }
        } else {
            CommandDecision::AutoApproved { matched_rules }
        }
    }

    fn validate_segment_arguments(
        &self,
        prog_norm: &str,
        args: &[String],
        virtual_cwd: &Path,
    ) -> std::result::Result<(), String> {
        for arg in args {
            let low = arg.to_ascii_lowercase();

            // 外部バイナリ実行に悪用可能なフラグをバイナリレベルで遮断
            if prog_norm == "cargo" && (low == "--config" || low.starts_with("--config=")) {
                return Err(
                    "cargo `--config` override is prohibited by whitelist policy".to_string(),
                );
            }
            if prog_norm == "git"
                && (low == "-c"
                    || low == "--ext-diff"
                    || low.starts_with("--config-env")
                    || low.starts_with("--exec-path")
                    || low.starts_with("--upload-pack")
                    || low.starts_with("--receive-pack"))
            {
                return Err(format!(
                    "git flag `{arg}` is prohibited by whitelist policy"
                ));
            }
            if prog_norm == "rustc" && (low == "--out-dir" || low == "-o") {
                // `-o` 等の直後引数は下のパス検査でも検証されるが、念のため後続引数もパス検査対象になる
            }

            let candidate_val = if arg.starts_with('-') {
                match arg.split_once('=') {
                    Some((_, val)) => val,
                    None => continue,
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
        if v == "~" || v.starts_with("~/") || v.starts_with("~\\") {
            return Err(format!(
                "home directory path `{v}` is outside workspace ({})",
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
            let rest = &v[1..];
            if v.len() > 3 || rest.contains('/') || rest.contains('\\') || rest.contains('.') {
                if self
                    .resolve_candidate_inside_workspace(virtual_cwd, v)
                    .is_err()
                {
                    return Err(format!(
                        "rooted path `{v}` resolves outside workspace ({})",
                        self.workspace_root_display()
                    ));
                }
            }
            return Ok(());
        }

        let looks_like_path =
            has_win_drive || v.contains("..") || v.contains('/') || v.contains('\\');
        if !looks_like_path {
            return Ok(());
        }

        if self
            .resolve_candidate_inside_workspace(virtual_cwd, v)
            .is_err()
        {
            return Err(format!(
                "argument path `{v}` resolves outside workspace ({})",
                self.workspace_root_display()
            ));
        }

        Ok(())
    }

    pub fn mask_secrets(&self, text: &str) -> String {
        let mut out = text.to_string();
        for pat in &self.mask_env_patterns {
            if pat.is_empty() {
                continue;
            }
            for line in text.lines() {
                if line.contains(pat) {
                    if let Some((k, _)) = line.split_once('=') {
                        let masked = format!("{k}=***REDACTED***");
                        out = out.replace(line, &masked);
                    }
                }
            }
        }
        out
    }

    pub fn workspace_root(&self) -> &Path {
        &self.workspace_root
    }

    pub fn workspace_root_display(&self) -> String {
        strip_win_verbatim(&self.workspace_root)
    }
}

fn push_unique_rule(
    list: &mut Vec<(String, Vec<String>)>,
    label: &str,
    toks: Vec<String>,
) {
    if !list.iter().any(|(_, existing)| tokens_eq_ci(existing, &toks)) {
        list.push((label.to_string(), toks));
    }
}

fn tokens_eq_ci(a: &[String], b: &[String]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    normalize_prog_name(&a[0]) == normalize_prog_name(&b[0])
        && a[1..]
            .iter()
            .zip(&b[1..])
            .all(|(x, y)| x.eq_ignore_ascii_case(y))
}

fn matches_builtin_ceiling(rule_tokens: &[String], ceiling: &[&[&str]]) -> bool {
    if rule_tokens.is_empty() {
        return false;
    }
    let prog = normalize_prog_name(&rule_tokens[0]);
    for allowed in ceiling {
        if rule_tokens.len() < allowed.len() {
            continue;
        }
        if normalize_prog_name(allowed[0]) != prog {
            continue;
        }
        let rest_ok = allowed[1..]
            .iter()
            .zip(&rule_tokens[1..])
            .all(|(a, r)| a.eq_ignore_ascii_case(r));
        if rest_ok {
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
        if cmd_tokens.len() < rule_toks.len() {
            continue;
        }
        if normalize_prog_name(&rule_toks[0]) != prog_norm {
            continue;
        }
        let rest_ok = rule_toks[1..]
            .iter()
            .zip(&cmd_tokens[1..])
            .all(|(r, t)| r.eq_ignore_ascii_case(t));
        if rest_ok {
            return Some(label.clone());
        }
    }
    None
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn matches_deny_pattern(normalized_cmd: &str, raw_pattern: &str) -> bool {
    let p = raw_pattern.trim().to_ascii_lowercase();
    if p.is_empty() {
        return false;
    }
    let require_trailing_sep = raw_pattern.ends_with(' ');
    let cmd_bytes = normalized_cmd.as_bytes();
    let mut start = 0usize;

    while let Some(rel_idx) = normalized_cmd[start..].find(&p) {
        let idx = start + rel_idx;
        let prev_ok = idx == 0 || !is_ident_byte(cmd_bytes[idx - 1]);
        let end_idx = idx + p.len();
        let next_ok = if require_trailing_sep {
            end_idx < cmd_bytes.len() && !is_ident_byte(cmd_bytes[end_idx])
        } else {
            true
        };
        if prev_ok && next_ok {
            return true;
        }
        start = idx + 1;
        if start >= normalized_cmd.len() {
            break;
        }
    }
    false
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
        let p_str = strip_win_verbatim(path).replace('/', "\\").to_ascii_lowercase();
        let mut b_str = strip_win_verbatim(base).replace('/', "\\").to_ascii_lowercase();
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

fn normalize_prog_name(token: &str) -> String {
    let lower = token.trim().to_ascii_lowercase();
    lower.strip_suffix(".exe").unwrap_or(&lower).to_string()
}

/// 危険なシェル演算子・リダイレクト・環境変数展開を即拒否しつつ、`&&` のみ安全に分割する
fn split_safe_and_chain(cmd: &str) -> std::result::Result<Vec<String>, String> {
    if cmd.contains('\n') || cmd.contains('\r') {
        return Err("multi-line shell commands are prohibited by whitelist policy".to_string());
    }

    let chars: Vec<char> = cmd.chars().collect();
    let n = chars.len();
    let mut segments = Vec::new();
    let mut cur = String::new();
    let mut in_dq = false;
    let mut in_sq = false;
    let mut i = 0usize;

    while i < n {
        let ch = chars[i];
        let nxt = if i + 1 < n { chars[i + 1] } else { '\0' };

        if in_dq {
            if ch == '\\' && nxt == '"' {
                cur.push(ch);
                cur.push(nxt);
                i += 2;
                continue;
            }
            if ch == '"' {
                in_dq = false;
            }
            if matches!(ch, '`' | '$' | '%') {
                return Err(format!(
                    "shell expansion character `{ch}` is prohibited by whitelist policy"
                ));
            }
            cur.push(ch);
            i += 1;
            continue;
        }

        if in_sq {
            if ch == '\'' {
                in_sq = false;
            }
            if matches!(ch, '%' | '`' | '$') {
                return Err(format!(
                    "shell expansion character `{ch}` is prohibited by whitelist policy"
                ));
            }
            if matches!(ch, '&' | '|' | '>' | '<' | ';' | '^') {
                return Err(format!(
                    "shell operator `{ch}` inside single quotes is prohibited on Windows"
                ));
            }
            cur.push(ch);
            i += 1;
            continue;
        }

        match ch {
            '"' => {
                in_dq = true;
                cur.push(ch);
                i += 1;
            }
            '\'' => {
                in_sq = true;
                cur.push(ch);
                i += 1;
            }
            '&' if nxt == '&' => {
                let seg = cur.trim();
                if seg.is_empty() {
                    return Err("empty command segment around `&&`".to_string());
                }
                segments.push(seg.to_string());
                cur.clear();
                i += 2;
            }
            ';' | '|' | '&' | '>' | '<' | '`' | '$' | '%' | '^' => {
                return Err(format!(
                    "shell operator/redirection `{ch}` is prohibited by whitelist policy"
                ));
            }
            _ => {
                cur.push(ch);
                i += 1;
            }
        }
    }

    if in_dq || in_sq {
        return Err("unclosed quote in command".to_string());
    }

    let tail = cur.trim();
    if tail.is_empty() {
        return Err("empty trailing command".to_string());
    }
    segments.push(tail.to_string());
    Ok(segments)
}

fn split_shell_tokens(segment: &str) -> Option<Vec<String>> {
    let chars: Vec<char> = segment.chars().collect();
    let n = chars.len();
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut in_dq = false;
    let mut in_sq = false;
    let mut i = 0usize;

    while i < n {
        let ch = chars[i];
        let nxt = if i + 1 < n { chars[i + 1] } else { '\0' };

        if in_dq {
            if ch == '\\' && nxt == '"' {
                cur.push('"');
                i += 2;
            } else if ch == '"' {
                in_dq = false;
                i += 1;
            } else {
                cur.push(ch);
                i += 1;
            }
        } else if in_sq {
            if ch == '\'' {
                in_sq = false;
                i += 1;
            } else {
                cur.push(ch);
                i += 1;
            }
        } else if ch.is_whitespace() {
            if !cur.is_empty() {
                tokens.push(std::mem::take(&mut cur));
            }
            i += 1;
        } else if ch == '"' {
            in_dq = true;
            i += 1;
        } else if ch == '\'' {
            in_sq = true;
            i += 1;
        } else {
            cur.push(ch);
            i += 1;
        }
    }

    if in_dq || in_sq {
        return None;
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    Some(tokens)
}

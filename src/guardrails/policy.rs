use crate::config::GuardrailsConfig;
use anyhow::{bail, Context, Result};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriteDecision {
    AutoApproved,
    NeedsApproval(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommandDecision {
    Denied(String),
    AutoApproved {
        matched_rules: Vec<String>,
    },
    NeedsApproval {
        reason: String,
        outside_workspace: bool,
    },
}

#[derive(Debug, Clone)]
pub struct PolicyEngine {
    workspace_root: PathBuf,
    denied_commands: Vec<String>,
    allowed_command_tokens: Vec<(String, Vec<String>)>,
    denied_write_roots: Vec<PathBuf>,
    protected_write_roots: Vec<(PathBuf, String)>,
    mask_env_patterns: Vec<String>,
}

impl PolicyEngine {
    #[allow(dead_code)]
    pub fn new(workspace_dir: impl AsRef<Path>, cfg: &GuardrailsConfig) -> Result<Self> {
        Self::with_agent_home(workspace_dir, None, cfg)
    }

    pub fn with_agent_home(
        workspace_dir: impl AsRef<Path>,
        agent_home_dir: Option<&Path>,
        cfg: &GuardrailsConfig,
    ) -> Result<Self> {
        let root = std::fs::canonicalize(workspace_dir.as_ref()).with_context(|| {
            format!(
                "failed to canonicalize workspace_dir: {}",
                workspace_dir.as_ref().display()
            )
        })?;

        let mut allowed_command_tokens = Vec::new();
        for rule in &cfg.allowed_commands {
            let trimmed = rule.trim();
            if trimmed.is_empty() {
                continue;
            }
            if let Some(toks) = split_shell_tokens(trimmed) {
                if !toks.is_empty() {
                    allowed_command_tokens.push((trimmed.to_string(), toks));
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

        if cfg.protect_agent_core {
            if let Some(home_raw) = agent_home_dir {
                if let Ok(home_canon) = std::fs::canonicalize(home_raw) {
                    if home_canon.starts_with(&root) {
                        for core_rel in [
                            "Cargo.toml",
                            "Cargo.lock",
                            "config.toml",
                            "config.toml.example",
                            "src",
                            "prompts",
                        ] {
                            let core_path = home_canon.join(core_rel);
                            if !protected_write_roots.iter().any(|(p, _)| p == &core_path) {
                                protected_write_roots.push((
                                    core_path,
                                    format!("agent core file/dir (`{core_rel}`)"),
                                ));
                            }
                        }
                    }
                }
            }
        }

        Ok(Self {
            workspace_root: root,
            denied_commands: cfg.denied_commands.clone(),
            allowed_command_tokens,
            denied_write_roots,
            protected_write_roots,
            mask_env_patterns: cfg.mask_env_patterns.clone(),
        })
    }

    /// 既存ファイル/ディレクトリのパスをワークスペース内に解決する
    pub fn resolve_existing_path(&self, rel_or_abs: &str) -> Result<PathBuf> {
        let candidate = self.workspace_root.join(rel_or_abs);
        let canonical = std::fs::canonicalize(&candidate)
            .with_context(|| format!("path not found or inaccessible: {rel_or_abs}"))?;
        self.ensure_inside_workspace(&canonical)?;
        Ok(canonical)
    }

    /// 新規作成（未作成のサブディレクトリを含む）の書き込み先パスをワークスペース内に安全に解決する。
    /// ワークスペース外および `denied_paths`（`.git`, `.env`, `data` 等）への書き込みは拒否する。
    pub fn resolve_writable_path(&self, rel_or_abs: &str) -> Result<PathBuf> {
        let resolved = self.resolve_candidate_inside_workspace(&self.workspace_root, rel_or_abs)?;
        if resolved == self.workspace_root {
            bail!("target path must include a file name: {rel_or_abs}");
        }
        let fname = resolved
            .file_name()
            .and_then(|n| n.to_str())
            .context("target path must include a file name")?;

        let fname_low = fname.to_ascii_lowercase();
        if fname_low == ".env"
            || fname_low.starts_with(".env.")
            || fname_low.ends_with(".local.toml")
        {
            bail!("write blocked by policy (secret/local override file): {rel_or_abs}");
        }

        for denied in &self.denied_write_roots {
            if resolved == *denied || resolved.starts_with(denied) {
                bail!(
                    "write blocked by policy (denied path `{}`): {rel_or_abs}",
                    strip_win_verbatim(denied)
                );
            }
        }

        Ok(resolved)
    }

    /// 書き込み先パスを解決し、自動承認可能か・人の `[y/N]` 承認が必要かを判定する
    pub fn evaluate_write_path(&self, rel_or_abs: &str) -> Result<(PathBuf, WriteDecision)> {
        let resolved = self.resolve_writable_path(rel_or_abs)?;
        for (prot_root, label) in &self.protected_write_roots {
            if resolved == *prot_root || resolved.starts_with(prot_root) {
                return Ok((
                    resolved,
                    WriteDecision::NeedsApproval(format!(
                        "target matches {label}"
                    )),
                ));
            }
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
                "access denied outside workspace ({}): {}",
                self.workspace_root_display(),
                strip_win_verbatim(path)
            );
        }
        Ok(())
    }

    pub fn check_command(&self, cmd: &str) -> Result<()> {
        let normalized = cmd.trim().to_lowercase();
        for pattern in &self.denied_commands {
            let p = pattern.trim().to_lowercase();
            if !p.is_empty() && normalized.contains(&p) {
                bail!("command blocked by policy (matched `{pattern}`)");
            }
        }
        Ok(())
    }

    /// シェルコマンドを検査し、`Denied`（即時拒否）・`AutoApproved`（自動実行）・`NeedsApproval`（要確認）に分類する
    pub fn evaluate_command(&self, cmd: &str) -> CommandDecision {
        let trimmed = cmd.trim();
        if trimmed.is_empty() {
            return CommandDecision::Denied("command must not be empty".to_string());
        }

        if let Err(e) = self.check_command(trimmed) {
            return CommandDecision::Denied(e.to_string());
        }

        let segments = match split_safe_and_chain(trimmed) {
            Ok(segs) => segs,
            Err(reason) => {
                return CommandDecision::NeedsApproval {
                    reason,
                    outside_workspace: false,
                };
            }
        };

        let mut virtual_cwd = self.workspace_root.clone();
        let mut matched_rules = Vec::new();

        for seg in segments {
            let Some(tokens) = split_shell_tokens(&seg) else {
                return CommandDecision::NeedsApproval {
                    reason: "unclosed quote in command".to_string(),
                    outside_workspace: false,
                };
            };
            if tokens.is_empty() {
                return CommandDecision::NeedsApproval {
                    reason: "empty command segment".to_string(),
                    outside_workspace: false,
                };
            }

            let prog_norm = normalize_prog_name(&tokens[0]);

            // `cd <subdir>` / `cd /d <subdir>`: 移動先がワークスペース内であれば安全に仮想カレントディレクトリを更新
            if prog_norm == "cd" {
                let target_arg = if tokens.len() == 2 {
                    Some(tokens[1].as_str())
                } else if tokens.len() == 3 && tokens[1].eq_ignore_ascii_case("/d") {
                    Some(tokens[2].as_str())
                } else {
                    None
                };

                let Some(dir_arg) = target_arg else {
                    return CommandDecision::NeedsApproval {
                        reason: format!("`cd` usage `{seg}` requires manual approval"),
                        outside_workspace: true,
                    };
                };

                if dir_arg == "~" || dir_arg.starts_with("~/") || dir_arg.starts_with("~\\") {
                    return CommandDecision::NeedsApproval {
                        reason: format!("`cd {dir_arg}` leaves workspace"),
                        outside_workspace: true,
                    };
                }

                match self.resolve_candidate_inside_workspace(&virtual_cwd, dir_arg) {
                    Ok(next_cwd) => {
                        virtual_cwd = next_cwd;
                        matched_rules.push("cd (inside workspace)".to_string());
                        continue;
                    }
                    Err(_) => {
                        return CommandDecision::NeedsApproval {
                            reason: format!(
                                "`cd {dir_arg}` escapes workspace ({})",
                                self.workspace_root_display()
                            ),
                            outside_workspace: true,
                        };
                    }
                }
            }

            // 引数にワークスペース外を指すパスや危険フラグが含まれていないか先に検証
            if let Err((outside_ws, reason)) =
                self.validate_segment_arguments(&prog_norm, &tokens[1..], &virtual_cwd)
            {
                return CommandDecision::NeedsApproval {
                    reason,
                    outside_workspace: outside_ws,
                };
            }

            // `allowed_commands` とのトークン単位プレフィックス照合
            let matched = self.match_allowed_rule(&prog_norm, &tokens);
            match matched {
                Some(rule_label) => matched_rules.push(rule_label),
                None => {
                    return CommandDecision::NeedsApproval {
                        reason: format!("command `{seg}` is not in guardrails.allowed_commands"),
                        outside_workspace: false,
                    };
                }
            }
        }

        CommandDecision::AutoApproved { matched_rules }
    }

    fn match_allowed_rule(&self, prog_norm: &str, tokens: &[String]) -> Option<String> {
        for (label, rule_toks) in &self.allowed_command_tokens {
            if tokens.len() < rule_toks.len() {
                continue;
            }
            if normalize_prog_name(&rule_toks[0]) != prog_norm {
                continue;
            }
            let rest_matches = rule_toks[1..]
                .iter()
                .zip(&tokens[1..])
                .all(|(r, t)| r.eq_ignore_ascii_case(t));
            if rest_matches {
                return Some(label.clone());
            }
        }
        None
    }

    fn validate_segment_arguments(
        &self,
        prog_norm: &str,
        args: &[String],
        virtual_cwd: &Path,
    ) -> std::result::Result<(), (bool, String)> {
        for arg in args {
            let low = arg.to_ascii_lowercase();

            if prog_norm == "cargo" && (low == "--config" || low.starts_with("--config=")) {
                return Err((
                    false,
                    "cargo `--config` override requires manual approval".to_string(),
                ));
            }
            if prog_norm == "git"
                && (low == "-c" || low == "--ext-diff" || low.starts_with("--config-env"))
            {
                return Err((
                    false,
                    format!("git flag `{arg}` requires manual approval"),
                ));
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
    ) -> std::result::Result<(), (bool, String)> {
        let v = raw_val.trim();
        if v.is_empty() {
            return Ok(());
        }
        if v == "~" || v.starts_with("~/") || v.starts_with("~\\") {
            return Err((
                true,
                format!("home directory path `{v}` is outside workspace"),
            ));
        }
        if v.starts_with("\\\\") {
            return Err((true, format!("UNC path `{v}` is outside workspace")));
        }
        if v.contains("://") {
            return Err((
                false,
                format!("network URL argument `{v}` requires manual approval"),
            ));
        }

        let bytes = v.as_bytes();
        let has_win_drive = bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':';
        let starts_slash = v.starts_with('/') || v.starts_with('\\');

        if starts_slash && !has_win_drive {
            // Windows の短いスイッチ (`/q` 等) ではなくパス形式 (`/etc/passwd`, `\Windows\...`) の場合
            let rest = &v[1..];
            if v.len() > 3 || rest.contains('/') || rest.contains('\\') || rest.contains('.') {
                if self
                    .resolve_candidate_inside_workspace(virtual_cwd, v)
                    .is_err()
                {
                    return Err((
                        true,
                        format!(
                            "rooted path `{v}` resolves outside workspace ({})",
                            self.workspace_root_display()
                        ),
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
            return Err((
                true,
                format!(
                    "argument path `{v}` resolves outside workspace ({})",
                    self.workspace_root_display()
                ),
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

/// 危険なシェル演算子・リダイレクト・環境変数展開を拒否しつつ、`&&` のみ安全に分割する
fn split_safe_and_chain(cmd: &str) -> std::result::Result<Vec<String>, String> {
    if cmd.contains('\n') || cmd.contains('\r') {
        return Err("multi-line shell command requires manual approval".to_string());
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
                    "shell expansion character `{ch}` requires manual approval"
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
                    "shell expansion character `{ch}` requires manual approval"
                ));
            }
            if matches!(ch, '&' | '|' | '>' | '<' | ';' | '^') {
                return Err(format!(
                    "shell operator `{ch}` inside single quotes requires manual approval"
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
                    "shell operator/metacharacter `{ch}` requires manual approval"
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

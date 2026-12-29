use crate::config::GuardrailsConfig;
use anyhow::{bail, Context, Result};
use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone)]
pub struct PolicyEngine {
    workspace_root: PathBuf,
    denied_commands: Vec<String>,
    mask_env_patterns: Vec<String>,
}

impl PolicyEngine {
    pub fn new(workspace_dir: impl AsRef<Path>, cfg: &GuardrailsConfig) -> Result<Self> {
        let root = std::fs::canonicalize(workspace_dir.as_ref()).with_context(|| {
            format!(
                "failed to canonicalize workspace_dir: {}",
                workspace_dir.as_ref().display()
            )
        })?;

        Ok(Self {
            workspace_root: root,
            denied_commands: cfg.denied_commands.clone(),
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

    /// 新規作成（未作成のサブディレクトリを含む）の書き込み先パスをワークスペース内に安全に解決する
    pub fn resolve_writable_path(&self, rel_or_abs: &str) -> Result<PathBuf> {
        let trimmed = rel_or_abs.trim();
        if trimmed.is_empty() {
            bail!("target path must not be empty");
        }

        let raw_path = Path::new(trimmed);
        let mut normalized = if raw_path.is_absolute() || raw_path.has_root() {
            PathBuf::new()
        } else {
            self.workspace_root.clone()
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

        if normalized == self.workspace_root {
            bail!("target path must include a file name: {rel_or_abs}");
        }
        let _ = normalized
            .file_name()
            .context("target path must include a file name")?;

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
        if !path.starts_with(&self.workspace_root) {
            bail!(
                "access denied outside workspace ({}): {}",
                self.workspace_root_display(),
                path.display()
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
        let raw = self.workspace_root.display().to_string();
        raw.strip_prefix(r"\\?\").unwrap_or(&raw).to_string()
    }
}

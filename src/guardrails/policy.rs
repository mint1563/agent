use crate::config::GuardrailsConfig;
use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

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

    /// 新規作成を含む書き込み先パスをワークスペース内に解決する
    pub fn resolve_writable_path(&self, rel_or_abs: &str) -> Result<PathBuf> {
        let candidate = self.workspace_root.join(rel_or_abs);
        let parent = candidate
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(&self.workspace_root);

        let canonical_parent = std::fs::canonicalize(parent)
            .with_context(|| format!("parent directory does not exist: {}", parent.display()))?;
        self.ensure_inside_workspace(&canonical_parent)?;

        let file_name = candidate
            .file_name()
            .context("target path must include a file name")?;
        Ok(canonical_parent.join(file_name))
    }

    fn ensure_inside_workspace(&self, path: &Path) -> Result<()> {
        if !path.starts_with(&self.workspace_root) {
            bail!(
                "access denied outside workspace ({}): {}",
                self.workspace_root.display(),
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
            // 簡易マスク: `FOO_TOKEN=xxxx` のような値を隠す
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

    pub fn workspace_root(&self) -> &std::path::Path {
        &self.workspace_root
    }
}

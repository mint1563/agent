use anyhow::{Context, Result};
use serde::Serialize;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Serialize)]
struct AuditRecord<'a> {
    ts_unix_ms: u128,
    step: usize,
    tool: &'a str,
    ok: bool,
    summary: String,
}

pub struct AuditLogger {
    path: PathBuf,
}

impl AuditLogger {
    pub fn new(path: impl AsRef<Path>) -> Result<Self> {
        let p = path.as_ref().to_path_buf();
        if let Some(parent) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
            fs::create_dir_all(parent)
                .with_context(|| format!("failed to create audit log dir: {}", parent.display()))?;
        }
        Ok(Self { path: p })
    }

    pub fn record(&self, step: usize, tool: &str, ok: bool, detail: &str) -> Result<()> {
        let ts_unix_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis();

        let summary: String = detail.chars().take(300).collect();
        let line = serde_json::to_string(&AuditRecord {
            ts_unix_ms,
            step,
            tool,
            ok,
            summary,
        })?;

        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .with_context(|| format!("failed to open audit log: {}", self.path.display()))?;
        writeln!(file, "{line}")?;
        Ok(())
    }
}

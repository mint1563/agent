use crate::guardrails::approval::{confirm_write_decision, ApprovalMode};
use crate::guardrails::policy::PolicyEngine;
use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};

const MAX_READ_BYTES: usize = 64 * 1024;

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

fn default_dir() -> String {
    ".".to_string()
}

pub fn read_file_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": { "type": "string", "description": "Workspace-relative file path" },
            "max_lines": { "type": "integer", "description": "Maximum lines to return", "default": 400 }
        },
        "required": ["path"]
    })
}

pub fn write_file_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "path": { "type": "string", "description": "Workspace-relative file path" },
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

pub fn exec_read_file(policy: &PolicyEngine, args: Value) -> Result<String> {
    let parsed: ReadArgs = serde_json::from_value(args).context("invalid read_file arguments")?;
    let path = policy.resolve_existing_path(&parsed.path)?;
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
    for (i, line) in text.lines().take(parsed.max_lines).enumerate() {
        out.push_str(&format!("{:>4}: {}\n", i + 1, line));
    }
    if truncated_bytes {
        out.push_str("\n[TRUNCATED: exceeded 64KB limit]\n");
    }
    Ok(policy.mask_secrets(&out))
}

pub fn exec_write_file(
    policy: &PolicyEngine,
    approval_mode: ApprovalMode,
    args: Value,
) -> Result<String> {
    let parsed: WriteArgs = serde_json::from_value(args).context("invalid write_file arguments")?;
    let (path, decision) = policy.evaluate_write(&parsed.path, &parsed.content)?;
    confirm_write_decision(approval_mode, &parsed.path, &decision)?;

    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    std::fs::write(&path, parsed.content.as_bytes())
        .with_context(|| format!("failed to write {}", path.display()))?;
    Ok(format!(
        "wrote {} bytes to {}",
        parsed.content.len(),
        parsed.path
    ))
}

pub fn exec_list_dir(policy: &PolicyEngine, args: Value) -> Result<String> {
    let parsed: ListArgs = serde_json::from_value(args).context("invalid list_dir arguments")?;
    let path = policy.resolve_existing_path(&parsed.path)?;
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(&path)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().to_string();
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

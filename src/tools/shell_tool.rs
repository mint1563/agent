use crate::guardrails::approval::{confirm_shell_decision, ApprovalMode};
use crate::guardrails::policy::PolicyEngine;
use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::process::Command;

const MAX_OUTPUT_BYTES: usize = 32 * 1024;

#[derive(Deserialize)]
struct ShellArgs {
    command: String,
    #[serde(default)]
    timeout_secs: Option<u64>,
}

pub fn run_shell_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "command": { "type": "string", "description": "Whitelisted shell command to run inside the workspace" },
            "timeout_secs": { "type": "integer", "description": "Timeout in seconds (1..=3600)", "default": 300 }
        },
        "required": ["command"]
    })
}

pub async fn exec_run_shell(
    policy: &PolicyEngine,
    approval_mode: ApprovalMode,
    default_timeout_secs: u64,
    args: Value,
) -> Result<String> {
    let parsed: ShellArgs = serde_json::from_value(args).context("invalid run_shell arguments")?;
    let cmd = parsed.command.trim();
    if cmd.is_empty() {
        anyhow::bail!("command must not be empty");
    }

    let decision = policy.evaluate_command(cmd);
    let cwd = policy.workspace_root_display();
    confirm_shell_decision(approval_mode, cmd, &cwd, &decision)?;

    let raw_timeout = parsed.timeout_secs.unwrap_or(default_timeout_secs);
    let timeout = Duration::from_secs(raw_timeout.clamp(1, 3600));

    let mut command = if cfg!(target_os = "windows") {
        let mut c = Command::new("cmd");
        c.args(["/C", cmd]);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-lc", cmd]);
        c
    };

    command.current_dir(policy.workspace_root());

    let output = tokio::time::timeout(timeout, command.output())
        .await
        .with_context(|| format!("command timed out after {}s", timeout.as_secs()))?
        .context("failed to spawn shell command")?;

    let stdout = truncate_and_mask(policy, &output.stdout);
    let stderr = truncate_and_mask(policy, &output.stderr);
    let code = output.status.code().unwrap_or(-1);

    Ok(format!(
        "exit_code: {code}\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
    ))
}

fn truncate_and_mask(policy: &PolicyEngine, raw: &[u8]) -> String {
    let truncated = raw.len() > MAX_OUTPUT_BYTES;
    let slice = if truncated {
        &raw[..MAX_OUTPUT_BYTES]
    } else {
        raw
    };
    let mut text = policy.mask_secrets(&String::from_utf8_lossy(slice));
    if truncated {
        text.push_str("\n[TRUNCATED]");
    }
    text
}

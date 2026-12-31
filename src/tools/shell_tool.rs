use crate::guardrails::approval::{confirm_scoped_shell_decision, ApprovalBroker, ApprovalMode};
use crate::guardrails::policy::{CommandDecision, PolicyEngine};
use crate::guardrails::scoped_tier1::{
    fingerprint_shell_segment, ApprovalGrantStore, CallSiteContext,
};
use crate::guardrails::shell_lexer::{
    normalize_prog_name, split_safe_and_chain, split_shell_tokens,
};
use anyhow::{bail, Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command;

const MAX_OUTPUT_BYTES: usize = 32 * 1024;

#[derive(Deserialize)]
struct ShellArgs {
    command: String,
    #[serde(default)]
    stdin_data: String,
    #[serde(default)]
    timeout_secs: Option<u64>,
}

pub fn run_shell_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "command": { "type": "string", "description": "Whitelisted command to run inside the workspace" },
            "stdin_data": { "type": "string", "description": "Optional deterministic stdin text passed to the process", "default": "" },
            "timeout_secs": { "type": "integer", "description": "Timeout in seconds (1..=3600)", "default": 300 }
        },
        "required": ["command"]
    })
}

fn build_sanitized_env() -> BTreeMap<String, String> {
    const SAFE_KEYS: &[&str] = &[
        "PATH",
        "PATHEXT",
        "SYSTEMROOT",
        "WINDIR",
        "COMSPEC",
        "TEMP",
        "TMP",
        "HOME",
        "USERPROFILE",
        "CARGO_HOME",
        "RUSTUP_HOME",
        "LANG",
        "LC_ALL",
    ];
    let mut env_map = BTreeMap::new();
    for &key in SAFE_KEYS {
        if let Ok(val) = std::env::var(key) {
            env_map.insert(key.to_string(), val);
        }
    }
    env_map.insert("CARGO_TERM_COLOR".to_string(), "never".to_string());
    env_map
}

pub async fn exec_run_shell(
    policy: &PolicyEngine,
    grant_store: &ApprovalGrantStore,
    broker: &ApprovalBroker,
    site: &CallSiteContext,
    approval_mode: ApprovalMode,
    default_timeout_secs: u64,
    args: Value,
) -> Result<String> {
    let parsed: ShellArgs = serde_json::from_value(args).context("invalid run_shell arguments")?;
    let cmd = parsed.command.trim();
    if cmd.is_empty() {
        bail!("command must not be empty");
    }

    let overall_decision = policy.evaluate_command(cmd);
    if let CommandDecision::Denied(reason) = &overall_decision {
        bail!("[TIER-3 BLOCKED] {reason}: `{cmd}`");
    }

    let segments = split_safe_and_chain(cmd).map_err(|e| anyhow::anyhow!(e))?;
    let raw_timeout = parsed.timeout_secs.unwrap_or(default_timeout_secs);
    let timeout = Duration::from_secs(raw_timeout.clamp(1, 3600));
    let sanitized_env = build_sanitized_env();
    let workspace_str = policy.workspace_root_display();

    let mut current_cwd = policy.workspace_root().to_path_buf();
    let mut combined_stdout = String::new();
    let mut combined_stderr = String::new();
    let mut last_code = 0i32;

    for (seg_idx, seg) in segments.iter().enumerate() {
        let tokens = split_shell_tokens(seg).context("unclosed quote in command segment")?;
        if tokens.is_empty() {
            bail!("empty command segment");
        }
        let prog_norm = normalize_prog_name(&tokens[0]);

        if prog_norm == "cd" {
            let dir_arg = if tokens.len() == 2 {
                &tokens[1]
            } else if tokens.len() == 3 && tokens[1].eq_ignore_ascii_case("/d") {
                &tokens[2]
            } else {
                bail!("unsupported `cd` arguments: `{seg}`");
            };
            current_cwd = policy.resolve_existing_path_from(&current_cwd, dir_arg)?;
            continue;
        }

        let seg_decision = policy.evaluate_command(seg);
        let seg_stdin = if seg_idx == 0 {
            parsed.stdin_data.as_bytes()
        } else {
            b""
        };
        let stdin_preview: String = String::from_utf8_lossy(seg_stdin)
            .chars()
            .take(120)
            .collect();

        let fp = fingerprint_shell_segment(
            policy,
            site,
            seg_idx,
            &prog_norm,
            &tokens[1..],
            &current_cwd,
            seg_stdin,
            &sanitized_env,
        )?;

        confirm_scoped_shell_decision(
            broker,
            approval_mode,
            grant_store,
            &workspace_str,
            &site.site_key,
            seg,
            &current_cwd.display().to_string(),
            &stdin_preview,
            &seg_decision,
            &fp,
        )
        .await?;

        // 起動直前の TOCTOU 再検証
        let verify_fp = fingerprint_shell_segment(
            policy,
            site,
            seg_idx,
            &prog_norm,
            &tokens[1..],
            &current_cwd,
            seg_stdin,
            &sanitized_env,
        )?;
        if verify_fp != fp {
            bail!(
                "SECURITY ALERT (TOCTOU): source code or input files changed on disk after verification for `{seg}`"
            );
        }

        let mut child_cmd =
            if cfg!(windows) && matches!(prog_norm.as_str(), "dir" | "type" | "mkdir") {
                let mut c = Command::new("cmd");
                c.arg("/D").arg("/C").arg(&prog_norm).args(&tokens[1..]);
                c
            } else {
                let mut c = Command::new(&tokens[0]);
                c.args(&tokens[1..]);
                c
            };

        child_cmd
            .current_dir(&current_cwd)
            .env_clear()
            .envs(&sanitized_env)
            .kill_on_drop(true)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        let mut child = child_cmd
            .spawn()
            .with_context(|| format!("failed to spawn executable `{}` directly", tokens[0]))?;

        if let Some(mut stdin_pipe) = child.stdin.take() {
            if !seg_stdin.is_empty() {
                stdin_pipe.write_all(seg_stdin).await?;
            }
            drop(stdin_pipe);
        }

        let output = tokio::time::timeout(timeout, child.wait_with_output())
            .await
            .with_context(|| format!("command timed out after {}s", timeout.as_secs()))?
            .context("failed while waiting for child process")?;

        combined_stdout.push_str(&truncate_and_mask(policy, &output.stdout));
        combined_stderr.push_str(&truncate_and_mask(policy, &output.stderr));
        last_code = output.status.code().unwrap_or(-1);

        if last_code != 0 {
            break;
        }
    }

    Ok(format!(
        "exit_code: {last_code}\n--- stdout ---\n{combined_stdout}\n--- stderr ---\n{combined_stderr}"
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

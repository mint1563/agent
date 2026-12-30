use super::policy::{CommandDecision, WriteDecision};
use anyhow::{bail, Result};
use std::io::{self, BufRead, Write};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalMode {
    /// 既定: 第1段階を自動承認し、第2段階のみ [y/N] で確認、第3段階は即ブロック
    AutoSafe,
    /// 完全無人モード: 第1段階のみ自動承認し、第2・第3段階は確認を出さず自動拒否
    AutoSafeNonInteractive,
    /// 厳格確認モード: 第1・第2段階ともに毎回 [y/N] で確認し、第3段階は即ブロック
    PromptAll,
    /// シェル禁止モード: シェル実行はすべて拒否（ファイル操作は AutoSafe と同様）
    DenyShell,
}

fn prompt_yes_no(prompt_label: &str) -> Result<bool> {
    eprint!("{prompt_label} [y/N]: ");
    io::stderr().flush()?;

    let mut line = String::new();
    io::stdin().lock().read_line(&mut line)?;
    Ok(matches!(
        line.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

pub fn confirm_shell_decision(
    mode: ApprovalMode,
    command: &str,
    cwd: &str,
    decision: &CommandDecision,
) -> Result<()> {
    match decision {
        CommandDecision::Denied(reason) => {
            bail!("[TIER-3 BLOCKED] {reason}: `{command}`");
        }
        CommandDecision::AutoApproved { matched_rules } => match mode {
            ApprovalMode::AutoSafe | ApprovalMode::AutoSafeNonInteractive => {
                println!(
                    "[TIER-1 AUTO-APPROVED] cmd: {command} (whitelist: {})",
                    matched_rules.join(", ")
                );
                Ok(())
            }
            ApprovalMode::DenyShell => {
                bail!("[TIER-3 BLOCKED] shell execution disabled (mode=deny): `{command}`");
            }
            ApprovalMode::PromptAll => {
                eprintln!("[TIER-1 -> PROMPT_ALL] cwd={cwd}");
                eprintln!("  whitelist: {}", matched_rules.join(", "));
                eprintln!("  cmd: {command}");
                if prompt_yes_no("Execute?")? {
                    Ok(())
                } else {
                    bail!("shell execution rejected by user");
                }
            }
        },
        CommandDecision::NeedsApproval {
            reason,
            matched_rules,
        } => match mode {
            ApprovalMode::DenyShell => {
                bail!("[TIER-3 BLOCKED] shell execution disabled ({reason}): `{command}`");
            }
            ApprovalMode::AutoSafeNonInteractive => {
                bail!(
                    "[TIER-2 SKIPPED (non-interactive)] manual approval required ({reason}): `{command}`"
                );
            }
            ApprovalMode::AutoSafe | ApprovalMode::PromptAll => {
                eprintln!("[TIER-2 APPROVAL REQUIRED] {reason}");
                eprintln!("  whitelist: {}", matched_rules.join(", "));
                eprintln!("  cwd: {cwd}");
                eprintln!("  cmd: {command}");
                if prompt_yes_no("Execute?")? {
                    Ok(())
                } else {
                    bail!("shell execution rejected by user");
                }
            }
        },
    }
}

pub fn confirm_write_decision(
    mode: ApprovalMode,
    display_path: &str,
    decision: &WriteDecision,
) -> Result<()> {
    match decision {
        WriteDecision::AutoApproved => Ok(()),
        WriteDecision::NeedsApproval(reason) => match mode {
            ApprovalMode::AutoSafeNonInteractive => {
                bail!(
                    "[TIER-2 SKIPPED (non-interactive)] manual approval required for `{display_path}` ({reason})"
                );
            }
            ApprovalMode::AutoSafe | ApprovalMode::PromptAll | ApprovalMode::DenyShell => {
                eprintln!("[TIER-2 APPROVAL REQUIRED: FILE WRITE] {reason}");
                eprintln!("  target: {display_path}");
                if prompt_yes_no("Allow writing this file?")? {
                    Ok(())
                } else {
                    bail!("write to `{display_path}` rejected by user");
                }
            }
        },
    }
}

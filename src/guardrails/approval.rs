use super::policy::{CommandDecision, WriteDecision};
use anyhow::{bail, Result};
use std::io::{self, BufRead, Write};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalMode {
    /// 許可リスト内の安全なコマンドと通常ワークスペース編集を自動承認し、
    /// リスト外コマンド・保護ファイル・ワークスペース外参照のみ [y/N] で確認する（既定）
    AutoSafe,
    /// AutoSafe と同じ判定を行うが、人の確認が必要な操作はプロンプトを出さずに自動拒否する
    AutoSafeNonInteractive,
    /// すべてのシェルコマンドと保護ファイル編集で毎回 [y/N] を確認する
    PromptAll,
    /// シェルコマンド実行をすべて拒否する
    DenyShell,
    /// `denied_commands` とワークスペース外参照を除き、確認プロンプトなしで実行する
    AllowAll,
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
            bail!("shell command blocked by policy: {reason}");
        }
        CommandDecision::AutoApproved { matched_rules } => match mode {
            ApprovalMode::AutoSafe | ApprovalMode::AutoSafeNonInteractive | ApprovalMode::AllowAll => {
                println!(
                    "[AUTO-APPROVED] cmd: {command} (rules: {})",
                    matched_rules.join(", ")
                );
                Ok(())
            }
            ApprovalMode::DenyShell => {
                bail!("shell execution denied by approval policy (mode=deny)");
            }
            ApprovalMode::PromptAll => {
                eprintln!("[APPROVAL REQUIRED] cwd={cwd}");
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
            outside_workspace,
        } => match mode {
            ApprovalMode::DenyShell => {
                bail!("shell execution denied by approval policy ({reason})");
            }
            ApprovalMode::AutoSafeNonInteractive => {
                bail!(
                    "shell command blocked in non-interactive mode ({reason}): `{command}`"
                );
            }
            ApprovalMode::AllowAll if !outside_workspace => {
                println!("[AUTO-APPROVED: allow_all] cmd: {command}");
                Ok(())
            }
            ApprovalMode::AutoSafe | ApprovalMode::PromptAll | ApprovalMode::AllowAll => {
                eprintln!("[APPROVAL REQUIRED] reason: {reason}");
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
                    "write to protected path blocked in non-interactive mode ({reason}): `{display_path}`"
                );
            }
            ApprovalMode::AutoSafe
            | ApprovalMode::PromptAll
            | ApprovalMode::DenyShell
            | ApprovalMode::AllowAll => {
                eprintln!("[APPROVAL REQUIRED: PROTECTED FILE] {reason}");
                eprintln!("  target: {display_path}");
                if prompt_yes_no("Overwrite protected file?")? {
                    Ok(())
                } else {
                    bail!("write to protected path `{display_path}` rejected by user");
                }
            }
        },
    }
}

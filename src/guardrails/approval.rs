use super::policy::{CommandDecision, WriteDecision};
use super::scoped_tier1::{format_fp_brief, ApprovalGrantStore, ScopedFingerprint};
use anyhow::{bail, Result};
use std::io::{self, BufRead, Write};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalMode {
    AutoSafe,
    AutoSafeNonInteractive,
    PromptAll,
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

pub fn confirm_scoped_shell_decision(
    mode: ApprovalMode,
    store: &ApprovalGrantStore,
    workspace_root: &str,
    command_display: &str,
    cwd: &str,
    stdin_preview: &str,
    decision: &CommandDecision,
    fp: &ScopedFingerprint,
) -> Result<()> {
    match decision {
        CommandDecision::Denied(reason) => {
            bail!("[TIER-3 BLOCKED] {reason}: `{command_display}`");
        }
        CommandDecision::AutoApproved { matched_rules }
        | CommandDecision::NeedsApproval { matched_rules, .. } => {
            if mode == ApprovalMode::DenyShell {
                bail!("[TIER-3 BLOCKED] shell execution disabled (mode=deny): `{command_display}`");
            }

            if mode != ApprovalMode::PromptAll && store.is_approved(fp, workspace_root)? {
                println!(
                    "[TIER-1 DEMOTED AUTO-APPROVED: SHELL] unchanged site/code/input ({}) -> `{command_display}`",
                    format_fp_brief(fp)
                );
                return Ok(());
            }

            if mode == ApprovalMode::AutoSafeNonInteractive {
                bail!(
                    "[TIER-2 SKIPPED (non-interactive)] human review required ({}): `{command_display}`",
                    format_fp_brief(fp)
                );
            }

            eprintln!("\n[TIER-2 HUMAN VERIFICATION REQUIRED: SHELL]");
            eprintln!("  whitelist : {}", matched_rules.join(", "));
            eprintln!("  scope     : {}", format_fp_brief(fp));
            eprintln!("  cwd       : {cwd}");
            eprintln!("  cmd       : {command_display}");
            if !stdin_preview.is_empty() {
                eprintln!("  stdin     : {stdin_preview}");
            }
            if prompt_yes_no("Approve and demote ONLY this (site + code + input) to Tier-1?")? {
                store.record_approval(fp, workspace_root, command_display)?;
                Ok(())
            } else {
                bail!("shell execution rejected by user");
            }
        }
    }
}

pub fn confirm_scoped_write_decision(
    mode: ApprovalMode,
    store: &ApprovalGrantStore,
    workspace_root: &str,
    display_path: &str,
    diff_preview: &str,
    decision: &WriteDecision,
    fp: &ScopedFingerprint,
) -> Result<()> {
    let reason = match decision {
        WriteDecision::AutoApproved => "file write",
        WriteDecision::NeedsApproval(r) => r.as_str(),
    };

    if mode != ApprovalMode::PromptAll && store.is_approved(fp, workspace_root)? {
        println!(
            "[TIER-1 DEMOTED AUTO-APPROVED: WRITE] unchanged site/code/input ({}) -> `{display_path}`",
            format_fp_brief(fp)
        );
        return Ok(());
    }

    if mode == ApprovalMode::AutoSafeNonInteractive {
        bail!(
            "[TIER-2 SKIPPED (non-interactive)] human review required for `{display_path}` ({})",
            format_fp_brief(fp)
        );
    }

    eprintln!("\n[TIER-2 HUMAN VERIFICATION REQUIRED: FILE WRITE]");
    eprintln!("  reason : {reason}");
    eprintln!("  scope  : {}", format_fp_brief(fp));
    eprintln!("  target : {display_path}");
    eprintln!("--- diff preview ---\n{diff_preview}--------------------");
    if prompt_yes_no("Approve writing this file and demote ONLY this state to Tier-1?")? {
        store.record_approval(fp, workspace_root, &format!("write:{display_path}"))?;
        Ok(())
    } else {
        bail!("write to `{display_path}` rejected by user");
    }
}

pub fn confirm_scoped_read_decision(
    mode: ApprovalMode,
    store: &ApprovalGrantStore,
    workspace_root: &str,
    op_label: &str,
    display_path: &str,
    fp: &ScopedFingerprint,
) -> Result<()> {
    if mode != ApprovalMode::PromptAll && store.is_approved(fp, workspace_root)? {
        println!(
            "[TIER-1 DEMOTED AUTO-APPROVED: {op_label}] unchanged site/input ({}) -> `{display_path}`",
            format_fp_brief(fp)
        );
        return Ok(());
    }

    if mode == ApprovalMode::AutoSafeNonInteractive {
        bail!(
            "[TIER-2 SKIPPED (non-interactive)] human review required for `{display_path}` ({})",
            format_fp_brief(fp)
        );
    }

    eprintln!("\n[TIER-2 HUMAN VERIFICATION REQUIRED: {op_label}]");
    eprintln!("  scope  : {}", format_fp_brief(fp));
    eprintln!("  target : {display_path}");
    if prompt_yes_no("Approve reading this target and demote while unchanged to Tier-1?")? {
        store.record_approval(fp, workspace_root, &format!("{op_label}:{display_path}"))?;
        Ok(())
    } else {
        bail!("{op_label} `{display_path}` rejected by user");
    }
}

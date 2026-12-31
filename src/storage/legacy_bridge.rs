use super::audit::AuditLogger;
use super::council_log::{ActionProposal, CouncilLogStore};
use super::diff::unified_diff;
use super::proposal_parser::extract_raw_proposals;
use super::sqlite_index::SqliteIndex;
use super::types::{ApplyOutcome, ProposalKind};
use crate::guardrails::policy::PolicyEngine;
use crate::guardrails::scoped_tier1::CallSiteContext;
use crate::tools::calc_tool;
use crate::tools::registry::ToolRegistry;
use anyhow::{bail, Result};
use std::fs;
use std::path::PathBuf;

pub fn render_legacy_diffs(
    legacy: &CouncilLogStore,
    id: &str,
    policy: &PolicyEngine,
) -> Result<String> {
    let log = legacy.load(id)?;
    let raws = extract_raw_proposals(&log.final_summary);
    if raws.is_empty() {
        return Ok(format!(
            "{id} には提案 (`file:` / `cmd` / `calc`) がありません。"
        ));
    }

    let mut out = String::new();
    out.push_str(&format!("# Diffs & Proposals for {id} (legacy meeting)\n"));
    out.push_str(&format!("Task: {}\n\n", log.task));

    for (i, raw) in raws.iter().enumerate() {
        let idx = i + 1;
        match raw.kind {
            ProposalKind::WriteFile => {
                out.push_str(&format!("## #{idx} [write_file] `{}`\n\n", raw.target));
                if !raw.closed {
                    out.push_str("(ERROR: unclosed code fence)\n\n");
                    continue;
                }
                let patch = match policy.resolve_writable_path(&raw.target) {
                    Ok(resolved) if resolved.is_file() => {
                        let bytes = fs::read(&resolved).unwrap_or_default();
                        let existing = String::from_utf8_lossy(&bytes);
                        unified_diff(&raw.target, Some(&existing), &raw.content)
                    }
                    Ok(_) => unified_diff(&raw.target, None, &raw.content),
                    Err(e) => format!("(ERROR: {e})\n"),
                };
                out.push_str(&patch);
                out.push('\n');
            }
            ProposalKind::RunShell => {
                out.push_str(&format!(
                    "## #{idx} [run_shell]\n  cmd: `{}`\n\n",
                    raw.target
                ));
            }
            ProposalKind::PureCalc => {
                out.push_str(&format!(
                    "## #{idx} [pure_calc]\n  expr: `{}`\n\n",
                    raw.target
                ));
            }
        }
    }

    Ok(out)
}

pub async fn apply_legacy_meeting(
    legacy: &CouncilLogStore,
    index: &SqliteIndex,
    id: &str,
    registry: &ToolRegistry,
    audit: Option<&AuditLogger>,
    force: bool,
) -> Result<ApplyOutcome> {
    let mut log = legacy.load(id)?;
    if !log.proposals.is_empty() && log.proposals.iter().all(|p| p.applied) && !force {
        bail!(
            "{} の提案はすべて適用済みです。再適用する場合は `--force` を付けてください。",
            log.id
        );
    }

    let raws = extract_raw_proposals(&log.final_summary);
    if raws.is_empty() {
        return Ok(ApplyOutcome {
            saved_dir: PathBuf::from(format!("./data/meetings/{id}")),
            lines: vec![format!(
                "{} には適用可能な `file:` / `cmd` / `calc` ブロックがありません。",
                log.id
            )],
        });
    }

    let mut legacy_proposals = Vec::new();
    let mut lines = Vec::new();

    for (i, raw) in raws.into_iter().enumerate() {
        let step = i + 1;
        let site = CallSiteContext::new(format!("legacy::slot_{step}"));
        let kind_str = raw.kind.as_str().to_string();

        if !raw.closed {
            let msg = "ERROR: 提案コードブロックが閉じられていないためスキップしました".to_string();
            lines.push(format!(
                "[{kind_str}] {} (applied=false) -> {msg}",
                raw.target
            ));
            legacy_proposals.push(ActionProposal {
                kind: kind_str,
                target: raw.target,
                payload: "unclosed".to_string(),
                applied: false,
                result: msg,
            });
            continue;
        }

        match raw.kind {
            ProposalKind::WriteFile => {
                let payload_label = format!("{} bytes", raw.content.len());
                let res = registry
                    .dispatch_at_site(
                        &site,
                        "write_file",
                        serde_json::json!({ "path": raw.target, "content": raw.content }),
                    )
                    .await;
                let (applied, msg) = match res {
                    Ok(out) => (true, out),
                    Err(e) => (false, format!("ERROR: {e}")),
                };
                if let Some(logger) = audit {
                    let _ = logger.record(step, "write_file", applied, &msg);
                }
                lines.push(format!(
                    "[write_file] {} (applied={applied}) -> {msg}",
                    raw.target
                ));
                legacy_proposals.push(ActionProposal {
                    kind: kind_str,
                    target: raw.target,
                    payload: payload_label,
                    applied,
                    result: msg,
                });
            }
            ProposalKind::RunShell => {
                let res = registry
                    .dispatch_at_site(
                        &site,
                        "run_shell",
                        serde_json::json!({ "command": raw.target }),
                    )
                    .await;
                let (applied, payload_label, msg) = match res {
                    Ok(out) => {
                        let first = out.lines().next().unwrap_or("").to_string();
                        (true, first, out)
                    }
                    Err(e) => (false, String::new(), format!("ERROR: {e}")),
                };
                if let Some(logger) = audit {
                    let _ = logger.record(step, "run_shell", applied, &msg);
                }
                lines.push(format!(
                    "[run_shell] {} (applied={applied}) -> {msg}",
                    raw.target
                ));
                legacy_proposals.push(ActionProposal {
                    kind: kind_str,
                    target: raw.target,
                    payload: payload_label,
                    applied,
                    result: msg,
                });
            }
            ProposalKind::PureCalc => {
                let (applied, msg) = match calc_tool::exec_eval_pure_raw(&raw.target) {
                    Ok(out) => (true, out),
                    Err(e) => (false, format!("ERROR: {e}")),
                };
                if let Some(logger) = audit {
                    let _ = logger.record(step, "eval_pure", applied, &msg);
                }
                lines.push(format!(
                    "[pure_calc] {} (applied={applied}) -> {msg}",
                    raw.target
                ));
                legacy_proposals.push(ActionProposal {
                    kind: kind_str,
                    target: raw.target,
                    payload: msg.clone(),
                    applied,
                    result: msg,
                });
            }
        }
    }

    log.proposals = legacy_proposals;
    let saved_dir = legacy.save(&log)?;
    let _ = index.import_legacy_meeting(&log);
    Ok(ApplyOutcome { saved_dir, lines })
}

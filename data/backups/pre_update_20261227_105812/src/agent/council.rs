use crate::ollama::client::OllamaClient;
use crate::ollama::types::{ChatRequest, Message, ModelOptions};
use crate::storage::council_log::{ActionProposal, CouncilTurn, MeetingLog};
use crate::tools::registry::ToolRegistry;
use anyhow::{Context, Result};
use std::path::Path;
use tracing::info;

#[derive(Debug, Clone)]
pub struct CouncilConfig {
    pub rounds: usize,
    pub planner_model: String,
    pub reviewer_model: String,
    pub executor_model: String,
    pub temperature: f32,
    pub planner_prompt: String,
    pub reviewer_prompt: String,
    pub executor_prompt: String,
}

pub fn load_prompt_or_default(path: &Path, fallback: &str) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|_| fallback.to_string())
}

pub async fn run_council_with_log(
    client: &OllamaClient,
    cfg: &CouncilConfig,
    workspace_context: &str,
    task: &str,
    meeting_id: &str,
    created_at_unix_secs: u64,
) -> Result<MeetingLog> {
    let mut plan = String::new();
    let mut feedback = String::new();
    let mut turns = Vec::new();

    for round in 1..=cfg.rounds.max(1) {
        info!(round, model = %cfg.planner_model, "council planner turn");
        let planner_user = if feedback.is_empty() {
            format!("Workspace:\n{workspace_context}\n\nTask:\n{task}")
        } else {
            format!(
                "Workspace:\n{workspace_context}\n\nTask:\n{task}\n\nPrevious plan:\n{plan}\n\nReviewer feedback:\n{feedback}"
            )
        };

        let plan_resp = client
            .chat(&ChatRequest {
                model: cfg.planner_model.clone(),
                messages: vec![
                    Message {
                        role: "system".to_string(),
                        content: cfg.planner_prompt.clone(),
                        tool_calls: None,
                    },
                    Message {
                        role: "user".to_string(),
                        content: planner_user,
                        tool_calls: None,
                    },
                ],
                stream: false,
                tools: vec![],
                options: Some(ModelOptions {
                    temperature: cfg.temperature,
                }),
            })
            .await
            .context("planner chat failed")?;
        plan = plan_resp.message.content;
        turns.push(CouncilTurn {
            round,
            role: "planner".to_string(),
            model: cfg.planner_model.clone(),
            content: plan.clone(),
        });

        info!(round, model = %cfg.reviewer_model, "council reviewer turn");
        let rev_resp = client
            .chat(&ChatRequest {
                model: cfg.reviewer_model.clone(),
                messages: vec![
                    Message {
                        role: "system".to_string(),
                        content: cfg.reviewer_prompt.clone(),
                        tool_calls: None,
                    },
                    Message {
                        role: "user".to_string(),
                        content: format!("Task:\n{task}\n\nProposed plan:\n{plan}"),
                        tool_calls: None,
                    },
                ],
                stream: false,
                tools: vec![],
                options: Some(ModelOptions {
                    temperature: cfg.temperature,
                }),
            })
            .await
            .context("reviewer chat failed")?;
        feedback = rev_resp.message.content;
        turns.push(CouncilTurn {
            round,
            role: "reviewer".to_string(),
            model: cfg.reviewer_model.clone(),
            content: feedback.clone(),
        });

        if feedback.trim_start().starts_with("APPROVED") {
            break;
        }
    }

    info!(model = %cfg.executor_model, "council executor turn");
    let exec_resp = client
        .chat(&ChatRequest {
            model: cfg.executor_model.clone(),
            messages: vec![
                Message {
                    role: "system".to_string(),
                    content: cfg.executor_prompt.clone(),
                    tool_calls: None,
                },
                Message {
                    role: "user".to_string(),
                    content: format!(
                        "Workspace:\n{workspace_context}\n\nTask:\n{task}\n\nAgreed plan:\n{plan}\n\nReviewer notes:\n{feedback}"
                    ),
                    tool_calls: None,
                },
            ],
            stream: false,
            tools: vec![],
            options: Some(ModelOptions {
                temperature: cfg.temperature,
            }),
        })
        .await
        .context("executor chat failed")?;

    let final_summary = exec_resp.message.content;
    turns.push(CouncilTurn {
        round: cfg.rounds.max(1),
        role: "executor".to_string(),
        model: cfg.executor_model.clone(),
        content: final_summary.clone(),
    });

    Ok(MeetingLog {
        id: meeting_id.to_string(),
        created_at_unix_secs,
        task: task.to_string(),
        turns,
        proposals: Vec::new(),
        final_summary,
    })
}

pub fn apply_proposals_from_text(
    registry: &ToolRegistry,
    apply: bool,
    text: &str,
) -> Vec<ActionProposal> {
    let mut proposals = Vec::new();
    let mut lines = text.lines().peekable();

    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        if let Some(path) = trimmed
            .strip_prefix("```file:")
            .map(|s| s.trim_end_matches('`').trim())
        {
            let mut body = String::new();
            for l in lines.by_ref() {
                if l.trim() == "```" {
                    break;
                }
                body.push_str(l);
                body.push('\n');
            }

            if !apply {
                proposals.push(ActionProposal {
                    kind: "write_file".to_string(),
                    target: path.to_string(),
                    payload: format!("{} bytes", body.len()),
                    applied: false,
                    result: "skipped (--apply not set)".to_string(),
                });
                continue;
            }

            let res = registry.dispatch(
                "write_file",
                serde_json::json!({ "path": path, "content": body }),
            );
            proposals.push(match res {
                Ok(out) => ActionProposal {
                    kind: "write_file".to_string(),
                    target: path.to_string(),
                    payload: format!("{} bytes", body.len()),
                    applied: true,
                    result: out,
                },
                Err(e) => ActionProposal {
                    kind: "write_file".to_string(),
                    target: path.to_string(),
                    payload: format!("{} bytes", body.len()),
                    applied: false,
                    result: format!("ERROR: {e}"),
                },
            });
        } else if trimmed == "```cmd" {
            let mut cmd = String::new();
            for l in lines.by_ref() {
                if l.trim() == "```" {
                    break;
                }
                cmd.push_str(l);
                cmd.push('\n');
            }
            let cmd = cmd.trim().to_string();
            if cmd.is_empty() {
                continue;
            }

            if !apply {
                proposals.push(ActionProposal {
                    kind: "run_shell".to_string(),
                    target: cmd.clone(),
                    payload: cmd,
                    applied: false,
                    result: "skipped (--apply not set)".to_string(),
                });
                continue;
            }

            let res = registry.dispatch("run_shell", serde_json::json!({ "command": cmd }));
            proposals.push(match res {
                Ok(out) => ActionProposal {
                    kind: "run_shell".to_string(),
                    target: "shell".to_string(),
                    payload: out.lines().next().unwrap_or("").to_string(),
                    applied: true,
                    result: out,
                },
                Err(e) => ActionProposal {
                    kind: "run_shell".to_string(),
                    target: "shell".to_string(),
                    payload: String::new(),
                    applied: false,
                    result: format!("ERROR: {e}"),
                },
            });
        }
    }

    proposals
}

use crate::ollama::client::OllamaClient;
use crate::ollama::types::{ChatRequest, Message, ModelOptions};
use crate::storage::audit::AuditLogger;
use crate::storage::council_log::{ActionProposal, CouncilTurn, MeetingLog};
use crate::tools::registry::ToolRegistry;
use anyhow::{Context, Result};
use std::io::{self, Write};
use std::path::Path;
use tracing::debug;

#[derive(Debug, Clone)]
pub struct CouncilConfig {
    pub rounds: usize,
    pub planner_model: String,
    pub reviewer_model: String,
    pub executor_model: String,
    pub temperature: f32,
    pub stream: bool,
    pub planner_prompt: String,
    pub reviewer_prompt: String,
    pub executor_prompt: String,
}

pub fn load_prompt_or_default(path: &Path, fallback: &str) -> String {
    std::fs::read_to_string(path).unwrap_or_else(|_| fallback.to_string())
}

async fn run_member_turn(
    client: &OllamaClient,
    req: &ChatRequest,
    header: &str,
    stream: bool,
) -> Result<String> {
    println!("\n------------------------------------------------------------");
    println!("{header}");
    println!("------------------------------------------------------------");
    let _ = io::stdout().flush();

    let content = if stream {
        let resp = client
            .chat_stream(req, |chunk| {
                print!("{chunk}");
                let _ = io::stdout().flush();
            })
            .await?;
        if !resp.message.content.ends_with('\n') {
            println!();
        }
        resp.message.content
    } else {
        let resp = client.chat(req).await?;
        println!("{}", resp.message.content);
        resp.message.content
    };

    let _ = io::stdout().flush();
    Ok(content)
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
    let mut last_round = 1;
    let total_rounds = cfg.rounds.max(1);

    println!("\n============================================================");
    println!("[Council Meeting] {meeting_id}");
    println!("Task: {task}");
    println!("============================================================");

    for round in 1..=total_rounds {
        last_round = round;
        debug!(round, model = %cfg.planner_model, "council planner turn");
        let planner_user = if feedback.is_empty() {
            format!("Workspace:\n{workspace_context}\n\nTask:\n{task}")
        } else {
            format!(
                "Workspace:\n{workspace_context}\n\nTask:\n{task}\n\nPrevious plan:\n{plan}\n\nReviewer feedback:\n{feedback}"
            )
        };

        let planner_header = format!(
            "[Round {round}/{total_rounds}] Planner ({})",
            cfg.planner_model
        );
        let plan_req = ChatRequest {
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
            stream: cfg.stream,
            tools: vec![],
            options: Some(ModelOptions {
                temperature: cfg.temperature,
            }),
        };
        plan = run_member_turn(client, &plan_req, &planner_header, cfg.stream)
            .await
            .context("planner chat failed")?;
        turns.push(CouncilTurn {
            round,
            role: "planner".to_string(),
            model: cfg.planner_model.clone(),
            content: plan.clone(),
        });

        debug!(round, model = %cfg.reviewer_model, "council reviewer turn");
        let reviewer_header = format!(
            "[Round {round}/{total_rounds}] Reviewer ({})",
            cfg.reviewer_model
        );
        let rev_req = ChatRequest {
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
            stream: cfg.stream,
            tools: vec![],
            options: Some(ModelOptions {
                temperature: cfg.temperature,
            }),
        };
        feedback = run_member_turn(client, &rev_req, &reviewer_header, cfg.stream)
            .await
            .context("reviewer chat failed")?;
        turns.push(CouncilTurn {
            round,
            role: "reviewer".to_string(),
            model: cfg.reviewer_model.clone(),
            content: feedback.clone(),
        });

        if feedback.trim_start().starts_with("APPROVED") {
            println!("\n>> [Consensus] Reviewer approved the plan at Round {round}.");
            break;
        }
    }

    debug!(model = %cfg.executor_model, "council executor turn");
    let executor_header = format!(
        "[Executor] Final Summary & Proposals ({})",
        cfg.executor_model
    );
    let exec_req = ChatRequest {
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
        stream: cfg.stream,
        tools: vec![],
        options: Some(ModelOptions {
            temperature: cfg.temperature,
        }),
    };
    let final_summary = run_member_turn(client, &exec_req, &executor_header, cfg.stream)
        .await
        .context("executor chat failed")?;

    turns.push(CouncilTurn {
        round: last_round,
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

pub async fn apply_proposals_from_text(
    registry: &ToolRegistry,
    audit: Option<&AuditLogger>,
    apply: bool,
    text: &str,
) -> Vec<ActionProposal> {
    let mut proposals = Vec::new();
    let mut lines = text.lines().peekable();
    let mut step_idx = 0usize;

    while let Some(line) = lines.next() {
        let trimmed = line.trim();
        if let Some(raw_path) = trimmed.strip_prefix("```file:") {
            let path = raw_path
                .trim_end_matches('`')
                .trim()
                .trim_matches('"')
                .trim_matches('\'');
            let mut body = String::new();
            for l in lines.by_ref() {
                if l.trim() == "```" {
                    break;
                }
                body.push_str(l);
                body.push('\n');
            }
            if path.is_empty() {
                continue;
            }

            if !apply {
                proposals.push(ActionProposal {
                    kind: "write_file".to_string(),
                    target: path.to_string(),
                    payload: format!("{} bytes", body.len()),
                    applied: false,
                    result: "pending (check with `logs show` and run `logs apply`)".to_string(),
                });
                continue;
            }

            step_idx += 1;
            let res = registry
                .dispatch(
                    "write_file",
                    serde_json::json!({ "path": path, "content": body }),
                )
                .await;
            match res {
                Ok(out) => {
                    if let Some(logger) = audit {
                        let _ = logger.record(step_idx, "write_file", true, &out);
                    }
                    proposals.push(ActionProposal {
                        kind: "write_file".to_string(),
                        target: path.to_string(),
                        payload: format!("{} bytes", body.len()),
                        applied: true,
                        result: out,
                    });
                }
                Err(e) => {
                    let msg = format!("ERROR: {e}");
                    if let Some(logger) = audit {
                        let _ = logger.record(step_idx, "write_file", false, &msg);
                    }
                    proposals.push(ActionProposal {
                        kind: "write_file".to_string(),
                        target: path.to_string(),
                        payload: format!("{} bytes", body.len()),
                        applied: false,
                        result: msg,
                    });
                }
            }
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
                    result: "pending (check with `logs show` and run `logs apply --allow-shell`)"
                        .to_string(),
                });
                continue;
            }

            step_idx += 1;
            let res = registry
                .dispatch("run_shell", serde_json::json!({ "command": cmd }))
                .await;
            match res {
                Ok(out) => {
                    if let Some(logger) = audit {
                        let _ = logger.record(step_idx, "run_shell", true, &out);
                    }
                    proposals.push(ActionProposal {
                        kind: "run_shell".to_string(),
                        target: cmd,
                        payload: out.lines().next().unwrap_or("").to_string(),
                        applied: true,
                        result: out,
                    });
                }
                Err(e) => {
                    let msg = format!("ERROR: {e}");
                    if let Some(logger) = audit {
                        let _ = logger.record(step_idx, "run_shell", false, &msg);
                    }
                    proposals.push(ActionProposal {
                        kind: "run_shell".to_string(),
                        target: cmd,
                        payload: String::new(),
                        applied: false,
                        result: msg,
                    });
                }
            }
        }
    }

    proposals
}

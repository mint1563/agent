use crate::ollama::client::OllamaClient;
use crate::ollama::types::{ChatRequest, ChatResponse, Message, ModelOptions};
use crate::storage::checkpoint::{is_approved_feedback, CouncilCheckpoint, RunCheckpoint};
use crate::storage::run_store::{RunMeta, RunStore, TurnRecord};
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
    pub options: ModelOptions,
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
) -> Result<ChatResponse> {
    println!("\n------------------------------------------------------------");
    println!("{header}");
    println!("------------------------------------------------------------");
    let _ = io::stdout().flush();

    let resp = if stream {
        let r = client
            .chat_stream(req, |chunk| {
                print!("{chunk}");
                let _ = io::stdout().flush();
            })
            .await?;
        if !r.message.content.ends_with('\n') {
            println!();
        }
        r
    } else {
        let r = client.chat(req).await?;
        println!("{}", r.message.content);
        r
    };

    let _ = io::stdout().flush();
    Ok(resp)
}

/// 合議を実行しながら 1 ターン完了ごとに `turns.jsonl`・`checkpoints/step-NNN.json`・`agent.sqlite` へ逐次保存する。
/// `resume_cp` が渡された場合は完了済みステージをスキップし、中断したステージから再開する。
pub async fn run_council_streaming(
    client: &OllamaClient,
    cfg: &CouncilConfig,
    workspace_context: &str,
    task: &str,
    store: &RunStore,
    meta: &mut RunMeta,
    resume_cp: Option<CouncilCheckpoint>,
) -> Result<String> {
    let total_rounds = cfg.rounds.max(1);
    let is_resumed = resume_cp.is_some();

    let mut cp = match resume_cp {
        Some(mut existing) => {
            existing.total_rounds = existing.total_rounds.max(total_rounds);
            existing.task = task.to_string();
            existing.workspace_context = workspace_context.to_string();
            store.save_checkpoint(meta, &RunCheckpoint::Council(existing.clone()))?;
            existing
        }
        None => {
            let fresh = CouncilCheckpoint {
                run_id: meta.id.clone(),
                task: task.to_string(),
                workspace_context: workspace_context.to_string(),
                total_rounds,
                current_round: 1,
                next_stage: "planner".to_string(),
                plan: String::new(),
                feedback: String::new(),
                updated_at_unix_secs: RunStore::now_unix_secs(),
            };
            store.save_checkpoint(meta, &RunCheckpoint::Council(fresh.clone()))?;
            fresh
        }
    };

    println!("\n============================================================");
    if is_resumed {
        println!(
            "[Council Run Resumed] {} (stage={}, round={}/{})",
            meta.id, cp.next_stage, cp.current_round, cp.total_rounds
        );
    } else {
        println!("[Council Run] {}", meta.id);
    }
    println!("Task: {}", cp.task);
    println!("============================================================");

    while cp.next_stage != "executor" && cp.next_stage != "done" {
        let round = cp.current_round;
        if round > cp.total_rounds {
            cp.next_stage = "executor".to_string();
            break;
        }

        if cp.next_stage == "planner" {
            debug!(round, model = %cfg.planner_model, "council planner turn");
            let planner_user = if cp.feedback.is_empty() {
                format!("Workspace:\n{}\n\nTask:\n{}", cp.workspace_context, cp.task)
            } else {
                format!(
                    "Workspace:\n{}\n\nTask:\n{}\n\nPrevious plan:\n{}\n\nReviewer feedback:\n{}",
                    cp.workspace_context, cp.task, cp.plan, cp.feedback
                )
            };

            let planner_header = format!(
                "[Round {round}/{}] Planner ({})",
                cp.total_rounds, cfg.planner_model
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
                options: Some(cfg.options.clone()),
            };

            let plan_resp = run_member_turn(client, &plan_req, &planner_header, cfg.stream)
                .await
                .context("planner chat failed")?;
            let new_plan = plan_resp.message.content;
            let plan_unchanged = !cp.plan.is_empty() && new_plan.trim() == cp.plan.trim();
            cp.plan = new_plan;

            store.append_turn(
                meta,
                TurnRecord {
                    seq: 0,
                    round,
                    role: "planner".to_string(),
                    model: cfg.planner_model.clone(),
                    ts_unix_secs: RunStore::now_unix_secs(),
                    prompt_eval_count: plan_resp.prompt_eval_count,
                    eval_count: plan_resp.eval_count,
                    truncated_by_repetition: plan_resp.truncated_by_repetition,
                    content: cp.plan.clone(),
                },
            )?;

            if plan_unchanged {
                println!(
                    "\n>> [Consensus] Plan converged with no further changes; proceeding to Executor."
                );
                cp.next_stage = "executor".to_string();
            } else {
                cp.next_stage = "reviewer".to_string();
            }
            cp.updated_at_unix_secs = RunStore::now_unix_secs();
            store.save_checkpoint(meta, &RunCheckpoint::Council(cp.clone()))?;
        } else if cp.next_stage == "reviewer" {
            debug!(round, model = %cfg.reviewer_model, "council reviewer turn");
            let reviewer_header = format!(
                "[Round {round}/{}] Reviewer ({})",
                cp.total_rounds, cfg.reviewer_model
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
                        content: format!("Task:\n{}\n\nProposed plan:\n{}", cp.task, cp.plan),
                        tool_calls: None,
                    },
                ],
                stream: cfg.stream,
                tools: vec![],
                options: Some(cfg.options.clone()),
            };

            let rev_resp = run_member_turn(client, &rev_req, &reviewer_header, cfg.stream)
                .await
                .context("reviewer chat failed")?;
            cp.feedback = rev_resp.message.content;

            store.append_turn(
                meta,
                TurnRecord {
                    seq: 0,
                    round,
                    role: "reviewer".to_string(),
                    model: cfg.reviewer_model.clone(),
                    ts_unix_secs: RunStore::now_unix_secs(),
                    prompt_eval_count: rev_resp.prompt_eval_count,
                    eval_count: rev_resp.eval_count,
                    truncated_by_repetition: rev_resp.truncated_by_repetition,
                    content: cp.feedback.clone(),
                },
            )?;

            if is_approved_feedback(&cp.feedback) {
                println!("\n>> [Consensus] Reviewer approved the plan at Round {round}.");
                cp.next_stage = "executor".to_string();
            } else if round >= cp.total_rounds {
                cp.next_stage = "executor".to_string();
            } else {
                cp.current_round = round + 1;
                cp.next_stage = "planner".to_string();
            }
            cp.updated_at_unix_secs = RunStore::now_unix_secs();
            store.save_checkpoint(meta, &RunCheckpoint::Council(cp.clone()))?;
        } else {
            cp.next_stage = "executor".to_string();
            break;
        }
    }

    if cp.next_stage == "done" {
        if !meta.final_summary.is_empty() {
            return Ok(meta.final_summary.clone());
        }
        if let Ok(turns) = store.load_turns(&meta.id) {
            if let Some(exec_turn) = turns.into_iter().rev().find(|t| t.role == "executor") {
                return Ok(exec_turn.content);
            }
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
                    "Workspace:\n{}\n\nTask:\n{}\n\nAgreed plan:\n{}\n\nReviewer notes:\n{}",
                    cp.workspace_context, cp.task, cp.plan, cp.feedback
                ),
                tool_calls: None,
            },
        ],
        stream: cfg.stream,
        tools: vec![],
        options: Some(cfg.options.clone()),
    };

    let exec_resp = run_member_turn(client, &exec_req, &executor_header, cfg.stream)
        .await
        .context("executor chat failed")?;
    let final_summary = exec_resp.message.content;

    store.append_turn(
        meta,
        TurnRecord {
            seq: 0,
            round: cp.current_round,
            role: "executor".to_string(),
            model: cfg.executor_model.clone(),
            ts_unix_secs: RunStore::now_unix_secs(),
            prompt_eval_count: exec_resp.prompt_eval_count,
            eval_count: exec_resp.eval_count,
            truncated_by_repetition: exec_resp.truncated_by_repetition,
            content: final_summary.clone(),
        },
    )?;

    cp.next_stage = "done".to_string();
    cp.updated_at_unix_secs = RunStore::now_unix_secs();
    store.save_checkpoint(meta, &RunCheckpoint::Council(cp))?;

    Ok(final_summary)
}

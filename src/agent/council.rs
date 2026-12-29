use crate::ollama::client::OllamaClient;
use crate::ollama::types::{ChatRequest, ChatResponse, Message, ModelOptions};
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

fn clean_approval_line(line: &str) -> String {
    line.trim()
        .trim_matches(|c: char| {
            matches!(
                c,
                '*' | '`' | '#' | '>' | '-' | '[' | ']' | '(' | ')' | '「' | '」' | ':' | '：' | ' '
            )
        })
        .to_ascii_uppercase()
}

fn is_approved(feedback: &str) -> bool {
    let lines: Vec<&str> = feedback
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .collect();
    if let Some(first) = lines.first() {
        if clean_approval_line(first).starts_with("APPROVED") {
            return true;
        }
    }
    lines.iter().any(|l| {
        let c = clean_approval_line(l);
        c == "APPROVED" || c.starts_with("APPROVED ") || c.starts_with("APPROVED(")
    })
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

/// 合議を実行しながら 1 ターン完了ごとに `RunStore` (`turns.jsonl` / `meta.json`) へ逐次保存する
pub async fn run_council_streaming(
    client: &OllamaClient,
    cfg: &CouncilConfig,
    workspace_context: &str,
    task: &str,
    store: &RunStore,
    meta: &mut RunMeta,
) -> Result<String> {
    let mut plan = String::new();
    let mut feedback = String::new();
    let mut last_round = 1;
    let total_rounds = cfg.rounds.max(1);

    println!("\n============================================================");
    println!("[Council Run] {}", meta.id);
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
            options: Some(cfg.options.clone()),
        };
        let plan_resp = run_member_turn(client, &plan_req, &planner_header, cfg.stream)
            .await
            .context("planner chat failed")?;
        let new_plan = plan_resp.message.content;
        let plan_unchanged = !plan.is_empty() && new_plan.trim() == plan.trim();
        plan = new_plan;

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
                content: plan.clone(),
            },
        )?;

        if plan_unchanged {
            println!(
                "\n>> [Consensus] Plan converged with no further changes; proceeding to Executor."
            );
            break;
        }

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
            options: Some(cfg.options.clone()),
        };
        let rev_resp = run_member_turn(client, &rev_req, &reviewer_header, cfg.stream)
            .await
            .context("reviewer chat failed")?;
        feedback = rev_resp.message.content;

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
                content: feedback.clone(),
            },
        )?;

        if is_approved(&feedback) {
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
            round: last_round,
            role: "executor".to_string(),
            model: cfg.executor_model.clone(),
            ts_unix_secs: RunStore::now_unix_secs(),
            prompt_eval_count: exec_resp.prompt_eval_count,
            eval_count: exec_resp.eval_count,
            truncated_by_repetition: exec_resp.truncated_by_repetition,
            content: final_summary.clone(),
        },
    )?;

    Ok(final_summary)
}

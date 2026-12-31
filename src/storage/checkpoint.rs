use super::types::TurnRecord;
use crate::ollama::types::Message;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CouncilCheckpoint {
    pub run_id: String,
    pub task: String,
    pub workspace_context: String,
    pub total_rounds: usize,
    pub current_round: usize,
    /// 次に実行するステージ: "planner" | "reviewer" | "executor" | "done"
    pub next_stage: String,
    pub plan: String,
    pub feedback: String,
    pub updated_at_unix_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentLoopCheckpoint {
    pub run_id: String,
    pub task: String,
    pub next_step: usize,
    pub max_steps: usize,
    pub messages: Vec<Message>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_tool_signature: Option<String>,
    pub completed: bool,
    pub updated_at_unix_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RunCheckpoint {
    Council(CouncilCheckpoint),
    AgentLoop(AgentLoopCheckpoint),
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

/// Reviewer の応答に `APPROVED` が含まれているかを判定する（合議制御・チェックポイント復元で共用）
pub fn is_approved_feedback(feedback: &str) -> bool {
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

/// チェックポイント未作成ランを `turns.jsonl` の履歴から合議状態へ復元する
pub fn reconstruct_council_checkpoint(
    run_id: &str,
    task: &str,
    workspace_context: &str,
    total_rounds: usize,
    turns: Vec<TurnRecord>,
    now_secs: u64,
) -> CouncilCheckpoint {
    let rounds_cap = total_rounds.max(1);
    let mut current_round = 1usize;
    let mut next_stage = "planner".to_string();
    let mut plan = String::new();
    let mut feedback = String::new();

    for t in turns {
        match t.role.as_str() {
            "planner" => {
                current_round = t.round.max(1);
                let unchanged = !plan.is_empty() && t.content.trim() == plan.trim();
                plan = t.content;
                next_stage = if unchanged {
                    "executor".to_string()
                } else {
                    "reviewer".to_string()
                };
            }
            "reviewer" => {
                current_round = t.round.max(1);
                feedback = t.content;
                if is_approved_feedback(&feedback) || current_round >= rounds_cap {
                    next_stage = "executor".to_string();
                } else {
                    current_round += 1;
                    next_stage = "planner".to_string();
                }
            }
            "executor" => {
                current_round = t.round.max(1);
                next_stage = "done".to_string();
            }
            _ => {}
        }
    }

    CouncilCheckpoint {
        run_id: run_id.to_string(),
        task: task.to_string(),
        workspace_context: workspace_context.to_string(),
        total_rounds: rounds_cap,
        current_round,
        next_stage,
        plan,
        feedback,
        updated_at_unix_secs: now_secs,
    }
}

/// チェックポイント未作成ランを `turns.jsonl` の履歴から単体エージェント状態へ復元する
pub fn reconstruct_agent_checkpoint(
    run_id: &str,
    task: &str,
    system_prompt: &str,
    max_steps: usize,
    turns: Vec<TurnRecord>,
    now_secs: u64,
) -> AgentLoopCheckpoint {
    let mut messages = vec![
        Message {
            role: "system".to_string(),
            content: system_prompt.to_string(),
            tool_calls: None,
        },
        Message {
            role: "user".to_string(),
            content: task.to_string(),
            tool_calls: None,
        },
    ];

    let mut last_round = 0usize;
    for t in turns {
        last_round = last_round.max(t.round);
        if matches!(t.role.as_str(), "assistant" | "tool") {
            messages.push(Message {
                role: t.role,
                content: t.content,
                tool_calls: None,
            });
        }
    }

    AgentLoopCheckpoint {
        run_id: run_id.to_string(),
        task: task.to_string(),
        next_step: (last_round + 1).max(1),
        max_steps: max_steps.max(1),
        messages,
        last_tool_signature: None,
        completed: false,
        updated_at_unix_secs: now_secs,
    }
}

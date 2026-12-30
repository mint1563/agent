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

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CouncilTurn {
    pub round: usize,
    pub role: String, // "planner" | "reviewer" | "executor"
    pub model: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActionProposal {
    pub kind: String, // "write_file" | "run_shell"
    pub target: String,
    pub payload: String,
    pub applied: bool,
    pub result: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeetingLog {
    pub id: String,
    pub created_at_unix_secs: u64,
    pub task: String,
    pub turns: Vec<CouncilTurn>,
    #[serde(default)]
    pub proposals: Vec<ActionProposal>,
    pub final_summary: String,
}

/// 旧 `./data/meetings/meeting-*` 形式との後方互換用ストア
pub struct CouncilLogStore {
    root_dir: PathBuf,
}

impl CouncilLogStore {
    pub fn new(base_db_path: &Path) -> Result<Self> {
        let base_dir = base_db_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("./data"));
        let root_dir = base_dir.join("meetings");
        Ok(Self { root_dir })
    }

    #[allow(dead_code)]
    pub fn new_id() -> String {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        format!("meeting-{secs}")
    }

    pub fn exists(&self, id: &str) -> bool {
        self.root_dir.join(id).is_dir()
    }

    pub fn save(&self, log: &MeetingLog) -> Result<PathBuf> {
        let dir = self.root_dir.join(&log.id);
        fs::create_dir_all(&dir)
            .with_context(|| format!("failed to create legacy meeting dir: {}", dir.display()))?;

        let json_path = dir.join("log.json");
        fs::write(&json_path, serde_json::to_string_pretty(log)?)?;

        let md_path = dir.join("meeting.md");
        fs::write(&md_path, Self::render_markdown(log))?;

        Ok(dir)
    }

    pub fn list_ids(&self) -> Result<Vec<String>> {
        if !self.root_dir.exists() {
            return Ok(Vec::new());
        }
        let mut ids = Vec::new();
        for entry in fs::read_dir(&self.root_dir)? {
            let entry = entry?;
            if entry.file_type()?.is_dir() {
                ids.push(entry.file_name().to_string_lossy().to_string());
            }
        }
        ids.sort();
        ids.reverse();
        Ok(ids)
    }

    pub fn load(&self, id: &str) -> Result<MeetingLog> {
        let json_path = self.root_dir.join(id).join("log.json");
        let raw = fs::read_to_string(&json_path)
            .with_context(|| format!("meeting log json not found: {}", json_path.display()))?;
        serde_json::from_str(&raw).context("failed to parse meeting log.json")
    }

    pub fn load_markdown(&self, id: &str) -> Result<String> {
        let md_path = self.root_dir.join(id).join("meeting.md");
        fs::read_to_string(&md_path)
            .with_context(|| format!("meeting log not found: {}", md_path.display()))
    }

    fn render_markdown(log: &MeetingLog) -> String {
        let mut out = String::new();
        out.push_str(&format!("# {}\n\n", log.id));
        out.push_str(&format!(
            "- Task: {}\n- Timestamp (unix): {}\n\n",
            log.task, log.created_at_unix_secs
        ));

        out.push_str("## 会議ログ\n\n");
        for t in &log.turns {
            out.push_str(&format!(
                "### Round {} — {} (`{}`)\n\n{}\n\n",
                t.round, t.role, t.model, t.content
            ));
        }

        if !log.proposals.is_empty() {
            out.push_str("## 編集・コマンド提案と実行記録\n\n");
            for p in &log.proposals {
                out.push_str(&format!(
                    "- **{}** `{}` [{}] (`applied={}`)\n  - result: `{}`\n",
                    p.kind,
                    p.target,
                    p.payload,
                    p.applied,
                    p.result.replace('\n', " / ")
                ));
            }
            out.push('\n');
        }

        out.push_str("## 最終まとめ\n\n");
        out.push_str(&log.final_summary);
        out.push('\n');
        out
    }
}

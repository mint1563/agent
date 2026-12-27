#!/usr/bin/env bash
set -euo pipefail

# カレントディレクトリに Cargo.toml がない場合、スクリプト配置先を確認して移動
if [[ ! -f "Cargo.toml" || ! -d "src" ]]; then
    SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
    if [[ -f "${SCRIPT_DIR}/Cargo.toml" && -d "${SCRIPT_DIR}/src" ]]; then
        cd "${SCRIPT_DIR}"
    fi
fi

if [[ ! -f "Cargo.toml" || ! -d "src" ]]; then
    echo "ERROR: プロジェクトルート（Cargo.toml がある ~/agent ディレクトリ）で実行してください。" >&2
    exit 1
fi

BACKUP_DIR="data/backups/pre_update_$(date +%Y%m%d_%H%M%S)"
echo "[1/4] 変更対象ファイルをバックアップしています -> ${BACKUP_DIR}"
mkdir -p "${BACKUP_DIR}"

TARGET_FILES=(
    "prompts/executor.md"
    "src/tools/mod.rs"
    "src/tools/shell_tool.rs"
    "src/tools/registry.rs"
    "src/ollama/types.rs"
    "src/ollama/client.rs"
    "src/agent/loop_runner.rs"
    "src/storage/council_log.rs"
    "src/agent/council.rs"
    "src/main.rs"
)

for f in "${TARGET_FILES[@]}"; do
    if [[ -f "$f" ]]; then
        mkdir -p "${BACKUP_DIR}/$(dirname "$f")"
        cp -p "$f" "${BACKUP_DIR}/$f"
    fi
done

echo "[2/4] 不要な空ディレクトリを整理しています..."
mkdir -p prompts
rmdir prompts/prompts 2>/dev/null || true

echo "[3/4] プロンプトと Rust ソースコード（会話のターミナルリアルタイム出力対応）を更新しています..."

# 1. prompts/executor.md
cat << 'EOF' > prompts/executor.md
あなたは実行まとめ担当LLMです。合意された計画に従い、最終回答を日本語で出力してください。
存在しないファイルや未確認の実行結果を断定しないでください。

ファイルの作成・編集やシェルコマンド実行を提案する場合は、説明文に加えて以下の専用コードブロック形式で出力してください（不要な場合は出力しないでください）。

1. ファイルを作成・上書きする場合（ワークスペース相対パスを指定し、ファイル全文を記載）:
```file:相対パス
ファイルの内容全文
```

2. シェルコマンドを実行する場合:
```cmd
実行するコマンド
```
EOF

# 2. src/tools/mod.rs
cat << 'EOF' > src/tools/mod.rs
pub mod fs_tool;
pub mod registry;
pub mod shell_tool;
EOF

# 3. src/tools/shell_tool.rs
cat << 'EOF' > src/tools/shell_tool.rs
use crate::guardrails::approval::{confirm_shell_execution, ApprovalMode};
use crate::guardrails::policy::PolicyEngine;
use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::{json, Value};
use std::time::Duration;
use tokio::process::Command;

const MAX_OUTPUT_BYTES: usize = 32 * 1024;

#[derive(Deserialize)]
struct ShellArgs {
    command: String,
    #[serde(default = "default_timeout")]
    timeout_secs: u64,
}

fn default_timeout() -> u64 {
    30
}

pub fn run_shell_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "command": { "type": "string", "description": "Shell command to run inside the workspace" },
            "timeout_secs": { "type": "integer", "description": "Timeout in seconds (1..=300)", "default": 30 }
        },
        "required": ["command"]
    })
}

pub async fn exec_run_shell(
    policy: &PolicyEngine,
    approval_mode: ApprovalMode,
    args: Value,
) -> Result<String> {
    let parsed: ShellArgs = serde_json::from_value(args).context("invalid run_shell arguments")?;
    let cmd = parsed.command.trim();
    if cmd.is_empty() {
        anyhow::bail!("command must not be empty");
    }

    policy.check_command(cmd)?;
    let cwd = policy.workspace_root().display().to_string();
    confirm_shell_execution(approval_mode, cmd, &cwd)?;

    let timeout = Duration::from_secs(parsed.timeout_secs.clamp(1, 300));

    let mut command = if cfg!(target_os = "windows") {
        let mut c = Command::new("cmd");
        c.args(["/C", cmd]);
        c
    } else {
        let mut c = Command::new("sh");
        c.args(["-lc", cmd]);
        c
    };

    command.current_dir(policy.workspace_root());

    let output = tokio::time::timeout(timeout, command.output())
        .await
        .with_context(|| format!("command timed out after {}s", timeout.as_secs()))?
        .context("failed to spawn shell command")?;

    let stdout = truncate_and_mask(policy, &output.stdout);
    let stderr = truncate_and_mask(policy, &output.stderr);
    let code = output.status.code().unwrap_or(-1);

    Ok(format!(
        "exit_code: {code}\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}"
    ))
}

fn truncate_and_mask(policy: &PolicyEngine, raw: &[u8]) -> String {
    let truncated = raw.len() > MAX_OUTPUT_BYTES;
    let slice = if truncated {
        &raw[..MAX_OUTPUT_BYTES]
    } else {
        raw
    };
    let mut text = policy.mask_secrets(&String::from_utf8_lossy(slice));
    if truncated {
        text.push_str("\n[TRUNCATED]");
    }
    text
}
EOF

# 4. src/tools/registry.rs
cat << 'EOF' > src/tools/registry.rs
use super::{fs_tool, shell_tool};
use crate::guardrails::approval::ApprovalMode;
use crate::guardrails::policy::PolicyEngine;
use crate::ollama::types::{FunctionSchema, ToolDefinition};
use anyhow::{bail, Result};
use serde_json::Value;

pub struct ToolRegistry {
    policy: PolicyEngine,
    approval_mode: ApprovalMode,
}

impl ToolRegistry {
    pub fn new(policy: PolicyEngine, approval_mode: ApprovalMode) -> Self {
        Self {
            policy,
            approval_mode,
        }
    }

    pub fn definitions(&self) -> Vec<ToolDefinition> {
        vec![
            ToolDefinition {
                kind: "function".to_string(),
                function: FunctionSchema {
                    name: "read_file".to_string(),
                    description: "Read a UTF-8 file inside the workspace with line numbers."
                        .to_string(),
                    parameters: fs_tool::read_file_schema(),
                },
            },
            ToolDefinition {
                kind: "function".to_string(),
                function: FunctionSchema {
                    name: "write_file".to_string(),
                    description: "Write UTF-8 content to a file inside the workspace.".to_string(),
                    parameters: fs_tool::write_file_schema(),
                },
            },
            ToolDefinition {
                kind: "function".to_string(),
                function: FunctionSchema {
                    name: "list_dir".to_string(),
                    description: "List files and directories inside the workspace.".to_string(),
                    parameters: fs_tool::list_dir_schema(),
                },
            },
            ToolDefinition {
                kind: "function".to_string(),
                function: FunctionSchema {
                    name: "run_shell".to_string(),
                    description: "Run a shell command inside the workspace.".to_string(),
                    parameters: shell_tool::run_shell_schema(),
                },
            },
        ]
    }

    pub async fn dispatch(&self, name: &str, raw_args: Value) -> Result<String> {
        let args = normalize_arguments(raw_args)?;
        match name {
            "read_file" => fs_tool::exec_read_file(&self.policy, args),
            "write_file" => fs_tool::exec_write_file(&self.policy, args),
            "list_dir" => fs_tool::exec_list_dir(&self.policy, args),
            "run_shell" => {
                shell_tool::exec_run_shell(&self.policy, self.approval_mode, args).await
            }
            other => bail!("unknown tool: {other}"),
        }
    }
}

fn normalize_arguments(raw: Value) -> Result<Value> {
    match raw {
        Value::String(s) => Ok(serde_json::from_str(&s)?),
        obj @ Value::Object(_) => Ok(obj),
        Value::Null => Ok(Value::Object(Default::default())),
        other => bail!("unexpected tool arguments type: {other}"),
    }
}
EOF

# 5. src/ollama/types.rs
cat << 'EOF' > src/ollama/types.rs
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Serialize)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<Message>,
    pub stream: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub tools: Vec<ToolDefinition>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<ModelOptions>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ModelOptions {
    pub temperature: f32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    #[serde(default)]
    pub role: String, // "system" | "user" | "assistant" | "tool"
    #[serde(default)]
    pub content: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tool_calls: Option<Vec<ToolCall>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolDefinition {
    #[serde(rename = "type")]
    pub kind: String, // "function"
    pub function: FunctionSchema,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionSchema {
    pub name: String,
    pub description: String,
    pub parameters: Value, // JSON Schema
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub function: FunctionCall,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FunctionCall {
    pub name: String,
    pub arguments: Value,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ChatResponse {
    pub message: Message,
    pub done: bool,
    #[serde(default)]
    pub prompt_eval_count: Option<u64>,
    #[serde(default)]
    pub eval_count: Option<u64>,
}
EOF

# 6. src/ollama/client.rs
cat << 'EOF' > src/ollama/client.rs
use super::types::{ChatRequest, ChatResponse, Message, ToolCall};
use anyhow::{bail, Context, Result};
use reqwest::Client;
use serde::Deserialize;
use std::time::Duration;
use tracing::debug;

#[derive(Clone)]
pub struct OllamaClient {
    base_url: String,
    http: Client,
}

#[derive(Debug, Deserialize)]
struct TagsResponse {
    models: Vec<ModelTag>,
}

#[derive(Debug, Deserialize)]
struct ModelTag {
    name: String,
}

#[derive(Debug, Deserialize)]
struct StreamChunk {
    #[serde(default)]
    message: Option<Message>,
    #[serde(default)]
    done: bool,
    #[serde(default)]
    prompt_eval_count: Option<u64>,
    #[serde(default)]
    eval_count: Option<u64>,
    #[serde(default)]
    error: Option<String>,
}

impl OllamaClient {
    pub fn new(base_url: impl Into<String>, timeout_secs: u64) -> Result<Self> {
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(timeout_secs))
            .build()
            .context("failed to build reqwest client")?;

        Ok(Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            http,
        })
    }

    pub async fn chat(&self, req: &ChatRequest) -> Result<ChatResponse> {
        let url = format!("{}/api/chat", self.base_url);
        let resp = self
            .http
            .post(&url)
            .json(req)
            .send()
            .await
            .with_context(|| format!("request failed: {url}"))?
            .error_for_status()
            .context("ollama returned non-2xx status")?;

        let parsed = resp
            .json::<ChatResponse>()
            .await
            .context("failed to decode ChatResponse")?;

        debug!(
            done = parsed.done,
            prompt_eval_count = ?parsed.prompt_eval_count,
            eval_count = ?parsed.eval_count,
            "received ollama chat response"
        );
        Ok(parsed)
    }

    /// NDJSON ストリームを逐次読み取り、生成トークンごとに `on_chunk` を呼び出す
    pub async fn chat_stream<F>(&self, req: &ChatRequest, mut on_chunk: F) -> Result<ChatResponse>
    where
        F: FnMut(&str),
    {
        let mut stream_req = req.clone();
        stream_req.stream = true;

        let url = format!("{}/api/chat", self.base_url);
        let mut resp = self
            .http
            .post(&url)
            .json(&stream_req)
            .send()
            .await
            .with_context(|| format!("request failed: {url}"))?
            .error_for_status()
            .context("ollama returned non-2xx status")?;

        let mut buffer: Vec<u8> = Vec::new();
        let mut role = String::from("assistant");
        let mut full_content = String::new();
        let mut tool_calls = Vec::new();
        let mut last_done = false;
        let mut prompt_eval_count = None;
        let mut eval_count = None;

        while let Some(bytes) = resp
            .chunk()
            .await
            .context("failed while reading ollama response stream")?
        {
            buffer.extend_from_slice(&bytes);
            while let Some(pos) = buffer.iter().position(|&b| b == b'\n') {
                let line_bytes: Vec<u8> = buffer.drain(..=pos).collect();
                let line = String::from_utf8_lossy(&line_bytes);
                apply_stream_line(
                    &line,
                    &mut role,
                    &mut full_content,
                    &mut tool_calls,
                    &mut last_done,
                    &mut prompt_eval_count,
                    &mut eval_count,
                    &mut on_chunk,
                )?;
            }
        }

        if !buffer.is_empty() {
            let rem = String::from_utf8_lossy(&buffer);
            apply_stream_line(
                &rem,
                &mut role,
                &mut full_content,
                &mut tool_calls,
                &mut last_done,
                &mut prompt_eval_count,
                &mut eval_count,
                &mut on_chunk,
            )?;
        }

        let final_resp = ChatResponse {
            message: Message {
                role,
                content: full_content,
                tool_calls: if tool_calls.is_empty() {
                    None
                } else {
                    Some(tool_calls)
                },
            },
            done: last_done,
            prompt_eval_count,
            eval_count,
        };

        debug!(
            done = final_resp.done,
            prompt_eval_count = ?final_resp.prompt_eval_count,
            eval_count = ?final_resp.eval_count,
            "completed ollama chat stream"
        );

        Ok(final_resp)
    }

    pub async fn list_models(&self) -> Result<Vec<String>> {
        let url = format!("{}/api/tags", self.base_url);
        let resp: TagsResponse = self
            .http
            .get(&url)
            .send()
            .await
            .with_context(|| format!("request failed: {url}"))?
            .error_for_status()
            .context("ollama /api/tags returned non-2xx status")?
            .json()
            .await
            .context("failed to decode TagsResponse")?;

        Ok(resp.models.into_iter().map(|m| m.name).collect())
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_stream_line<F>(
    line: &str,
    role: &mut String,
    full_content: &mut String,
    tool_calls: &mut Vec<ToolCall>,
    last_done: &mut bool,
    prompt_eval_count: &mut Option<u64>,
    eval_count: &mut Option<u64>,
    on_chunk: &mut F,
) -> Result<()>
where
    F: FnMut(&str),
{
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let part: StreamChunk = serde_json::from_str(trimmed)
        .with_context(|| format!("failed to decode streamed ChatResponse line: {trimmed}"))?;

    if let Some(err) = part.error {
        bail!("ollama stream error: {err}");
    }
    if let Some(msg) = part.message {
        if !msg.role.is_empty() {
            *role = msg.role;
        }
        if !msg.content.is_empty() {
            on_chunk(&msg.content);
            full_content.push_str(&msg.content);
        }
        if let Some(calls) = msg.tool_calls {
            tool_calls.extend(calls);
        }
    }
    if part.done {
        *last_done = true;
    }
    if part.prompt_eval_count.is_some() {
        *prompt_eval_count = part.prompt_eval_count;
    }
    if part.eval_count.is_some() {
        *eval_count = part.eval_count;
    }
    Ok(())
}
EOF

# 7. src/agent/loop_runner.rs
cat << 'EOF' > src/agent/loop_runner.rs
use super::memory::ConversationMemory;
use super::prompt::default_system_prompt;
use crate::config::AppConfig;
use crate::ollama::client::OllamaClient;
use crate::ollama::types::{ChatRequest, Message, ModelOptions};
use crate::tools::registry::ToolRegistry;
use anyhow::Result;
use std::io::{self, Write};
use tracing::{debug, warn};

pub struct AgentRunner {
    config: AppConfig,
    client: OllamaClient,
    registry: ToolRegistry,
}

impl AgentRunner {
    pub fn new(config: AppConfig, client: OllamaClient, registry: ToolRegistry) -> Self {
        Self {
            config,
            client,
            registry,
        }
    }

    pub async fn run(&self, task: &str, stream: bool) -> Result<String> {
        let workspace_str = self.config.agent.workspace_dir.display().to_string();
        let mut memory = ConversationMemory::new(
            default_system_prompt(&workspace_str),
            self.config.agent.max_context_messages,
        );

        memory.push(Message {
            role: "user".to_string(),
            content: task.to_string(),
            tool_calls: None,
        });

        println!("\n============================================================");
        println!("[Agent Run] model={}", self.config.ollama.model);
        println!("Task: {task}");
        println!("============================================================");

        let tools = self.registry.definitions();

        for step in 1..=self.config.agent.max_steps {
            let req = ChatRequest {
                model: self.config.ollama.model.clone(),
                messages: memory.messages().to_vec(),
                stream: false,
                tools: tools.clone(),
                options: Some(ModelOptions {
                    temperature: self.config.ollama.temperature,
                }),
            };

            debug!(step, model = %self.config.ollama.model, "sending chat request");
            println!("\n------------------------------------------------------------");
            println!(
                "[Step {step}/{}] Assistant ({})",
                self.config.agent.max_steps, self.config.ollama.model
            );
            println!("------------------------------------------------------------");
            let _ = io::stdout().flush();

            let resp = if stream {
                let r = self
                    .client
                    .chat_stream(&req, |chunk| {
                        print!("{chunk}");
                        let _ = io::stdout().flush();
                    })
                    .await?;
                if !r.message.content.is_empty() && !r.message.content.ends_with('\n') {
                    println!();
                }
                r
            } else {
                let r = self.client.chat(&req).await?;
                if !r.message.content.is_empty() {
                    println!("{}", r.message.content);
                }
                r
            };

            let msg = resp.message;
            let tool_calls = msg.tool_calls.clone().unwrap_or_default();
            memory.push(msg.clone());

            if tool_calls.is_empty() {
                return Ok(msg.content);
            }

            for call in tool_calls {
                let name = &call.function.name;
                debug!(step, tool = %name, "executing tool");
                println!("\n[Step {step} | Tool Call] {name}({})", call.function.arguments);

                let tool_output = match self
                    .registry
                    .dispatch(name, call.function.arguments.clone())
                    .await
                {
                    Ok(out) => out,
                    Err(err) => {
                        warn!(tool = %name, error = %err, "tool execution failed");
                        format!("ERROR: {err}")
                    }
                };

                let preview: Vec<&str> = tool_output.lines().take(15).collect();
                println!("[Step {step} | Tool Output]\n{}", preview.join("\n"));
                let total_lines = tool_output.lines().count();
                if total_lines > 15 {
                    println!("... ({total_lines} lines total)");
                }

                memory.push(Message {
                    role: "tool".to_string(),
                    content: tool_output,
                    tool_calls: None,
                });
            }
        }

        let fallback = format!(
            "Reached max_steps ({}) without a final text response.",
            self.config.agent.max_steps
        );
        println!("\n{fallback}");
        Ok(fallback)
    }
}
EOF

# 8. src/storage/council_log.rs
cat << 'EOF' > src/storage/council_log.rs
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
        fs::create_dir_all(&root_dir)
            .with_context(|| format!("failed to create meetings dir: {}", root_dir.display()))?;
        Ok(Self { root_dir })
    }

    pub fn new_id() -> String {
        let secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        format!("meeting-{secs}")
    }

    pub fn save(&self, log: &MeetingLog) -> Result<PathBuf> {
        let dir = self.root_dir.join(&log.id);
        fs::create_dir_all(&dir)?;

        let json_path = dir.join("log.json");
        fs::write(&json_path, serde_json::to_string_pretty(log)?)?;

        let md_path = dir.join("meeting.md");
        fs::write(&md_path, Self::render_markdown(log))?;

        Ok(dir)
    }

    pub fn list_ids(&self) -> Result<Vec<String>> {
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

    pub fn resolve_id(&self, id_or_latest: &str) -> Result<String> {
        if id_or_latest == "latest" {
            self.list_ids()?
                .into_iter()
                .next()
                .context("no meeting logs found yet")
        } else {
            Ok(id_or_latest.to_string())
        }
    }

    pub fn load(&self, id_or_latest: &str) -> Result<MeetingLog> {
        let id = self.resolve_id(id_or_latest)?;
        let json_path = self.root_dir.join(&id).join("log.json");
        let raw = fs::read_to_string(&json_path)
            .with_context(|| format!("meeting log json not found: {}", json_path.display()))?;
        serde_json::from_str(&raw).context("failed to parse meeting log.json")
    }

    pub fn load_markdown(&self, id_or_latest: &str) -> Result<String> {
        let id = self.resolve_id(id_or_latest)?;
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
EOF

# 9. src/agent/council.rs
cat << 'EOF' > src/agent/council.rs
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
EOF

# 10. src/main.rs
cat << 'EOF' > src/main.rs
mod agent;
mod config;
mod guardrails;
mod ollama;
mod storage;
mod tools;

use agent::council::{self, CouncilConfig};
use agent::loop_runner::AgentRunner;
use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use config::AppConfig;
use guardrails::approval::ApprovalMode;
use guardrails::policy::PolicyEngine;
use ollama::client::OllamaClient;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use storage::audit::AuditLogger;
use storage::council_log::CouncilLogStore;
use tools::registry::ToolRegistry;
use tracing_subscriber::EnvFilter;

#[derive(Parser)]
#[command(name = "ollama-agent-rs")]
struct Cli {
    #[arg(short, long, default_value = "config.toml")]
    config: PathBuf,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// List locally available Ollama models
    Models,
    /// Run the agent on a task
    Run {
        task: String,
        #[arg(long, default_value_t = false)]
        allow_shell: bool,
        #[arg(long, default_value_t = false)]
        council: bool,
        #[arg(long, default_value_t = false)]
        apply: bool,
        /// Disable live token streaming and print each turn after completion
        #[arg(long, default_value_t = false)]
        no_stream: bool,
    },
    /// Inspect or apply saved council meeting logs
    Logs {
        #[command(subcommand)]
        action: LogCommands,
    },
}

#[derive(Subcommand)]
enum LogCommands {
    /// List saved meeting IDs (newest first)
    List,
    /// Show a meeting log in Markdown (`latest` supported)
    Show {
        #[arg(default_value = "latest")]
        id: String,
    },
    /// Apply file edits / commands from a saved meeting (`latest` supported)
    Apply {
        #[arg(default_value = "latest")]
        id: String,
        #[arg(long, default_value_t = false)]
        allow_shell: bool,
        #[arg(long, default_value_t = false)]
        force: bool,
    },
}

fn resolve_approval_mode(require_shell_approval: bool, allow_shell: bool) -> ApprovalMode {
    match (require_shell_approval, allow_shell) {
        (true, false) => ApprovalMode::Deny,
        (true, true) => ApprovalMode::Prompt,
        (false, false) => ApprovalMode::Prompt,
        (false, true) => ApprovalMode::Allow,
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")),
        )
        .init();

    let cli = Cli::parse();
    let cfg = AppConfig::load(&cli.config)?;
    let client = OllamaClient::new(&cfg.ollama.base_url, cfg.ollama.timeout_secs)?;

    match cli.command {
        Commands::Models => {
            let models = client.list_models().await?;
            for m in models {
                println!("{m}");
            }
        }
        Commands::Run {
            task,
            allow_shell,
            council,
            apply,
            no_stream,
        } => {
            let policy = PolicyEngine::new(&cfg.agent.workspace_dir, &cfg.guardrails)?;
            let approval = resolve_approval_mode(cfg.agent.require_shell_approval, allow_shell);
            let registry = ToolRegistry::new(policy.clone(), approval);
            let audit = AuditLogger::new(&cfg.storage.audit_log_path)?;
            let stream = !no_stream;

            if council || cfg.council.enabled {
                let workspace_ctx = build_workspace_context(&policy, &task);
                let c_cfg = CouncilConfig {
                    rounds: cfg.council.rounds,
                    planner_model: cfg
                        .council
                        .planner_model
                        .clone()
                        .unwrap_or_else(|| cfg.ollama.model.clone()),
                    reviewer_model: cfg
                        .council
                        .reviewer_model
                        .clone()
                        .unwrap_or_else(|| cfg.ollama.model.clone()),
                    executor_model: cfg
                        .council
                        .executor_model
                        .clone()
                        .unwrap_or_else(|| cfg.ollama.model.clone()),
                    temperature: cfg.ollama.temperature,
                    stream,
                    planner_prompt: council::load_prompt_or_default(
                        &cfg.council.planner_prompt_path,
                        "You are a concise planner.",
                    ),
                    reviewer_prompt: council::load_prompt_or_default(
                        &cfg.council.reviewer_prompt_path,
                        "Review the plan. Start with APPROVED if good.",
                    ),
                    executor_prompt: council::load_prompt_or_default(
                        &cfg.council.executor_prompt_path,
                        "Summarize the final answer in Japanese.",
                    ),
                };

                let meeting_id = CouncilLogStore::new_id();
                let created_at = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();

                let mut log = council::run_council_with_log(
                    &client,
                    &c_cfg,
                    &workspace_ctx,
                    &task,
                    &meeting_id,
                    created_at,
                )
                .await?;

                log.proposals = council::apply_proposals_from_text(
                    &registry,
                    Some(&audit),
                    apply,
                    &log.final_summary,
                )
                .await;

                if apply && !log.proposals.is_empty() {
                    println!("\n------------------------------------------------------------");
                    println!("[Applied Proposals]");
                    println!("------------------------------------------------------------");
                    for p in &log.proposals {
                        println!(
                            "- [{}] {} (applied={}) -> {}",
                            p.kind, p.target, p.applied, p.result
                        );
                    }
                }

                let store = CouncilLogStore::new(&cfg.storage.db_path)?;
                let saved_dir = store.save(&log)?;

                println!("\n============================================================");
                println!("[meeting log saved: {}]", saved_dir.display());
                if !log.proposals.is_empty() && !apply {
                    println!(
                        "[{}件の未適用提案があります] 確認: `cargo run -- logs show {}` / 適用: `cargo run -- logs apply {}`",
                        log.proposals.len(),
                        log.id,
                        log.id
                    );
                }
                println!("============================================================");
            } else {
                let runner = AgentRunner::new(cfg, client, registry);
                let _ = runner.run(&task, stream).await?;
            }
        }
        Commands::Logs { action } => {
            let store = CouncilLogStore::new(&cfg.storage.db_path)?;
            match action {
                LogCommands::List => {
                    for id in store.list_ids()? {
                        println!("{id}");
                    }
                }
                LogCommands::Show { id } => {
                    println!("{}", store.load_markdown(&id)?);
                }
                LogCommands::Apply {
                    id,
                    allow_shell,
                    force,
                } => {
                    let mut log = store.load(&id)?;
                    if log.proposals.iter().any(|p| p.applied) && !force {
                        bail!(
                            "{} には適用済みの提案があります。再適用する場合は `--force` を付けてください。",
                            log.id
                        );
                    }

                    let policy = PolicyEngine::new(&cfg.agent.workspace_dir, &cfg.guardrails)?;
                    let approval =
                        resolve_approval_mode(cfg.agent.require_shell_approval, allow_shell);
                    let registry = ToolRegistry::new(policy, approval);
                    let audit = AuditLogger::new(&cfg.storage.audit_log_path)?;

                    let proposals = council::apply_proposals_from_text(
                        &registry,
                        Some(&audit),
                        true,
                        &log.final_summary,
                    )
                    .await;

                    if proposals.is_empty() {
                        println!(
                            "{} には適用可能な `file:` / `cmd` ブロックがありません。",
                            log.id
                        );
                    } else {
                        for p in &proposals {
                            println!(
                                "[{}] {} (applied={}) -> {}",
                                p.kind, p.target, p.applied, p.result
                            );
                        }
                        log.proposals = proposals;
                        let saved_dir = store.save(&log)?;
                        println!("[updated meeting log: {}]", saved_dir.display());
                    }
                }
            }
        }
    }

    Ok(())
}

fn build_workspace_context(policy: &PolicyEngine, task: &str) -> String {
    let root = policy.workspace_root();
    let mut files = Vec::new();
    collect_workspace_files(root, root, 0, &mut files);
    files.sort();

    let mut ctx = String::new();
    ctx.push_str("Workspace files:\n");
    for f in files.iter().take(80) {
        ctx.push_str(&format!("- {f}\n"));
    }

    let cargo = std::fs::read_to_string(root.join("Cargo.toml"))
        .unwrap_or_default()
        .lines()
        .take(50)
        .collect::<Vec<_>>()
        .join("\n");
    if !cargo.is_empty() {
        ctx.push_str(&format!("\nCargo.toml (head):\n{cargo}\n"));
    }

    // タスク文字列で言及されている既存ファイル（最大3件・各150行まで）を添付
    let mut attached = 0usize;
    for rel in &files {
        if rel == "Cargo.toml" || attached >= 3 {
            continue;
        }
        let file_name = Path::new(rel)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("");
        if task.contains(rel.as_str()) || (!file_name.is_empty() && task.contains(file_name)) {
            if let Ok(raw) = std::fs::read_to_string(root.join(rel)) {
                let snippet: String = raw.lines().take(150).collect::<Vec<_>>().join("\n");
                let masked = policy.mask_secrets(&snippet);
                ctx.push_str(&format!("\nFile `{rel}` (head):\n{masked}\n"));
                attached += 1;
            }
        }
    }

    ctx
}

fn collect_workspace_files(root: &Path, dir: &Path, depth: usize, out: &mut Vec<String>) {
    if depth > 3 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().to_string();
        if matches!(name.as_str(), ".git" | "target" | "data" | "project_bundle.txt")
            || (name.starts_with("apply_updates") && name.ends_with(".sh"))
        {
            continue;
        }
        if path.is_dir() {
            collect_workspace_files(root, &path, depth + 1, out);
        } else if let Ok(rel) = path.strip_prefix(root) {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}
EOF

echo "[4/4] cargo check を実行しています..."
if [[ "${SKIP_CARGO_CHECK:-0}" == "1" ]]; then
    echo "SKIP_CARGO_CHECK=1 のため cargo check をスキップしました。"
elif command -v cargo >/dev/null 2>&1; then
    cargo check
elif [[ -x "${HOME}/.cargo/bin/cargo" ]]; then
    "${HOME}/.cargo/bin/cargo" check
else
    echo "WARN: cargo が PATH に見つかりませんでした。手動で 'cargo check' を実行してください。"
fi

echo ""
echo "完了しました！バックアップは ${BACKUP_DIR} に保存されています。"

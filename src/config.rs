use crate::ollama::types::ModelOptions;
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Deserialize)]
pub struct AppConfig {
    pub ollama: OllamaConfig,
    pub agent: AgentConfig,
    #[serde(default)]
    pub guardrails: GuardrailsConfig,
    pub storage: StorageConfig,
    #[serde(default)]
    pub council: CouncilFileConfig,
}

#[derive(Debug, Clone, Deserialize)]
pub struct OllamaConfig {
    pub base_url: String,
    pub model: String,
    pub timeout_secs: u64,
    #[serde(default = "default_stream_idle_timeout_secs")]
    pub stream_idle_timeout_secs: u64,
    pub temperature: f32,
    #[serde(default = "default_num_ctx")]
    pub num_ctx: u32,
    #[serde(default = "default_num_predict")]
    pub num_predict: i32,
    #[serde(default = "default_repeat_penalty")]
    pub repeat_penalty: f32,
    #[serde(default = "default_repeat_last_n")]
    pub repeat_last_n: i32,
    #[serde(default = "default_top_p")]
    pub top_p: f32,
}

impl OllamaConfig {
    pub fn model_options(&self) -> ModelOptions {
        ModelOptions {
            temperature: self.temperature,
            num_ctx: Some(self.num_ctx),
            num_predict: Some(self.num_predict),
            repeat_penalty: Some(self.repeat_penalty),
            repeat_last_n: Some(self.repeat_last_n),
            top_p: Some(self.top_p),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct AgentConfig {
    pub max_steps: usize,
    pub workspace_dir: PathBuf,
    #[serde(default = "default_true")]
    pub require_shell_approval: bool,
    #[serde(default = "default_max_context_messages")]
    pub max_context_messages: usize,
    /// 合議完了後に安全なファイル編集と許可リスト内コマンドを自動で適用・実行するか
    #[serde(default = "default_true")]
    pub auto_apply: bool,
    /// 承認ポリシー: "auto_safe" | "non_interactive" | "prompt" | "deny" | "allow_all"
    #[serde(default = "default_approval_policy")]
    pub approval_policy: String,
    /// `run_shell` の既定タイムアウト秒数（`cargo build` 等を考慮して既定 300 秒）
    #[serde(default = "default_shell_timeout_secs")]
    pub shell_timeout_secs: u64,
    /// 自動実行したコマンドが非ゼロ終了（ビルドエラー等）した場合の自動自己修復リトライ回数
    #[serde(default = "default_auto_fix_retries")]
    pub auto_fix_retries: usize,
}

#[derive(Debug, Clone, Deserialize)]
pub struct GuardrailsConfig {
    #[serde(default)]
    pub denied_commands: Vec<String>,
    /// 人の承認なしで自動実行を許可する安全なコマンドプレフィックス一覧
    #[serde(default = "default_allowed_commands")]
    pub allowed_commands: Vec<String>,
    /// 書き込みを常に禁止するワークスペース相対パス（`.git`, `.env`, `data` 等）
    #[serde(default = "default_denied_paths")]
    pub denied_paths: Vec<String>,
    /// 上書き前に人の `[y/N]` 承認を要求するワークスペース相対パス
    #[serde(default = "default_protected_paths")]
    pub protected_paths: Vec<String>,
    /// エージェント自身のコアコード（`src/`, `Cargo.toml`, `prompts/` 等）の上書き時に承認を要求するか
    #[serde(default = "default_true")]
    pub protect_agent_core: bool,
    #[serde(default)]
    pub mask_env_patterns: Vec<String>,
}

impl Default for GuardrailsConfig {
    fn default() -> Self {
        Self {
            denied_commands: Vec::new(),
            allowed_commands: default_allowed_commands(),
            denied_paths: default_denied_paths(),
            protected_paths: default_protected_paths(),
            protect_agent_core: true,
            mask_env_patterns: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct StorageConfig {
    pub db_path: PathBuf,
    pub audit_log_path: PathBuf,
    #[serde(default = "default_keep_runs")]
    pub keep_runs: usize,
    #[serde(default = "default_max_run_age_days")]
    pub max_run_age_days: u64,
    #[serde(default = "default_keep_backups")]
    pub keep_backups: usize,
    #[serde(default = "default_max_backup_age_days")]
    pub max_backup_age_days: u64,
    #[serde(default = "default_true")]
    pub protect_unapplied_runs: bool,
    #[serde(default)]
    pub auto_prune: bool,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct CouncilFileConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_council_rounds")]
    pub rounds: usize,
    #[serde(default)]
    pub planner_model: Option<String>,
    #[serde(default)]
    pub reviewer_model: Option<String>,
    #[serde(default)]
    pub executor_model: Option<String>,
    #[serde(default = "default_planner_prompt_path")]
    pub planner_prompt_path: PathBuf,
    #[serde(default = "default_reviewer_prompt_path")]
    pub reviewer_prompt_path: PathBuf,
    #[serde(default = "default_executor_prompt_path")]
    pub executor_prompt_path: PathBuf,
}

fn default_true() -> bool {
    true
}
fn default_approval_policy() -> String {
    "auto_safe".to_string()
}
fn default_shell_timeout_secs() -> u64 {
    300
}
fn default_auto_fix_retries() -> usize {
    2
}
fn default_allowed_commands() -> Vec<String> {
    [
        "cargo check",
        "cargo test",
        "cargo build",
        "cargo run",
        "cargo clippy",
        "cargo fmt",
        "cargo bench",
        "cargo doc",
        "cargo --version",
        "rustc --version",
        "git status",
        "git diff",
        "git log",
        "git branch",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}
fn default_denied_paths() -> Vec<String> {
    [".git", ".env", "data"]
        .into_iter()
        .map(String::from)
        .collect()
}
fn default_protected_paths() -> Vec<String> {
    ["config.toml", "config.toml.example"]
        .into_iter()
        .map(String::from)
        .collect()
}
fn default_stream_idle_timeout_secs() -> u64 {
    604_800
}
fn default_num_ctx() -> u32 {
    8192
}
fn default_num_predict() -> i32 {
    4096
}
fn default_repeat_penalty() -> f32 {
    1.10
}
fn default_repeat_last_n() -> i32 {
    256
}
fn default_top_p() -> f32 {
    0.9
}
fn default_council_rounds() -> usize {
    1
}
fn default_planner_prompt_path() -> PathBuf {
    PathBuf::from("./prompts/planner.md")
}
fn default_reviewer_prompt_path() -> PathBuf {
    PathBuf::from("./prompts/reviewer.md")
}
fn default_executor_prompt_path() -> PathBuf {
    PathBuf::from("./prompts/executor.md")
}
fn default_max_context_messages() -> usize {
    32
}
fn default_keep_runs() -> usize {
    50
}
fn default_max_run_age_days() -> u64 {
    30
}
fn default_keep_backups() -> usize {
    10
}
fn default_max_backup_age_days() -> u64 {
    30
}

impl AppConfig {
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let raw = std::fs::read_to_string(path.as_ref())
            .with_context(|| format!("failed to read config: {}", path.as_ref().display()))?;
        let cfg: Self = toml::from_str(&raw).context("failed to parse config.toml")?;
        cfg.validate()?;
        Ok(cfg)
    }

    fn validate(&self) -> Result<()> {
        ensure!(
            !self.ollama.base_url.trim().is_empty(),
            "ollama.base_url is required"
        );
        ensure!(
            !self.ollama.model.trim().is_empty(),
            "ollama.model is required"
        );
        ensure!(
            self.ollama.timeout_secs > 0,
            "ollama.timeout_secs must be > 0"
        );
        ensure!(
            self.ollama.stream_idle_timeout_secs > 0,
            "ollama.stream_idle_timeout_secs must be > 0"
        );
        ensure!(self.ollama.num_ctx >= 512, "ollama.num_ctx must be >= 512");
        ensure!(
            self.ollama.num_predict > 0,
            "ollama.num_predict must be > 0"
        );
        ensure!(
            self.ollama.repeat_penalty >= 1.0,
            "ollama.repeat_penalty must be >= 1.0"
        );
        ensure!(self.agent.max_steps > 0, "agent.max_steps must be > 0");
        ensure!(
            self.agent.shell_timeout_secs > 0,
            "agent.shell_timeout_secs must be > 0"
        );
        let pol = self.agent.approval_policy.trim().to_ascii_lowercase();
        ensure!(
            matches!(
                pol.as_str(),
                "auto_safe" | "non_interactive" | "prompt" | "deny" | "allow_all"
            ),
            "agent.approval_policy must be one of: auto_safe, non_interactive, prompt, deny, allow_all"
        );
        Ok(())
    }
}

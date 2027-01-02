use crate::ollama::types::ModelOptions;
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use std::ops::Deref;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalPolicyConfig {
    #[default]
    AutoSafe,
    NonInteractive,
    Prompt,
    Deny,
}

impl ApprovalPolicyConfig {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::AutoSafe => "auto_safe",
            Self::NonInteractive => "non_interactive",
            Self::Prompt => "prompt",
            Self::Deny => "deny",
        }
    }
}

impl Deref for ApprovalPolicyConfig {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

#[derive(Debug, Clone, Deserialize)]
pub struct AppConfig {
    pub ollama: OllamaConfig,
    pub agent: AgentConfig,
    #[serde(default)]
    pub guardrails: GuardrailsConfig,
    pub storage: StorageConfig,
    #[serde(default)]
    pub council: CouncilFileConfig,
    #[serde(default)]
    pub swarm: SwarmConfig,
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
    /// 再利用する知見・規約・レシピを保管する長期メモリ領域（省略時は自動導出）
    #[serde(default)]
    pub memory_dir: Option<PathBuf>,
    /// 最終成果物を出力する専用領域（省略時は自動導出）
    #[serde(default)]
    pub output_dir: Option<PathBuf>,
    /// 実行開始時に `memory_dir` からプロンプトへ自動注入する最大文字数
    #[serde(default = "default_memory_max_inject_chars")]
    pub memory_max_inject_chars: usize,
    #[serde(default = "default_max_context_messages")]
    pub max_context_messages: usize,
    #[serde(default = "default_true")]
    pub auto_apply: bool,
    #[serde(default)]
    pub approval_policy: ApprovalPolicyConfig,
    #[serde(default = "default_shell_timeout_secs")]
    pub shell_timeout_secs: u64,
    #[serde(default = "default_auto_fix_retries")]
    pub auto_fix_retries: usize,
}

impl AgentConfig {
    pub fn resolved_memory_dir(&self) -> PathBuf {
        self.memory_dir
            .clone()
            .unwrap_or_else(|| derive_default_memory_dir(&self.workspace_dir))
    }

    pub fn resolved_output_dir(&self) -> PathBuf {
        self.output_dir
            .clone()
            .unwrap_or_else(|| derive_default_output_dir(&self.workspace_dir))
    }
}

/// `memory_dir` 未指定時の既定パス導出（`./agent-workspace` なら同階層の `./agent-memory`）
pub fn derive_default_memory_dir(workspace_dir: &Path) -> PathBuf {
    if workspace_dir.as_os_str().is_empty() || workspace_dir == Path::new(".") {
        return PathBuf::from("./agent-memory");
    }
    if workspace_dir.file_name().and_then(|n| n.to_str()) == Some("agent-workspace") {
        let parent = workspace_dir
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        return parent.join("agent-memory");
    }
    workspace_dir.join("memory")
}

/// `output_dir` 未指定時の既定パス導出（`./agent-workspace` なら同階層の `./output`）
pub fn derive_default_output_dir(workspace_dir: &Path) -> PathBuf {
    if workspace_dir.as_os_str().is_empty() || workspace_dir == Path::new(".") {
        return PathBuf::from("./output");
    }
    if workspace_dir.file_name().and_then(|n| n.to_str()) == Some("agent-workspace") {
        let parent = workspace_dir
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        return parent.join("output");
    }
    workspace_dir.join("output")
}

#[derive(Debug, Clone, Deserialize)]
pub struct GuardrailsConfig {
    #[serde(default)]
    pub denied_commands: Vec<String>,
    #[serde(default = "default_allowed_commands")]
    pub allowed_commands: Vec<String>,
    #[serde(default = "default_prompt_commands")]
    pub prompt_commands: Vec<String>,
    #[serde(default = "default_denied_paths")]
    pub denied_paths: Vec<String>,
    #[serde(default = "default_protected_paths")]
    pub protected_paths: Vec<String>,
    #[serde(default)]
    pub mask_env_patterns: Vec<String>,
}

impl Default for GuardrailsConfig {
    fn default() -> Self {
        Self {
            denied_commands: Vec::new(),
            allowed_commands: default_allowed_commands(),
            prompt_commands: default_prompt_commands(),
            denied_paths: default_denied_paths(),
            protected_paths: default_protected_paths(),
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

#[derive(Debug, Clone, Deserialize)]
pub struct SwarmConfig {
    /// `run` コマンド実行時にも既定で動的マルチロール並列モードを使うか
    #[serde(default)]
    pub enabled: bool,
    /// 最小同時稼働ワーカー数
    #[serde(default = "default_swarm_min_workers")]
    pub min_workers: usize,
    /// 最大同時稼働ワーカー数（実行中に `/scale <N>` でリアルタイム変更可能）
    #[serde(default = "default_swarm_max_workers")]
    pub max_workers: usize,
    /// Ollama API への同時推論リクエスト上限（VRAM 枯渇を防ぎつつシェル実行・承認待ちは並列継続）
    #[serde(default = "default_swarm_ollama_concurrency")]
    pub ollama_concurrency: usize,
    /// 分割された1サブタスクあたりの最大ツール呼び出しステップ数
    #[serde(default = "default_swarm_worker_max_steps")]
    pub worker_max_steps: usize,
    /// 1つのタスク指示から自動分割するサブタスク（役割）の最大数
    #[serde(default = "default_swarm_max_subtasks")]
    pub max_subtasks_per_goal: usize,
    /// タスク分割・役割設計を担当するモデル（省略時は `ollama.model`）
    #[serde(default)]
    pub coordinator_model: Option<String>,
}

impl Default for SwarmConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            min_workers: default_swarm_min_workers(),
            max_workers: default_swarm_max_workers(),
            ollama_concurrency: default_swarm_ollama_concurrency(),
            worker_max_steps: default_swarm_worker_max_steps(),
            max_subtasks_per_goal: default_swarm_max_subtasks(),
            coordinator_model: None,
        }
    }
}

fn default_true() -> bool {
    true
}
fn default_memory_max_inject_chars() -> usize {
    6000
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
fn default_prompt_commands() -> Vec<String> {
    [
        "cargo add",
        "cargo remove",
        "cargo update",
        "cargo clean",
        "cargo new",
        "cargo init",
        "cargo tree",
        "rustc",
        "rustfmt",
        "git add",
        "git commit",
        "git switch",
        "git checkout",
        "git restore",
        "git stash",
        "mkdir",
        "dir",
        "ls",
        "type",
        "cat",
    ]
    .into_iter()
    .map(String::from)
    .collect()
}
fn default_denied_paths() -> Vec<String> {
    [".git", ".env", ".cargo", "data"]
        .into_iter()
        .map(String::from)
        .collect()
}
fn default_protected_paths() -> Vec<String> {
    ["readme.md"].into_iter().map(String::from).collect()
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
fn default_swarm_min_workers() -> usize {
    1
}
fn default_swarm_max_workers() -> usize {
    4
}
fn default_swarm_ollama_concurrency() -> usize {
    2
}
fn default_swarm_worker_max_steps() -> usize {
    8
}
fn default_swarm_max_subtasks() -> usize {
    8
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
            self.agent.memory_max_inject_chars >= 256,
            "agent.memory_max_inject_chars must be >= 256"
        );
        ensure!(
            self.agent.shell_timeout_secs > 0,
            "agent.shell_timeout_secs must be > 0"
        );
        ensure!(
            self.swarm.min_workers >= 1,
            "swarm.min_workers must be >= 1"
        );
        ensure!(
            self.swarm.max_workers >= self.swarm.min_workers,
            "swarm.max_workers must be >= swarm.min_workers"
        );
        ensure!(
            self.swarm.ollama_concurrency >= 1,
            "swarm.ollama_concurrency must be >= 1"
        );
        ensure!(
            self.swarm.worker_max_steps >= 1,
            "swarm.worker_max_steps must be >= 1"
        );
        ensure!(
            self.swarm.max_subtasks_per_goal >= 1,
            "swarm.max_subtasks_per_goal must be >= 1"
        );
        Ok(())
    }
}

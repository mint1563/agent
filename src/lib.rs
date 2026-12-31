pub mod agent;
pub mod cli;
pub mod config;
pub mod guardrails;
pub mod ollama;
pub mod storage;
pub mod tools;

/// 設定ファイル (`AppConfig`) からタイムアウト設定済みの `OllamaClient` を構築するヘルパー
pub fn build_ollama_client(
    cfg: &config::AppConfig,
) -> anyhow::Result<ollama::client::OllamaClient> {
    ollama::client::OllamaClient::with_stream_idle_timeout(
        &cfg.ollama.base_url,
        cfg.ollama.timeout_secs,
        cfg.ollama.stream_idle_timeout_secs,
    )
}

/// `agent-gui` などのホストアプリから主要型・関数を一括インポートするための Prelude
pub mod prelude {
    pub use crate::agent::orchestrator::{
        build_policy_engine, execute_run_or_resume, maybe_run_auto_prune, RunInvocation,
    };
    pub use crate::agent::swarm::{
        execute_swarm, start_swarm_session, SwarmCommand, SwarmGoalView, SwarmHandle,
        SwarmInvocation, SwarmLogEntry, SwarmSessionOptions, SwarmSnapshot, SwarmSubtaskStatus,
        SwarmSubtaskView,
    };
    pub use crate::build_ollama_client;
    pub use crate::config::{
        AgentConfig, AppConfig, ApprovalPolicyConfig, CouncilFileConfig, GuardrailsConfig,
        OllamaConfig, StorageConfig, SwarmConfig,
    };
    pub use crate::guardrails::approval::{
        ApprovalBroker, ApprovalEvent, ApprovalEventKind, ApprovalMode, PendingApprovalInfo,
    };
    pub use crate::guardrails::policy::{
        CommandDecision, PolicyEngine, PolicySummary, WriteDecision,
    };
    pub use crate::guardrails::scoped_tier1::{
        ApprovalGrantEntry, ApprovalGrantStore, CallSiteContext, DomainHasher, ScopedFingerprint,
    };
    pub use crate::ollama::client::OllamaClient;
    pub use crate::storage::audit::AuditLogger;
    pub use crate::storage::diff::unified_diff;
    pub use crate::storage::run_store::{
        ApplyOutcome, ProposalKind, ProposalRecord, ProposalStatus, RunListEntry, RunMeta, RunMode,
        RunStatus, RunStore, TurnRecord,
    };
    pub use crate::tools::registry::ToolRegistry;
}

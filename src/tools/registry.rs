use super::fs_tool::PathLockManager;
use super::{calc_tool, fs_tool, shell_tool};
use crate::guardrails::approval::{ApprovalBroker, ApprovalMode};
use crate::guardrails::policy::PolicyEngine;
use crate::guardrails::scoped_tier1::{ApprovalGrantStore, CallSiteContext};
use crate::ollama::types::{FunctionSchema, ToolDefinition};
use anyhow::{bail, Result};
use serde_json::Value;

#[derive(Clone)]
pub struct ToolRegistry {
    policy: PolicyEngine,
    grant_store: ApprovalGrantStore,
    broker: ApprovalBroker,
    path_locks: PathLockManager,
    approval_mode: ApprovalMode,
    shell_timeout_secs: u64,
}

impl ToolRegistry {
    /// 単体・合議・メモリ整理モード用（その場で `[y/N]` を確認する対話ブローカーを使用）
    pub fn with_shell_timeout(
        policy: PolicyEngine,
        approval_mode: ApprovalMode,
        shell_timeout_secs: u64,
    ) -> Result<Self> {
        Self::with_broker(
            policy,
            ApprovalBroker::interactive(),
            approval_mode,
            shell_timeout_secs,
        )
    }

    /// 並列 Swarm モード用（他エージェントを止めない非同期承認キューブローカーとファイルロックを共有）
    pub fn with_broker(
        policy: PolicyEngine,
        broker: ApprovalBroker,
        approval_mode: ApprovalMode,
        shell_timeout_secs: u64,
    ) -> Result<Self> {
        let grant_store = ApprovalGrantStore::default_outside_workspace(policy.workspace_root())?;
        Ok(Self {
            policy,
            grant_store,
            broker,
            path_locks: PathLockManager::new(),
            approval_mode,
            shell_timeout_secs: shell_timeout_secs.max(1),
        })
    }

    pub fn policy(&self) -> &PolicyEngine {
        &self.policy
    }

    pub fn approval_mode(&self) -> ApprovalMode {
        self.approval_mode
    }

    /// 通常実行時のツール定義（`workspace` での検証、`memory` への知見保存・参照、`output` への成果物出力）
    pub fn definitions(&self) -> Vec<ToolDefinition> {
        vec![
            ToolDefinition {
                kind: "function".to_string(),
                function: FunctionSchema {
                    name: "eval_pure".to_string(),
                    description: "Evaluate a pure mathematical/statistical expression in memory with zero I/O (unconditional Tier-1 auto-approved)."
                        .to_string(),
                    parameters: calc_tool::eval_pure_schema(),
                },
            },
            ToolDefinition {
                kind: "function".to_string(),
                function: FunctionSchema {
                    name: "read_file".to_string(),
                    description: "Read a UTF-8 file inside the `workspace` zone (code handoff & verification area) with line numbers."
                        .to_string(),
                    parameters: fs_tool::read_file_schema(),
                },
            },
            ToolDefinition {
                kind: "function".to_string(),
                function: FunctionSchema {
                    name: "write_file".to_string(),
                    description: "Write UTF-8 code or test files inside the `workspace` zone for implementation, role handoff, and verification."
                        .to_string(),
                    parameters: fs_tool::write_file_schema(),
                },
            },
            ToolDefinition {
                kind: "function".to_string(),
                function: FunctionSchema {
                    name: "list_dir".to_string(),
                    description: "List files and directories inside the `workspace` zone."
                        .to_string(),
                    parameters: fs_tool::list_dir_schema(),
                },
            },
            ToolDefinition {
                kind: "function".to_string(),
                function: FunctionSchema {
                    name: "run_shell".to_string(),
                    description: "Run a whitelisted build/test/verification command inside the `workspace` zone."
                        .to_string(),
                    parameters: shell_tool::run_shell_schema(),
                },
            },
            ToolDefinition {
                kind: "function".to_string(),
                function: FunctionSchema {
                    name: "memory_list".to_string(),
                    description: "List or search reusable knowledge notes stored in the persistent `memory` zone."
                        .to_string(),
                    parameters: fs_tool::memory_list_schema(),
                },
            },
            ToolDefinition {
                kind: "function".to_string(),
                function: FunctionSchema {
                    name: "memory_read".to_string(),
                    description: "Read a reusable knowledge note or convention file from the `memory` zone."
                        .to_string(),
                    parameters: fs_tool::memory_read_schema(),
                },
            },
            ToolDefinition {
                kind: "function".to_string(),
                function: FunctionSchema {
                    name: "memory_save".to_string(),
                    description: "Store or append reusable findings, architecture conventions, or verified recipes into the `memory` zone for future runs."
                        .to_string(),
                    parameters: fs_tool::memory_save_schema(),
                },
            },
            ToolDefinition {
                kind: "function".to_string(),
                function: FunctionSchema {
                    name: "write_output".to_string(),
                    description: "Write a final verified deliverable (report, summary, SVG/Mermaid diagram, exported source/data) to the `output` zone."
                        .to_string(),
                    parameters: fs_tool::write_output_schema(),
                },
            },
            ToolDefinition {
                kind: "function".to_string(),
                function: FunctionSchema {
                    name: "read_output".to_string(),
                    description: "Read an existing deliverable file from the `output` zone."
                        .to_string(),
                    parameters: fs_tool::read_output_schema(),
                },
            },
            ToolDefinition {
                kind: "function".to_string(),
                function: FunctionSchema {
                    name: "list_output".to_string(),
                    description: "List deliverable files in the `output` zone.".to_string(),
                    parameters: fs_tool::list_output_schema(),
                },
            },
        ]
    }

    /// Dry-Run 用の副作用なし（読み取り＋純粋計算のみ）ツール定義
    pub fn definitions_read_only(&self) -> Vec<ToolDefinition> {
        self.definitions()
            .into_iter()
            .filter(|d| {
                matches!(
                    d.function.name.as_str(),
                    "eval_pure"
                        | "read_file"
                        | "list_dir"
                        | "memory_list"
                        | "memory_read"
                        | "read_output"
                        | "list_output"
                )
            })
            .collect()
    }

    /// `memory` 整理モード専用のツール定義（`memory` の閲覧・統合保存・不要メモ削除のみを許可）
    pub fn definitions_for_memory_organize(&self, dry_run: bool) -> Vec<ToolDefinition> {
        let mut defs = vec![
            ToolDefinition {
                kind: "function".to_string(),
                function: FunctionSchema {
                    name: "memory_list".to_string(),
                    description: "List or search notes inside the `memory` zone.".to_string(),
                    parameters: fs_tool::memory_list_schema(),
                },
            },
            ToolDefinition {
                kind: "function".to_string(),
                function: FunctionSchema {
                    name: "memory_read".to_string(),
                    description: "Read a note inside the `memory` zone.".to_string(),
                    parameters: fs_tool::memory_read_schema(),
                },
            },
        ];

        if !dry_run {
            defs.push(ToolDefinition {
                kind: "function".to_string(),
                function: FunctionSchema {
                    name: "memory_save".to_string(),
                    description:
                        "Write consolidated memory notes or `INDEX.md` inside the `memory` zone."
                            .to_string(),
                    parameters: fs_tool::memory_save_schema(),
                },
            });
            defs.push(ToolDefinition {
                kind: "function".to_string(),
                function: FunctionSchema {
                    name: "memory_delete".to_string(),
                    description: "Delete a redundant or merged memory note inside the `memory` zone (requires Tier-2 approval)."
                        .to_string(),
                    parameters: fs_tool::memory_delete_schema(),
                },
            });
        }

        defs
    }

    pub async fn dispatch_at_site(
        &self,
        site: &CallSiteContext,
        name: &str,
        raw_args: Value,
    ) -> Result<String> {
        let args = normalize_arguments(raw_args)?;
        match name {
            "eval_pure" => calc_tool::exec_eval_pure(args),
            "read_file" => {
                fs_tool::exec_read_file(
                    &self.policy,
                    &self.grant_store,
                    &self.broker,
                    site,
                    self.approval_mode,
                    args,
                )
                .await
            }
            "write_file" => {
                fs_tool::exec_write_file(
                    &self.policy,
                    &self.grant_store,
                    &self.broker,
                    &self.path_locks,
                    site,
                    self.approval_mode,
                    args,
                )
                .await
            }
            "list_dir" => {
                fs_tool::exec_list_dir(
                    &self.policy,
                    &self.grant_store,
                    &self.broker,
                    site,
                    self.approval_mode,
                    args,
                )
                .await
            }
            "memory_list" => {
                fs_tool::exec_memory_list(
                    &self.policy,
                    &self.grant_store,
                    &self.broker,
                    site,
                    self.approval_mode,
                    args,
                )
                .await
            }
            "memory_read" => {
                fs_tool::exec_memory_read(
                    &self.policy,
                    &self.grant_store,
                    &self.broker,
                    site,
                    self.approval_mode,
                    args,
                )
                .await
            }
            "memory_save" => {
                fs_tool::exec_memory_save(
                    &self.policy,
                    &self.grant_store,
                    &self.broker,
                    &self.path_locks,
                    site,
                    self.approval_mode,
                    args,
                )
                .await
            }
            "memory_delete" => {
                fs_tool::exec_memory_delete(
                    &self.policy,
                    &self.grant_store,
                    &self.broker,
                    &self.path_locks,
                    site,
                    self.approval_mode,
                    args,
                )
                .await
            }
            "write_output" => {
                fs_tool::exec_write_output(
                    &self.policy,
                    &self.grant_store,
                    &self.broker,
                    &self.path_locks,
                    site,
                    self.approval_mode,
                    args,
                )
                .await
            }
            "read_output" => {
                fs_tool::exec_read_output(
                    &self.policy,
                    &self.grant_store,
                    &self.broker,
                    site,
                    self.approval_mode,
                    args,
                )
                .await
            }
            "list_output" => {
                fs_tool::exec_list_output(
                    &self.policy,
                    &self.grant_store,
                    &self.broker,
                    site,
                    self.approval_mode,
                    args,
                )
                .await
            }
            "run_shell" => {
                shell_tool::exec_run_shell(
                    &self.policy,
                    &self.grant_store,
                    &self.broker,
                    site,
                    self.approval_mode,
                    self.shell_timeout_secs,
                    args,
                )
                .await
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

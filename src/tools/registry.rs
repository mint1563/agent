use super::{calc_tool, fs_tool, shell_tool};
use crate::guardrails::approval::ApprovalMode;
use crate::guardrails::policy::PolicyEngine;
use crate::guardrails::scoped_tier1::{ApprovalGrantStore, CallSiteContext};
use crate::ollama::types::{FunctionSchema, ToolDefinition};
use anyhow::{bail, Result};
use serde_json::Value;

#[derive(Clone)]
pub struct ToolRegistry {
    policy: PolicyEngine,
    grant_store: ApprovalGrantStore,
    approval_mode: ApprovalMode,
    shell_timeout_secs: u64,
}

impl ToolRegistry {
    pub fn with_shell_timeout(
        policy: PolicyEngine,
        approval_mode: ApprovalMode,
        shell_timeout_secs: u64,
    ) -> Result<Self> {
        let grant_store = ApprovalGrantStore::default_outside_workspace(policy.workspace_root())?;
        Ok(Self {
            policy,
            grant_store,
            approval_mode,
            shell_timeout_secs: shell_timeout_secs.max(1),
        })
    }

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
                    description: "Run a whitelisted command inside the workspace.".to_string(),
                    parameters: shell_tool::run_shell_schema(),
                },
            },
        ]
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
            "read_file" => fs_tool::exec_read_file(
                &self.policy,
                &self.grant_store,
                site,
                self.approval_mode,
                args,
            ),
            "write_file" => fs_tool::exec_write_file(
                &self.policy,
                &self.grant_store,
                site,
                self.approval_mode,
                args,
            ),
            "list_dir" => fs_tool::exec_list_dir(
                &self.policy,
                &self.grant_store,
                site,
                self.approval_mode,
                args,
            ),
            "run_shell" => {
                shell_tool::exec_run_shell(
                    &self.policy,
                    &self.grant_store,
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

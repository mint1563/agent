use super::{fs_tool, shell_tool};
use crate::guardrails::approval::ApprovalMode;
use crate::guardrails::policy::PolicyEngine;
use crate::ollama::types::{FunctionSchema, ToolDefinition};
use anyhow::{bail, Result};
use serde_json::Value;

pub struct ToolRegistry {
    policy: PolicyEngine,
    approval_mode: ApprovalMode,
    shell_timeout_secs: u64,
}

impl ToolRegistry {
    #[allow(dead_code)]
    pub fn new(policy: PolicyEngine, approval_mode: ApprovalMode) -> Self {
        Self::with_shell_timeout(policy, approval_mode, 300)
    }

    pub fn with_shell_timeout(
        policy: PolicyEngine,
        approval_mode: ApprovalMode,
        shell_timeout_secs: u64,
    ) -> Self {
        Self {
            policy,
            approval_mode,
            shell_timeout_secs: shell_timeout_secs.max(1),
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
                    description: "Run a whitelisted shell command inside the workspace.".to_string(),
                    parameters: shell_tool::run_shell_schema(),
                },
            },
        ]
    }

    pub async fn dispatch(&self, name: &str, raw_args: Value) -> Result<String> {
        let args = normalize_arguments(raw_args)?;
        match name {
            "read_file" => fs_tool::exec_read_file(&self.policy, args),
            "write_file" => fs_tool::exec_write_file(&self.policy, self.approval_mode, args),
            "list_dir" => fs_tool::exec_list_dir(&self.policy, args),
            "run_shell" => {
                shell_tool::exec_run_shell(
                    &self.policy,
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

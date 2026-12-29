use super::memory::ConversationMemory;
use super::prompt::default_system_prompt;
use crate::config::AppConfig;
use crate::ollama::client::OllamaClient;
use crate::ollama::types::{ChatRequest, Message};
use crate::storage::audit::AuditLogger;
use crate::storage::run_store::{RunMeta, RunStore, TurnRecord};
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

    pub async fn run(
        &self,
        task: &str,
        stream: bool,
        store: &RunStore,
        meta: &mut RunMeta,
        audit: Option<&AuditLogger>,
    ) -> Result<String> {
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
        println!(
            "[Agent Run] {} (model={})",
            meta.id, self.config.ollama.model
        );
        println!("Task: {task}");
        println!("============================================================");

        let tools = self.registry.definitions();
        let options = self.config.ollama.model_options();
        let mut last_tool_signature: Option<String> = None;

        for step in 1..=self.config.agent.max_steps {
            let req = ChatRequest {
                model: self.config.ollama.model.clone(),
                messages: memory.messages().to_vec(),
                stream: false,
                tools: tools.clone(),
                options: Some(options.clone()),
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

            let prompt_eval_count = resp.prompt_eval_count;
            let eval_count = resp.eval_count;
            let truncated = resp.truncated_by_repetition;
            let msg = resp.message;
            let tool_calls = msg.tool_calls.clone().unwrap_or_default();

            let turn_content = if !msg.content.is_empty() {
                msg.content.clone()
            } else if !tool_calls.is_empty() {
                let names: Vec<&str> = tool_calls.iter().map(|c| c.function.name.as_str()).collect();
                format!("[tool_calls: {}]", names.join(", "))
            } else {
                String::new()
            };

            store.append_turn(
                meta,
                TurnRecord {
                    seq: 0,
                    round: step,
                    role: "assistant".to_string(),
                    model: self.config.ollama.model.clone(),
                    ts_unix_secs: RunStore::now_unix_secs(),
                    prompt_eval_count,
                    eval_count,
                    truncated_by_repetition: truncated,
                    content: turn_content,
                },
            )?;

            memory.push(msg.clone());

            if tool_calls.is_empty() {
                return Ok(msg.content);
            }

            for call in tool_calls {
                let name = &call.function.name;
                let sig = format!("{name}:{}", call.function.arguments);
                debug!(step, tool = %name, "executing tool");
                println!("\n[Step {step} | Tool Call] {name}({})", call.function.arguments);

                let (tool_output, ok) = if last_tool_signature.as_deref() == Some(sig.as_str()) {
                    warn!(tool = %name, "duplicate consecutive tool call suppressed");
                    (
                        "直前のステップと同一の引数で既に実行済みです。既存の結果を使って次の手順に進むか、最終回答を日本語でまとめてください。".to_string(),
                        true,
                    )
                } else {
                    last_tool_signature = Some(sig);
                    match self
                        .registry
                        .dispatch(name, call.function.arguments.clone())
                        .await
                    {
                        Ok(out) => (out, true),
                        Err(err) => {
                            warn!(tool = %name, error = %err, "tool execution failed");
                            (format!("ERROR: {err}"), false)
                        }
                    }
                };

                if let Some(logger) = audit {
                    let _ = logger.record(step, name, ok, &tool_output);
                }

                let preview: Vec<&str> = tool_output.lines().take(15).collect();
                println!("[Step {step} | Tool Output]\n{}", preview.join("\n"));
                let total_lines = tool_output.lines().count();
                if total_lines > 15 {
                    println!("... ({total_lines} lines total)");
                }

                store.append_turn(
                    meta,
                    TurnRecord {
                        seq: 0,
                        round: step,
                        role: "tool".to_string(),
                        model: name.clone(),
                        ts_unix_secs: RunStore::now_unix_secs(),
                        prompt_eval_count: None,
                        eval_count: None,
                        truncated_by_repetition: false,
                        content: tool_output.clone(),
                    },
                )?;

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

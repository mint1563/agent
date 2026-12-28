use super::memory::ConversationMemory;
use super::prompt::default_system_prompt;
use crate::config::AppConfig;
use crate::ollama::client::OllamaClient;
use crate::ollama::types::{ChatRequest, Message};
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

            let msg = resp.message;
            let tool_calls = msg.tool_calls.clone().unwrap_or_default();
            memory.push(msg.clone());

            if tool_calls.is_empty() {
                return Ok(msg.content);
            }

            for call in tool_calls {
                let name = &call.function.name;
                let sig = format!("{name}:{}", call.function.arguments);
                debug!(step, tool = %name, "executing tool");
                println!("\n[Step {step} | Tool Call] {name}({})", call.function.arguments);

                let tool_output = if last_tool_signature.as_deref() == Some(sig.as_str()) {
                    warn!(tool = %name, "duplicate consecutive tool call suppressed");
                    "直前のステップと同一の引数で既に実行済みです。既存の結果を使って次の手順に進むか、最終回答を日本語でまとめてください。".to_string()
                } else {
                    last_tool_signature = Some(sig);
                    match self
                        .registry
                        .dispatch(name, call.function.arguments.clone())
                        .await
                    {
                        Ok(out) => out,
                        Err(err) => {
                            warn!(tool = %name, error = %err, "tool execution failed");
                            format!("ERROR: {err}")
                        }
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

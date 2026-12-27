use super::memory::ConversationMemory;
use super::prompt::default_system_prompt;
use crate::config::AppConfig;
use crate::ollama::client::OllamaClient;
use crate::ollama::types::{ChatRequest, Message, ModelOptions};
use crate::tools::registry::ToolRegistry;
use anyhow::Result;
use tracing::{info, warn};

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

    pub async fn run(&self, task: &str) -> Result<String> {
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

            info!(step, model = %self.config.ollama.model, "sending chat request");
            let resp = self.client.chat(&req).await?;
            let msg = resp.message;

            let tool_calls = msg.tool_calls.clone().unwrap_or_default();
            memory.push(msg.clone());

            if tool_calls.is_empty() {
                return Ok(msg.content);
            }

            for call in tool_calls {
                let name = &call.function.name;
                info!(step, tool = %name, "executing tool");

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

                memory.push(Message {
                    role: "tool".to_string(),
                    content: tool_output,
                    tool_calls: None,
                });
            }
        }

        Ok(format!(
            "Reached max_steps ({}) without a final text response.",
            self.config.agent.max_steps
        ))
    }
}

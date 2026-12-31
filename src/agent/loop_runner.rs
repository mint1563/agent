use super::memory::ConversationMemory;
use super::prompt::default_system_prompt;
use crate::config::AppConfig;
use crate::guardrails::scoped_tier1::CallSiteContext;
use crate::ollama::client::OllamaClient;
use crate::ollama::types::{ChatRequest, Message};
use crate::storage::audit::AuditLogger;
use crate::storage::checkpoint::{AgentLoopCheckpoint, RunCheckpoint};
use crate::storage::run_store::{RunMeta, RunStore, TurnRecord};
use crate::tools::registry::ToolRegistry;
use anyhow::Result;
use std::io::{self, Write};
use tracing::{debug, warn};

const ARTIFACT_OFFLOAD_THRESHOLD_BYTES: usize = 6000;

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
        resume_cp: Option<AgentLoopCheckpoint>,
    ) -> Result<String> {
        let workspace_str = self.config.agent.workspace_dir.display().to_string();
        let max_steps = self.config.agent.max_steps.max(1);

        let (mut memory, start_step, mut last_tool_signature, total_steps) = match resume_cp {
            Some(cp) => {
                let cap = cp.max_steps.max(max_steps);
                let mem = ConversationMemory::from_messages(
                    cp.messages,
                    self.config.agent.max_context_messages,
                );
                (mem, cp.next_step.max(1), cp.last_tool_signature, cap)
            }
            None => {
                let mut mem = ConversationMemory::new(
                    default_system_prompt(&workspace_str),
                    self.config.agent.max_context_messages,
                );
                mem.push(Message {
                    role: "user".to_string(),
                    content: task.to_string(),
                    tool_calls: None,
                });
                let init_cp = AgentLoopCheckpoint {
                    run_id: meta.id.clone(),
                    task: task.to_string(),
                    next_step: 1,
                    max_steps,
                    messages: mem.messages().to_vec(),
                    last_tool_signature: None,
                    completed: false,
                    updated_at_unix_secs: RunStore::now_unix_secs(),
                };
                store.save_checkpoint(meta, &RunCheckpoint::AgentLoop(init_cp))?;
                (mem, 1, None, max_steps)
            }
        };

        println!("\n============================================================");
        if start_step > 1 {
            println!(
                "[Agent Run Resumed] {} from step {}/{} (model={})",
                meta.id, start_step, total_steps, self.config.ollama.model
            );
        } else {
            println!(
                "[Agent Run] {} (model={})",
                meta.id, self.config.ollama.model
            );
        }
        println!("Task: {task}");
        println!("============================================================");

        let tools = self.registry.definitions();
        let options = self.config.ollama.model_options();

        for step in start_step..=total_steps {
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
                "[Step {step}/{total_steps}] Assistant ({})",
                self.config.ollama.model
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
                let names: Vec<&str> = tool_calls
                    .iter()
                    .map(|c| c.function.name.as_str())
                    .collect();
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
                let done_cp = AgentLoopCheckpoint {
                    run_id: meta.id.clone(),
                    task: task.to_string(),
                    next_step: step + 1,
                    max_steps: total_steps,
                    messages: memory.messages().to_vec(),
                    last_tool_signature,
                    completed: true,
                    updated_at_unix_secs: RunStore::now_unix_secs(),
                };
                store.save_checkpoint(meta, &RunCheckpoint::AgentLoop(done_cp))?;
                return Ok(msg.content);
            }

            for (call_idx, call) in tool_calls.into_iter().enumerate() {
                let name = &call.function.name;
                let sig = format!("{name}:{}", call.function.arguments);
                let site =
                    CallSiteContext::new(format!("agent_loop::step_{step}::call_{call_idx}"));
                debug!(step, call_idx, tool = %name, "executing tool");
                println!(
                    "\n[Step {step} | Tool Call] {name}({})",
                    call.function.arguments
                );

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
                        .dispatch_at_site(&site, name, call.function.arguments.clone())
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

                // 長大なツール出力は artifacts/ へ退避し、メモリには要約＋参照パスだけを残す
                let memory_tool_content = if tool_output.len() > ARTIFACT_OFFLOAD_THRESHOLD_BYTES {
                    let artifact_ref =
                        store.save_artifact(meta, meta.turn_count + 1, name, &tool_output)?;
                    summarize_for_memory(&tool_output, &artifact_ref)
                } else {
                    tool_output.clone()
                };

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
                        content: tool_output,
                    },
                )?;

                memory.push(Message {
                    role: "tool".to_string(),
                    content: memory_tool_content,
                    tool_calls: None,
                });
            }

            let step_cp = AgentLoopCheckpoint {
                run_id: meta.id.clone(),
                task: task.to_string(),
                next_step: step + 1,
                max_steps: total_steps,
                messages: memory.messages().to_vec(),
                last_tool_signature: last_tool_signature.clone(),
                completed: false,
                updated_at_unix_secs: RunStore::now_unix_secs(),
            };
            store.save_checkpoint(meta, &RunCheckpoint::AgentLoop(step_cp))?;
        }

        let fallback = format!("Reached max_steps ({total_steps}) without a final text response.");
        println!("\n{fallback}");
        Ok(fallback)
    }
}

fn summarize_for_memory(full_output: &str, artifact_ref: &str) -> String {
    let lines: Vec<&str> = full_output.lines().collect();
    let total = lines.len();
    if total <= 45 {
        let head: String = full_output.chars().take(4000).collect();
        return format!(
            "{head}\n...[truncated in context; full output ({} bytes) saved at `{artifact_ref}`]",
            full_output.len()
        );
    }
    let head = lines[..25].join("\n");
    let tail = lines[total.saturating_sub(15)..].join("\n");
    format!(
        "{head}\n\n... [omitted {} middle lines; full output ({} bytes) saved at `{artifact_ref}`] ...\n\n{tail}",
        total.saturating_sub(40),
        full_output.len()
    )
}

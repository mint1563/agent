use super::types::{ChatRequest, ChatResponse, Message, ToolCall};
use anyhow::{bail, Context, Result};
use reqwest::Client;
use serde::Deserialize;
use std::time::Duration;
use tracing::debug;

#[derive(Clone)]
pub struct OllamaClient {
    base_url: String,
    http: Client,
}

#[derive(Debug, Deserialize)]
struct TagsResponse {
    models: Vec<ModelTag>,
}

#[derive(Debug, Deserialize)]
struct ModelTag {
    name: String,
}

#[derive(Debug, Deserialize)]
struct StreamChunk {
    #[serde(default)]
    message: Option<Message>,
    #[serde(default)]
    done: bool,
    #[serde(default)]
    prompt_eval_count: Option<u64>,
    #[serde(default)]
    eval_count: Option<u64>,
    #[serde(default)]
    error: Option<String>,
}

impl OllamaClient {
    pub fn new(base_url: impl Into<String>, timeout_secs: u64) -> Result<Self> {
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(timeout_secs))
            .build()
            .context("failed to build reqwest client")?;

        Ok(Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            http,
        })
    }

    pub async fn chat(&self, req: &ChatRequest) -> Result<ChatResponse> {
        let url = format!("{}/api/chat", self.base_url);
        let resp = self
            .http
            .post(&url)
            .json(req)
            .send()
            .await
            .with_context(|| format!("request failed: {url}"))?
            .error_for_status()
            .context("ollama returned non-2xx status")?;

        let parsed = resp
            .json::<ChatResponse>()
            .await
            .context("failed to decode ChatResponse")?;

        debug!(
            done = parsed.done,
            prompt_eval_count = ?parsed.prompt_eval_count,
            eval_count = ?parsed.eval_count,
            "received ollama chat response"
        );
        Ok(parsed)
    }

    /// NDJSON ストリームを逐次読み取り、生成トークンごとに `on_chunk` を呼び出す
    pub async fn chat_stream<F>(&self, req: &ChatRequest, mut on_chunk: F) -> Result<ChatResponse>
    where
        F: FnMut(&str),
    {
        let mut stream_req = req.clone();
        stream_req.stream = true;

        let url = format!("{}/api/chat", self.base_url);
        let mut resp = self
            .http
            .post(&url)
            .json(&stream_req)
            .send()
            .await
            .with_context(|| format!("request failed: {url}"))?
            .error_for_status()
            .context("ollama returned non-2xx status")?;

        let mut buffer: Vec<u8> = Vec::new();
        let mut role = String::from("assistant");
        let mut full_content = String::new();
        let mut tool_calls = Vec::new();
        let mut last_done = false;
        let mut prompt_eval_count = None;
        let mut eval_count = None;

        while let Some(bytes) = resp
            .chunk()
            .await
            .context("failed while reading ollama response stream")?
        {
            buffer.extend_from_slice(&bytes);
            while let Some(pos) = buffer.iter().position(|&b| b == b'\n') {
                let line_bytes: Vec<u8> = buffer.drain(..=pos).collect();
                let line = String::from_utf8_lossy(&line_bytes);
                apply_stream_line(
                    &line,
                    &mut role,
                    &mut full_content,
                    &mut tool_calls,
                    &mut last_done,
                    &mut prompt_eval_count,
                    &mut eval_count,
                    &mut on_chunk,
                )?;
            }
        }

        if !buffer.is_empty() {
            let rem = String::from_utf8_lossy(&buffer);
            apply_stream_line(
                &rem,
                &mut role,
                &mut full_content,
                &mut tool_calls,
                &mut last_done,
                &mut prompt_eval_count,
                &mut eval_count,
                &mut on_chunk,
            )?;
        }

        let final_resp = ChatResponse {
            message: Message {
                role,
                content: full_content,
                tool_calls: if tool_calls.is_empty() {
                    None
                } else {
                    Some(tool_calls)
                },
            },
            done: last_done,
            prompt_eval_count,
            eval_count,
        };

        debug!(
            done = final_resp.done,
            prompt_eval_count = ?final_resp.prompt_eval_count,
            eval_count = ?final_resp.eval_count,
            "completed ollama chat stream"
        );

        Ok(final_resp)
    }

    pub async fn list_models(&self) -> Result<Vec<String>> {
        let url = format!("{}/api/tags", self.base_url);
        let resp: TagsResponse = self
            .http
            .get(&url)
            .send()
            .await
            .with_context(|| format!("request failed: {url}"))?
            .error_for_status()
            .context("ollama /api/tags returned non-2xx status")?
            .json()
            .await
            .context("failed to decode TagsResponse")?;

        Ok(resp.models.into_iter().map(|m| m.name).collect())
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_stream_line<F>(
    line: &str,
    role: &mut String,
    full_content: &mut String,
    tool_calls: &mut Vec<ToolCall>,
    last_done: &mut bool,
    prompt_eval_count: &mut Option<u64>,
    eval_count: &mut Option<u64>,
    on_chunk: &mut F,
) -> Result<()>
where
    F: FnMut(&str),
{
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let part: StreamChunk = serde_json::from_str(trimmed)
        .with_context(|| format!("failed to decode streamed ChatResponse line: {trimmed}"))?;

    if let Some(err) = part.error {
        bail!("ollama stream error: {err}");
    }
    if let Some(msg) = part.message {
        if !msg.role.is_empty() {
            *role = msg.role;
        }
        if !msg.content.is_empty() {
            on_chunk(&msg.content);
            full_content.push_str(&msg.content);
        }
        if let Some(calls) = msg.tool_calls {
            tool_calls.extend(calls);
        }
    }
    if part.done {
        *last_done = true;
    }
    if part.prompt_eval_count.is_some() {
        *prompt_eval_count = part.prompt_eval_count;
    }
    if part.eval_count.is_some() {
        *eval_count = part.eval_count;
    }
    Ok(())
}

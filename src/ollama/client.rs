use super::types::{ChatRequest, ChatResponse, Message, ToolCall};
use anyhow::{bail, Context, Result};
use reqwest::Client;
use serde::Deserialize;
use std::time::Duration;
use tracing::{debug, warn};

#[derive(Clone)]
pub struct OllamaClient {
    base_url: String,
    http: Client,
    stream_idle_timeout: Duration,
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
    #[allow(dead_code)]
    pub fn new(base_url: impl Into<String>, timeout_secs: u64) -> Result<Self> {
        Self::with_stream_idle_timeout(base_url, timeout_secs, timeout_secs)
    }

    pub fn with_stream_idle_timeout(
        base_url: impl Into<String>,
        timeout_secs: u64,
        stream_idle_timeout_secs: u64,
    ) -> Result<Self> {
        let http = Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(timeout_secs))
            .build()
            .context("failed to build reqwest client")?;

        Ok(Self {
            base_url: base_url.into().trim_end_matches('/').to_string(),
            http,
            stream_idle_timeout: Duration::from_secs(stream_idle_timeout_secs.max(1)),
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

        let mut parsed = resp
            .json::<ChatResponse>()
            .await
            .context("failed to decode ChatResponse")?;

        if let Some(cutoff) = find_repetition_cutoff(&parsed.message.content, true) {
            warn!(
                original_bytes = parsed.message.content.len(),
                cutoff_bytes = cutoff,
                "repetition detected in non-stream response; truncating repeated tail"
            );
            parsed.message.content.truncate(cutoff);
            parsed.truncated_by_repetition = true;
        }

        debug!(
            done = parsed.done,
            prompt_eval_count = ?parsed.prompt_eval_count,
            eval_count = ?parsed.eval_count,
            "received ollama chat response"
        );
        Ok(parsed)
    }

    /// NDJSON ストリームを逐次読み取り、生成トークンごとに `on_chunk` を呼び出す。
    /// 同一文・フレーズの反復ループを検知した場合はストリームを即時切断し、重複分を除去して返す。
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
        let mut last_checked_len = 0usize;
        let mut aborted_by_repetition = false;

        'stream: loop {
            let next_chunk = tokio::time::timeout(self.stream_idle_timeout, resp.chunk())
                .await
                .with_context(|| {
                    format!(
                        "ollama stream idle timeout after {}s",
                        self.stream_idle_timeout.as_secs()
                    )
                })?
                .context("failed while reading ollama response stream")?;
            let Some(bytes) = next_chunk else {
                break;
            };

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

                let grown = full_content.len().saturating_sub(last_checked_len);
                if grown >= 24
                    || full_content.ends_with('\n')
                    || full_content.ends_with('。')
                {
                    last_checked_len = full_content.len();
                    if let Some(cutoff) = find_repetition_cutoff(&full_content, false) {
                        warn!(
                            original_bytes = full_content.len(),
                            cutoff_bytes = cutoff,
                            "intra-turn repetition loop detected; aborting stream early"
                        );
                        full_content.truncate(cutoff);
                        aborted_by_repetition = true;
                        last_done = true;
                        break 'stream;
                    }
                }
            }
        }

        if !aborted_by_repetition && !buffer.is_empty() {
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
            if let Some(cutoff) = find_repetition_cutoff(&full_content, true) {
                full_content.truncate(cutoff);
                aborted_by_repetition = true;
            }
        }

        drop(resp);

        if aborted_by_repetition {
            on_chunk("\n\n[反復ループを検知したため、このターンの生成を自動停止し重複分を除去しました]\n");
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
            truncated_by_repetition: aborted_by_repetition,
        };

        debug!(
            done = final_resp.done,
            prompt_eval_count = ?final_resp.prompt_eval_count,
            eval_count = ?final_resp.eval_count,
            truncated_by_repetition = final_resp.truncated_by_repetition,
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

fn find_repetition_cutoff(text: &str, include_last_incomplete_line: bool) -> Option<usize> {
    if let Some(line_cutoff) = detect_repeated_lines_cutoff(text, include_last_incomplete_line) {
        return Some(line_cutoff);
    }
    detect_periodic_tail_cutoff(text)
}

fn detect_periodic_tail_cutoff(text: &str) -> Option<usize> {
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    let n = chars.len();
    if n < 24 {
        return None;
    }

    let slice_at = |start_c: usize, end_c: usize| -> &str {
        let b_start = chars[start_c].0;
        let b_end = if end_c < n { chars[end_c].0 } else { text.len() };
        &text[b_start..b_end]
    };

    for p in 6..=320 {
        let required_repeats = if p < 16 { 4 } else { 3 };
        let min_alnum = if p < 16 { 4 } else { 8 };
        if n < p * required_repeats {
            continue;
        }

        let last_unit = slice_at(n - p, n);
        let mut all_equal = true;
        for r in 2..=required_repeats {
            if slice_at(n - p * r, n - p * (r - 1)) != last_unit {
                all_equal = false;
                break;
            }
        }
        if !all_equal {
            continue;
        }

        let alnum_count = last_unit.chars().filter(|c| c.is_alphanumeric()).count();
        if alnum_count < min_alnum {
            continue;
        }

        let mut onset = n - p * required_repeats;
        while onset > 0 && chars[onset - 1].1 == chars[onset - 1 + p].1 {
            onset -= 1;
        }

        let keep_end_char = onset + p;
        let cutoff_byte = if keep_end_char < n {
            chars[keep_end_char].0
        } else {
            text.len()
        };
        return Some(cutoff_byte);
    }

    None
}

fn detect_repeated_lines_cutoff(text: &str, include_last_incomplete_line: bool) -> Option<usize> {
    let target = if include_last_incomplete_line {
        text
    } else {
        match text.rfind('\n') {
            Some(idx) => &text[..=idx],
            None => return None,
        }
    };

    let mut lines: Vec<(usize, &str)> = Vec::new();
    let mut offset = 0usize;
    for raw_line in target.split_inclusive('\n') {
        let start = offset;
        offset += raw_line.len();
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        lines.push((start, strip_list_prefix(trimmed)));
    }

    let m = lines.len();
    if m >= 3 {
        let (_, l1) = lines[m - 3];
        let (_, l2) = lines[m - 2];
        let (_, l3) = lines[m - 1];
        if l1 == l2
            && l2 == l3
            && l1.chars().filter(|c| c.is_alphanumeric()).count() >= 8
        {
            let mut first_dup_idx = m - 2;
            while first_dup_idx > 1 && lines[first_dup_idx - 2].1 == l1 {
                first_dup_idx -= 1;
            }
            return Some(lines[first_dup_idx].0);
        }
    }

    if m >= 6 {
        let a1 = lines[m - 6].1;
        let b1 = lines[m - 5].1;
        if a1 == lines[m - 4].1
            && a1 == lines[m - 2].1
            && b1 == lines[m - 3].1
            && b1 == lines[m - 1].1
        {
            let alnum = a1.chars().filter(|c| c.is_alphanumeric()).count()
                + b1.chars().filter(|c| c.is_alphanumeric()).count();
            if alnum >= 12 {
                return Some(lines[m - 4].0);
            }
        }
    }

    None
}

fn strip_list_prefix(s: &str) -> &str {
    let s = s.trim_start();
    for prefix in ["- ", "* ", "+ ", "・", "> "] {
        if let Some(rest) = s.strip_prefix(prefix) {
            return rest.trim_start();
        }
    }
    let digit_bytes = s.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digit_bytes > 0 {
        let rest = &s[digit_bytes..];
        for sep in [". ", ") ", ".", ")", "、", "．"] {
            if let Some(after) = rest.strip_prefix(sep) {
                return after.trim_start();
            }
        }
    }
    s
}

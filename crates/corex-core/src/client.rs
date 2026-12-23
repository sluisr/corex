use std::sync::{Arc, Mutex};
use std::time::Duration;
use anyhow::{bail, Context, Result};
use futures_util::StreamExt;
use reqwest_eventsource::{Event, RequestBuilderExt};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error};

use crate::config::{Config, McpServerConfig};
use crate::reasoning_cache::ReasoningCache;
use crate::types::*;

static GLOBAL_SUDO_PASSWORD: Mutex<Option<String>> = Mutex::new(None);

pub fn get_sudo_password() -> Option<String> {
    GLOBAL_SUDO_PASSWORD.lock().ok().and_then(|g| g.clone())
}

pub fn set_sudo_password(pwd: Option<String>) {
    if let Ok(mut g) = GLOBAL_SUDO_PASSWORD.lock() {
        if let Some(mut old) = g.take() {
            // SAFETY: writing 0x00 bytes (valid UTF-8) into the String's existing buffer before drop.
            unsafe {
                for b in old.as_bytes_mut() {
                    std::ptr::write_volatile(b, 0);
                }
            }
            std::sync::atomic::compiler_fence(std::sync::atomic::Ordering::SeqCst);
        }
        *g = pwd;
    }
}

#[derive(Debug, Clone)]
pub enum StreamEvent {
    ReasoningDelta(String),
    ContentDelta(String),
    ToolCallDelta {
        index: usize,
        id: Option<String>,
        name: Option<String>,
        arguments: Option<String>,
        extra_content: Option<serde_json::Value>,
    },
    ExtraContentDelta(serde_json::Value),
    UsageUpdate(Usage),
    Completed {
        finish_reason: Option<String>,
    },
    ToolExecutionStarting {
        call_id: String,
        name: String,
        summary: String,
    },
    ToolExecutionDone {
        call_id: String,
        output: String,
    },
    AllToolsDone,
    Notice(String),
    ServerTool {
        id: String,
        done: bool,
        summary: String,
    },
    ServerToolCalls(serde_json::Value),
    Title(String),
    Compacting,
    ContextCompacted {
        compacted_messages: Vec<Message>,
        notice: String,
    },
    Error(String),
}

/// True when the provider stopped because the output hit its token limit. Tool calls from such a
/// turn may have truncated arguments (half-written files, cut commands) and must not run.
pub fn is_truncated_finish(finish_reason: Option<&str>) -> bool {
    matches!(finish_reason, Some("length" | "max_tokens" | "model_context_window_exceeded"))
}

/// True when an API error message says the request did not fit the model's context window.
/// Waits before each new attempt when a request fails for a reason that usually passes.
const RETRY_DELAYS_SECS: [u64; 3] = [3, 8, 20];

/// Longer than this, a provider's "retry after" means the quota is spent rather than a burst
/// limit, and retrying within the same request is pointless.
const MAX_RETRY_AFTER_SECS: u64 = 60;

/// Seconds from a `Retry-After` header given in seconds.
fn retry_after_header(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?.trim().parse().ok()
}

/// Seconds from a Google-style `"retryDelay": "44632s"` in an error body.
fn retry_delay_in_body(body: &str) -> Option<u64> {
    let rest = &body[body.find("\"retryDelay\"")? + 12..];
    let value = rest.split('"').nth(1)?;
    value.trim_end_matches('s').split('.').next()?.parse().ok()
}

fn rate_limit_message(provider: &str, retry_after: Option<u64>) -> String {
    match retry_after {
        Some(secs) if secs > MAX_RETRY_AFTER_SECS => {
            let wait = if secs >= 3600 {
                format!("{}h {}m", secs / 3600, secs % 3600 / 60)
            } else {
                format!("{}m", secs.div_ceil(60))
            };
            format!(
                "Quota exhausted (429 Too Many Requests) from {provider}: it asks to wait {wait} before the next request. \
                 Switch provider or model with /model, or use a paid key."
            )
        }
        _ => format!("Rate limit or quota exceeded (429 Too Many Requests) from {provider}."),
    }
}

/// True for failures worth retrying unchanged: rate limits, overloaded or briefly unavailable
/// servers, and dropped connections. Bad keys, bad requests and context overflow are not.
pub fn is_transient_error(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    if m.starts_with("quota exhausted") {
        return false;
    }
    m.contains("429")
        || m.contains("rate limit")
        || m.contains("overloaded")
        || ["(500", "(502", "(503", "(504", "(529", "code 500", "code 502", "code 503", "code 504", "code 529"]
            .iter()
            .any(|code| m.contains(code))
        || m.contains("error sending request")
        || m.contains("connection reset")
        || m.contains("connection closed")
        || m.contains("timed out")
}

pub fn is_context_overflow_error(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    [
        "maximum context length",
        "context_length_exceeded",
        "context length exceeded",
        "exceeds the context window",
        "exceed the context window",
        "prompt is too long",
        "input is too long",
        "reduce the length of the messages",
    ]
    .iter()
    .any(|needle| m.contains(needle))
}

/// What a text-only model reads where the user attached an image.
const IMAGE_OMITTED_NOTE: &str = "[The user attached an image here, but the active model cannot see images. \
It is not saved as a file, so do not search the disk for it. Tell the user to switch to a vision-capable model \
with /model (Claude, GPT-4o or Gemini) and send it again.]";

/// True when an API error message says the model does not accept image input.
pub fn is_image_rejection_error(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    [
        "image_url",
        "image input",
        "images are not supported",
        "does not support image",
        "unsupported image",
        "not support vision",
        "does not support vision",
        "not a multimodal",
        "multimodal",
        "vision is not",
        "cannot read images",
        "invalid content type",
        "unsupported content type",
        "missing mmproj",
    ]
    .iter()
    .any(|needle| m.contains(needle))
}

/// Tool result returned for every call of a truncated turn so the model re-issues it.
pub const TRUNCATED_TOOL_CALL_ERROR: &str = "Error: this tool call was NOT executed because the response hit the output token limit and its arguments may be truncated. Re-issue it, splitting large content into several smaller calls (e.g. write the file in parts or use apply_patch).";

#[derive(Clone)]
pub struct LlmClient {
    http: reqwest::Client,
    config: Arc<Mutex<Config>>,
    reasoning_cache: ReasoningCache,
    local_client: Arc<Mutex<crate::local_client::LocalLlmClient>>,
    meter: crate::pricing::UsageMeter,
    // Prompt size the API reported for the last request, and how many messages that request had.
    last_prompt: Arc<Mutex<Option<(u64, usize)>>>,
    include_global_tool_meter: bool,
    suppress_title: bool,
}

impl LlmClient {
    pub fn new(config: Config) -> Self {
        let _ = crate::engine_signature();
        let http = reqwest::Client::builder()
            // A total timeout would cut long answers mid-stream; only silence ends a request.
            .read_timeout(Duration::from_secs(300))
            .connect_timeout(Duration::from_secs(10))
            .tcp_nodelay(true)
            .tcp_keepalive(Some(Duration::from_secs(15)))
            // Expire idle pooled sockets before upstream edges (30-60s) or local interface changes
            // (e.g. bridges/VPN/Waydroid) leave stale descriptors that fail in ~13ms on reuse.
            .pool_idle_timeout(Duration::from_secs(25))
            .pool_max_idle_per_host(4)
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());

        let local_client = crate::local_client::LocalLlmClient::new(
            &config.local_llm_url,
            &config.local_llm_model,
        );

        let client = Self {
            http,
            config: Arc::new(Mutex::new(config.clone())),
            reasoning_cache: ReasoningCache::new(),
            local_client: Arc::new(Mutex::new(local_client)),
            meter: crate::pricing::UsageMeter::default(),
            last_prompt: Arc::new(Mutex::new(None)),
            include_global_tool_meter: true,
            suppress_title: false,
        };
        client.look_up_context_window(&config);
        client.prewarm_connection(&config);
        client
    }

    pub fn isolated_side_query(&self) -> Self {
        let mut cfg = self.get_config();
        cfg.deepseek_web_tools = false;
        cfg.auto_compact = false;
        if cfg.is_deepseek_endpoint() && !cfg.local_llm_enabled {
            cfg.reasoning_effort = "none".to_string();
        }
        cfg.max_output_tokens = Some(cfg.max_output_tokens.map_or(4_096, |v| v.min(4_096)));
        Self {
            http: self.http.clone(),
            config: Arc::new(Mutex::new(cfg)),
            reasoning_cache: self.reasoning_cache.clone(),
            local_client: self.local_client.clone(),
            meter: self.meter.clone(),
            last_prompt: Arc::new(Mutex::new(None)),
            include_global_tool_meter: false,
            suppress_title: true,
        }
    }

    pub fn fork_for_subagent(&self, config_override: Option<Config>) -> Self {
        let config = match config_override {
            Some(cfg) => Arc::new(Mutex::new(cfg)),
            None => self.config.clone(),
        };
        Self {
            http: self.http.clone(),
            config,
            reasoning_cache: self.reasoning_cache.clone(),
            local_client: self.local_client.clone(),
            meter: self.meter.clone(),
            last_prompt: Arc::new(Mutex::new(None)),
            include_global_tool_meter: false,
            suppress_title: true,
        }
    }

    pub fn clear_last_prompt(&self) {
        *self.last_prompt.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// Returns a clone that does not fold the process-wide DeepSeek Tool API meter into its own
    /// `spend()` / `model_spends()` totals (used by subagents so tool fees aren't double-counted).
    pub fn without_global_tool_meter(mut self) -> Self {
        self.include_global_tool_meter = false;
        self
    }

    /// Pre-warms DNS, TCP and TLS 1.3 into `self.http`'s keep-alive pool for the active cloud
    /// provider so the user's first prompt pays 0 ms of connection handshake. Skipped for local
    /// endpoints, unconfigured keys, and unit tests.
    fn prewarm_connection(&self, cfg: &Config) {
        #[cfg(test)]
        {
            let _ = cfg;
            return;
        }
        #[cfg(not(test))]
        {
            if cfg.local_llm_enabled || cfg.provider_kind() == crate::providers::ProviderKind::Local {
                return;
            }
            let (base_url, api_key) = cfg.endpoint();
            if api_key.trim().is_empty() || base_url.trim().is_empty() {
                return;
            }
            let Ok(parsed) = reqwest::Url::parse(&base_url) else {
                return;
            };
            let Some(host) = parsed.host_str() else {
                return;
            };
            let origin = match parsed.port() {
                Some(port) => format!("{}://{}:{}/", parsed.scheme(), host, port),
                None => format!("{}://{}/", parsed.scheme(), host),
            };
            let Ok(handle) = tokio::runtime::Handle::try_current() else {
                return;
            };
            let http = self.http.clone();
            handle.spawn(async move {
                // Drain/drop response cleanly so reqwest returns the warm TLS socket to the pool.
                if let Ok(resp) = http.head(&origin).timeout(Duration::from_secs(5)).send().await {
                    let _ = resp.bytes().await;
                }
            });
        }
    }

    /// Asks the provider, in the background, for the active model's window, unless something
    /// more specific already sets it. Config reads it once the answer is in.
    fn look_up_context_window(&self, cfg: &Config) {
        let kind = cfg.provider_kind();
        if kind == crate::providers::ProviderKind::Local
            || !matches!(
                cfg.model_context_window_with_source().1,
                crate::config::WindowSource::Provider | crate::config::WindowSource::Default
            )
        {
            return;
        }
        let (base_url, api_key) = cfg.endpoint();
        crate::model_info::spawn_lookup(self.http.clone(), kind, base_url, api_key, cfg.model.clone());
    }

    pub fn get_config(&self) -> Config {
        self.config.lock()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    /// Borrows `Config` under the mutex without cloning its `HashMap`s and `Vec`s.
    pub fn with_config<R>(&self, f: impl FnOnce(&Config) -> R) -> R {
        match self.config.lock() {
            Ok(g) => f(&g),
            Err(e) => f(&e.into_inner()),
        }
    }

    pub fn update_config(&self, new_config: Config) {
        let (rebuild_local, lookup_window, endpoint_changed) = if let Ok(g) = self.config.lock() {
            let rebuild = g.local_llm_url != new_config.local_llm_url
                || g.local_llm_model != new_config.local_llm_model;
            let ep_changed = g.active_provider != new_config.active_provider
                || g.base_url != new_config.base_url;
            let lookup = ep_changed
                || g.model != new_config.model
                || g.context_window_tokens != new_config.context_window_tokens;
            (rebuild, lookup, ep_changed)
        } else {
            (true, true, true)
        };
        if rebuild_local {
            let local = crate::local_client::LocalLlmClient::new(
                &new_config.local_llm_url,
                &new_config.local_llm_model,
            );
            if let Ok(mut l) = self.local_client.lock() {
                *l = local;
            }
        }
        if lookup_window {
            self.look_up_context_window(&new_config);
        }
        if endpoint_changed {
            self.prewarm_connection(&new_config);
        }
        if let Ok(mut g) = self.config.lock() {
            *g = new_config;
        }
    }

    /// Replaces the MCP server map and nothing else: no local client is rebuilt and no context
    /// window is looked up again. `/mcp reload` uses it to adopt what `settings.json` now holds.
    pub fn set_mcp_servers(&self, servers: std::collections::HashMap<String, McpServerConfig>) {
        if let Ok(mut g) = self.config.lock() {
            g.mcp_servers = servers;
        }
    }

    pub fn local_client(&self) -> crate::local_client::LocalLlmClient {
        self.local_client.lock()
            .map(|g| g.clone())
            .unwrap_or_else(|e| e.into_inner().clone())
    }

    pub fn reasoning_cache(&self) -> &ReasoningCache {
        &self.reasoning_cache
    }

    /// Heals accidental Chinese drift by asking the LLM to re-express the text in the user's conversation language dynamically.
    pub async fn heal_cjk_drift(&self, text: &str) -> anyhow::Result<String> {
        let cfg = self.get_config();
        let (base_url, api_key) = cfg.endpoint();
        if api_key.trim().is_empty() {
            anyhow::bail!("No API key configured for translation");
        }
        let prompt = format!(
            "The following response unintentionally drifted into Chinese. \
            Re-express and translate it accurately into the exact language of the user's conversation. \
            Preserve all markdown formatting, tables, bullet points, source links, and code blocks exactly. \
            Output ONLY the translation with no preamble or commentary:\n\n{}",
            text
        );
        if cfg.provider_kind() == crate::providers::ProviderKind::Anthropic {
            let trimmed_base = base_url.trim_end_matches('/');
            let url = if trimmed_base.ends_with("/v1") {
                format!("{}/messages", trimmed_base)
            } else {
                format!("{}/v1/messages", trimmed_base)
            };
            let profile = crate::anthropic::model_profile(&cfg.model);
            let mut request_body = serde_json::json!({
                "model": cfg.model,
                "max_tokens": 2048,
                "messages": [
                    {"role": "user", "content": prompt}
                ]
            });
            if profile.accepts_temperature {
                request_body["temperature"] = serde_json::json!(0.1);
            }
            let resp = self.http
                .post(&url)
                .header("x-api-key", &api_key)
                .header("anthropic-version", "2023-06-01")
                .header("Content-Type", "application/json")
                .json(&request_body)
                .timeout(Duration::from_secs(20))
                .send()
                .await?;
            let val: serde_json::Value = resp.json().await?;
            if let Some(u) = val.get("usage") {
                let input = u.get("input_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
                let cache_read = u.get("cache_read_input_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
                let cache_create = u.get("cache_creation_input_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
                let output = u.get("output_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
                let prompt_tokens = input + cache_read + cache_create;
                self.record_usage(&cfg.model, &Usage {
                    prompt_tokens,
                    completion_tokens: output,
                    total_tokens: prompt_tokens + output,
                    prompt_cache_hit_tokens: cache_read,
                    prompt_cache_miss_tokens: input + cache_create,
                });
            }
            let translated = val.get("content")
                .and_then(|c| c.as_array())
                .and_then(|arr| arr.iter().find_map(|item| item.get("text").and_then(|t| t.as_str())))
                .map(|s| s.trim().to_string())
                .ok_or_else(|| anyhow::anyhow!("Empty Anthropic translation response"))?;
            return Ok(translated);
        }
        let target_model = if cfg.is_deepseek_endpoint() { "deepseek-flash".to_string() } else { cfg.model.clone() };
        let supports_temp = crate::providers::applies_temperature(&target_model)
            && !target_model.contains("reasoner");
        let mut request_body = serde_json::json!({
            "model": target_model,
            "messages": [
                {"role": "user", "content": prompt}
            ],
            "max_tokens": 2048
        });
        if cfg.is_deepseek_endpoint() {
            request_body["thinking"] = serde_json::json!({ "type": "disabled" });
            request_body["reasoning_effort"] = serde_json::json!("none");
        }
        if supports_temp {
            request_body["temperature"] = serde_json::json!(0.1);
        }
        let url = format!("{}/chat/completions", base_url.trim_end_matches('/'));
        let resp = self.http
            .post(&url)
            .header("Authorization", format!("Bearer {}", api_key))
            .header("Content-Type", "application/json")
            .json(&request_body)
            .timeout(Duration::from_secs(20))
            .send()
            .await?;

        let val: serde_json::Value = resp.json().await?;
        if let Some(usage) = val.get("usage").and_then(|u| serde_json::from_value::<Usage>(u.clone()).ok()) {
            self.record_usage(&target_model, &usage);
        }
        let translated = val.get("choices")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("message"))
            .and_then(|m| m.get("content"))
            .and_then(|t| t.as_str())
            .map(|s| s.trim().to_string())
            .ok_or_else(|| anyhow::anyhow!("Empty translation response"))?;

        Ok(translated)
    }

    pub async fn complete_fim(
        &self,
        prefix: &str,
        suffix: &str,
        max_tokens: u32,
        cancel_token: CancellationToken,
    ) -> anyhow::Result<String> {
        let cfg = self.get_config();
        let (base_url, api_key) = cfg.endpoint();
        if api_key.trim().is_empty() {
            anyhow::bail!("API key is missing. Please set COREX_API_KEY / DEEPSEEK_API_KEY or save one with /key");
        }
        let api_model = resolve_api_model(&cfg.model, true, cfg.provider_kind());
        let trimmed = base_url.trim_end_matches('/');
        let root = trimmed.strip_suffix("/v1").unwrap_or(trimmed);
        let url = if root.ends_with("/beta") {
            format!("{}/completions", root)
        } else {
            format!("{}/beta/completions", root)
        };
        let body = serde_json::json!({
            "model": api_model,
            "prompt": prefix,
            "suffix": suffix,
            "max_tokens": max_tokens.clamp(1, 4_096),
        });
        let send_fut = self
            .http
            .post(&url)
            .header("Authorization", format!("Bearer {}", api_key))
            .header("Content-Type", "application/json")
            .json(&body)
            .timeout(Duration::from_secs(60))
            .send();
        let resp = tokio::select! {
            _ = cancel_token.cancelled() => anyhow::bail!("Cancelled"),
            res = send_fut => res?,
        };
        let status = resp.status();
        let text_body = resp.text().await.unwrap_or_default();
        if !status.is_success() {
            anyhow::bail!("DeepSeek FIM API error ({}): {}", status, text_body.trim());
        }
        let val: serde_json::Value = serde_json::from_str(&text_body)?;
        if let Some(usage) = val.get("usage").and_then(|u| serde_json::from_value::<Usage>(u.clone()).ok()) {
            self.record_usage(&api_model, &usage);
        }
        let completion = val
            .get("choices")
            .and_then(|c| c.get(0))
            .and_then(|c| c.get("text"))
            .and_then(|t| t.as_str())
            .unwrap_or_default()
            .to_string();
        Ok(completion)
    }

    /// Sanitizes message sequences to satisfy DeepSeek/OpenAI schema requirements:
    /// 1. Removes orphaned 'tool' messages not preceded by an assistant message with matching tool_calls id.
    /// 2. Ensures every assistant tool_call has a following 'tool' response.
    pub fn sanitize_tool_call_sequences(messages: &mut Vec<Message>) {
        let mut i = 0;
        while i < messages.len() {
            if messages[i].role == "tool" {
                let tool_id = messages[i].tool_call_id.as_deref().unwrap_or("");
                let mut k = i as isize - 1;
                while k >= 0 && (messages[k as usize].role == "tool" || messages[k as usize].role == "system") {
                    k -= 1;
                }

                let has_preceding_call = if k >= 0 && messages[k as usize].role == "assistant" {
                    messages[k as usize]
                        .tool_calls
                        .as_ref()
                        .map(|calls| calls.iter().any(|c| c.id == tool_id))
                        .unwrap_or(false)
                } else {
                    false
                };

                if !has_preceding_call {
                    debug!("[SANITIZER] Removing orphan tool message at index {}", i);
                    messages.remove(i);
                    continue;
                }
            }
            i += 1;
        }

        // Fill missing tool responses for any tool_calls and ensure tool messages directly follow assistant
        let mut idx = 0;
        while idx < messages.len() {
            if messages[idx].role == "assistant" {
                if let Some(ref calls) = messages[idx].tool_calls.clone() {
                    let mut following_ids = Vec::new();
                    let mut next_idx = idx + 1;
                    // Scan forward to find all tool responses belonging to this assistant turn
                    while next_idx < messages.len()
                        && messages[next_idx].role != "assistant"
                        && messages[next_idx].role != "user"
                    {
                        if messages[next_idx].role == "tool" {
                            if let Some(ref tid) = messages[next_idx].tool_call_id {
                                following_ids.push(tid.clone());
                            }
                        }
                        next_idx += 1;
                    }

                    for call in calls {
                        if !following_ids.contains(&call.id) {
                            messages.insert(
                                next_idx,
                                Message::tool_response(
                                    call.id.clone(),
                                    "Tool call was cancelled by the user.",
                                ),
                            );
                            following_ids.push(call.id.clone());
                            next_idx += 1;
                        }
                    }

                    // Strict API ordering: Ensure all tool responses for this assistant message
                    // immediately follow it, with no intervening system messages.
                    let mut insert_pos = idx + 1;
                    let mut check_pos = idx + 1;
                    while check_pos < messages.len()
                        && messages[check_pos].role != "assistant"
                        && messages[check_pos].role != "user"
                    {
                        if messages[check_pos].role == "tool" {
                            if check_pos != insert_pos {
                                let tool_msg = messages.remove(check_pos);
                                messages.insert(insert_pos, tool_msg);
                            }
                            insert_pos += 1;
                        }
                        check_pos += 1;
                    }
                    idx = check_pos - 1;
                }
            }
            idx += 1;
        }
    }

    /// True when the message carries an image.
    fn has_images(message: &Message) -> bool {
        matches!(&message.content, Some(MessageContent::Parts(parts)) if parts.iter().any(|p| p.image_url.is_some()))
    }

    /// Replaces the images of multipart messages with a short note, for models that only read text.
    ///
    /// The note says what to do, because left alone the model tends to go looking for the image on
    /// disk: the image only ever existed in memory, so there is no file to find.
    ///
    /// Such an endpoint rejects image parts outright, and since the message stays in the conversation
    /// every later request would be rejected too.
    pub fn replace_images_with_notes(messages: &mut [Message]) {
        for message in messages.iter_mut() {
            let Some(MessageContent::Parts(parts)) = &message.content else {
                continue;
            };
            if !parts.iter().any(|p| p.image_url.is_some()) {
                continue;
            }
            let text = parts
                .iter()
                .map(|p| match (&p.text, &p.image_url) {
                    (Some(text), _) => text.as_str(),
                    (None, Some(_)) => IMAGE_OMITTED_NOTE,
                    (None, None) => "",
                })
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n");
            message.content = Some(MessageContent::Text(text));
        }
    }

    /// Removes Anthropic thinking blocks stored in tool calls' `extra_content`.
    pub fn strip_anthropic_thinking(messages: &mut [Message]) {
        Self::strip_extra_key(messages, crate::anthropic::THINKING_EXTRA_KEY);
    }

    fn strip_extra_key(messages: &mut [Message], key: &str) {
        let strip = |extra: &mut Option<serde_json::Value>| {
            let now_empty = match extra.as_mut().and_then(|ec| ec.as_object_mut()) {
                Some(obj) => {
                    obj.remove(key);
                    obj.is_empty()
                }
                None => false,
            };
            if now_empty {
                *extra = None;
            }
        };
        for message in messages.iter_mut() {
            strip(&mut message.extra_content);
            for call in message.tool_calls.iter_mut().flatten() {
                strip(&mut call.extra_content);
            }
        }
    }

    /// Sanitizes tool call history for Google Gemini models:
    /// Google requires a valid cryptographic `thought_signature` on every tool_call in functionCall parts.
    /// If older turns (e.g. from previous sessions or other models like DeepSeek) lack `thought_signature`,
    /// Google rejects the entire request with 400 Bad Request ("Function call is missing a thought_signature").
    /// This method safely converts unsigned tool calls and their responses into readable text assistant turns.
    pub fn sanitize_for_google_tool_calls(messages: &mut Vec<Message>) {
        let mut i = 0;
        while i < messages.len() {
            if messages[i].role == "assistant" {
                let has_unsigned_tool_call = if let Some(ref calls) = messages[i].tool_calls {
                    calls.iter().any(|c| {
                        c.extra_content.as_ref()
                            .and_then(|ec| ec.get("google"))
                            .and_then(|g| g.get("thought_signature"))
                            .and_then(|s| s.as_str())
                            .map(|s| s.is_empty())
                            .unwrap_or(true)
                    })
                } else {
                    false
                };

                if has_unsigned_tool_call {
                    let calls = messages[i].tool_calls.take().unwrap_or_default();
                    let mut converted_text = messages[i].text_content().unwrap_or("").to_string();

                    let j = i + 1;
                    while j < messages.len() && messages[j].role == "tool" {
                        let tool_msg = messages.remove(j);
                        let tool_output = tool_msg.text_content().unwrap_or("");
                        let tool_id = tool_msg.tool_call_id.as_deref().unwrap_or("");
                        let call_name = calls.iter().find(|c| c.id == tool_id).map(|c| c.function.name.as_str()).unwrap_or("tool");
                        if !converted_text.is_empty() {
                            converted_text.push_str("\n\n");
                        }
                        converted_text.push_str(&format!("[Executed {}: {}]", call_name, tool_output.trim()));
                    }

                    if converted_text.trim().is_empty() {
                        converted_text = "[Tool calls completed]".to_string();
                    }
                    messages[i].content = Some(MessageContent::Text(converted_text));
                }
            }
            i += 1;
        }

        // Merge consecutive plain-text assistant messages created by collapsing unsigned tool turns
        // so Gemini never sees adjacent model turns without an intervening user/tool turn.
        let mut idx = 0;
        while idx + 1 < messages.len() {
            if messages[idx].role == "assistant"
                && messages[idx + 1].role == "assistant"
                && messages[idx].tool_calls.is_none()
            {
                let next_msg = messages.remove(idx + 1);
                let prev_text = messages[idx].text_content().unwrap_or("").to_string();
                let next_text = next_msg.text_content().unwrap_or("").to_string();
                let merged = match (prev_text.is_empty(), next_text.is_empty()) {
                    (false, false) => format!("{}\n\n{}", prev_text, next_text),
                    (false, true) => prev_text,
                    (true, false) => next_text,
                    (true, true) => String::new(),
                };
                messages[idx].content = Some(MessageContent::Text(merged));
                if messages[idx].tool_calls.is_none() {
                    messages[idx].tool_calls = next_msg.tool_calls;
                }
                continue;
            }
            idx += 1;
        }
    }

    /// Normalizes tools by sorting them alphabetically to guarantee 100% prefix matching
    /// for DeepSeek's KV cache pricing discount.
    pub fn sort_tools(tools: &mut [ToolDefinition]) {
        tools.sort_by(|a, b| a.function.name.cmp(&b.function.name));
    }

    /// Sorts tool definitions deterministically and removes exact name duplicates so
    /// no redundant schemas waste tokens or destabilize KV prefix caching.
    pub fn dedup_and_sort_tools(tools: &mut Vec<ToolDefinition>) {
        Self::sort_tools(tools);
        tools.dedup_by(|a, b| a.function.name == b.function.name);
    }

    /// Truncates tool response messages and background task / subagent dumps that exceed the
    /// spill threshold (`SPILL_THRESHOLD_CHARS = 30_000`), preserving both head and tail and
    /// saving the full output to `/tmp/corex-spill-...` so the model never loses the tail or path.
    const TOOL_OUTPUT_MAX_CHARS: usize = crate::spill::SPILL_THRESHOLD_CHARS;

    pub fn truncate_tool_outputs(messages: &mut [Message]) {
        for msg in messages.iter_mut() {
            let is_truncatable = if msg.role == "tool" {
                true
            } else if msg.role == "system" {
                msg.text_content().is_some_and(crate::is_runtime_notification)
            } else {
                false
            };

            if is_truncatable {
                let needs_spill = msg.text_content().is_some_and(|s| {
                    s.len() > Self::TOOL_OUTPUT_MAX_CHARS
                        && !s.contains(crate::spill::TRIM_MARKER)
                        && !s.contains("chars truncated to save tokens")
                        && s.chars().count() > Self::TOOL_OUTPUT_MAX_CHARS
                });
                if needs_spill {
                    if let Some(content) = msg.text_content().map(str::to_string) {
                        msg.content = Some(
                            crate::spill::spill_large_output("tool_output", content).into(),
                        );
                    }
                }
            }
        }
    }

    /// Estimates token count of a string using a conservative ~3 bytes/token ratio
    /// that accurately reflects source code, JSON, diffs, and multi-byte UTF-8 text.
    fn estimate_tokens(s: &str) -> usize {
        s.len().div_ceil(3)
    }

    fn estimate_json_value_bytes(v: &serde_json::Value) -> usize {
        match v {
            serde_json::Value::Null => 4,
            serde_json::Value::Bool(b) => if *b { 4 } else { 5 },
            serde_json::Value::Number(n) => n.to_string().len(),
            serde_json::Value::String(s) => s.len() + 2,
            serde_json::Value::Array(arr) => 2 + arr.iter().map(|x| Self::estimate_json_value_bytes(x) + 1).sum::<usize>(),
            serde_json::Value::Object(map) => {
                2 + map
                    .iter()
                    .map(|(k, val)| k.len() + 4 + Self::estimate_json_value_bytes(val))
                    .sum::<usize>()
            }
        }
    }

    pub fn estimate_message_tokens(m: &Message) -> usize {
        let content_toks = match &m.content {
            Some(MessageContent::Text(s)) => Self::estimate_tokens(s),
            Some(MessageContent::Parts(parts)) => parts
                .iter()
                .map(|p| {
                    let text_toks = p.text.as_deref().map(Self::estimate_tokens).unwrap_or(0);
                    let img_toks = if p.image_url.is_some() { 1024 } else { 0 };
                    text_toks + img_toks
                })
                .sum(),
            None => 0,
        };
        let reasoning_toks = m.reasoning_content.as_deref().map(Self::estimate_tokens).unwrap_or(0);
        let tool_call_toks = m
            .tool_calls
            .as_ref()
            .map(|calls| {
                calls
                    .iter()
                    .map(|c| {
                        let extra_toks = c
                            .extra_content
                            .as_ref()
                            .map(|ec| Self::estimate_json_value_bytes(ec).div_ceil(3))
                            .unwrap_or(0);
                        Self::estimate_tokens(&c.function.name)
                            + Self::estimate_tokens(&c.function.arguments)
                            + extra_toks
                            + 8
                    })
                    .sum::<usize>()
            })
            .unwrap_or(0);
        content_toks + reasoning_toks + tool_call_toks + 4 // per-message overhead
    }

    /// Rough total token estimate for a message list (prompt side only).
    pub fn estimate_messages_tokens(messages: &[Message]) -> usize {
        messages.iter().map(Self::estimate_message_tokens).sum()
    }

    /// How many messages at the end stay verbatim: up to a quarter of the prompt (capped at a
    /// quarter of the compaction threshold so an overflowed conversation still shrinks cleanly),
    /// at least 4 unless single messages are oversized, and always leaving 2 or more older
    /// messages to summarize.
    fn recent_tail_len(
        messages: &[Message],
        start: usize,
        current_tokens: usize,
        effective_threshold: usize,
    ) -> usize {
        let budget = (current_tokens / 4).min(effective_threshold / 4);
        let hard_cap = (effective_threshold / 2).max(budget);
        let mut kept = 0;
        let mut used = 0;
        for m in messages[start..].iter().rev() {
            used += Self::estimate_messages_tokens(std::slice::from_ref(m));
            if (kept >= 4 && used > budget) || (kept >= 2 && used > hard_cap) {
                break;
            }
            kept += 1;
        }
        kept.min(messages.len().saturating_sub(start + 2))
    }

    /// Maximum transcript size (in chars) sent to the summarizer model so the compaction request
    /// itself never overflows smaller (32k–128k) context windows when triggered at 100%.
    fn compaction_transcript_limit(cfg: &Config) -> usize {
        if cfg.is_deepseek_endpoint() {
            return COMPACTION_TRANSCRIPT_CHARS;
        }
        let window = cfg.context_window();
        let usable_tokens = window.saturating_sub(COMPACTION_MAX_TOKENS as usize + 4_000);
        (usable_tokens.saturating_mul(5) / 2).clamp(12_000, COMPACTION_TRANSCRIPT_CHARS)
    }

    /// The compacted turns as the summarizer reads them: every user message, what the assistant
    /// said and called, and each tool result cut to head and tail.
    pub fn compaction_transcript(slice: &[Message], prev_summary: Option<&str>, max_chars: usize) -> String {
        let earlier = prev_summary.map(|prev| format!("[EARLIER SUMMARY]\n{prev}\n\n")).unwrap_or_default();
        let max_chars = max_chars.saturating_sub(earlier.len());
        let render = |result_chars: usize| {
            let mut out = String::new();
            for m in slice {
                let text = m.display_text().unwrap_or_default();
                let text = text.trim();
                match m.role.as_str() {
                    "system" if text.contains("<CONTEXT_SUMMARY>") => {}
                    "user" if crate::tool_images::is_tool_image_message(m) => {}
                    "user" => out.push_str(&format!("[USER]\n{}\n\n", head_tail(text, 4_000))),
                    "assistant" => {
                        if !text.is_empty() {
                            out.push_str(&format!("[ASSISTANT]\n{}\n\n", head_tail(text, 3_000)));
                        }
                        for c in m.tool_calls.iter().flatten() {
                            out.push_str(&format!("[CALL] {}({})\n", c.function.name, head_tail(&c.function.arguments, 400)));
                        }
                    }
                    "tool" => out.push_str(&format!("[RESULT]\n{}\n\n", head_tail(text, result_chars))),
                    _ if !text.is_empty() => out.push_str(&format!("[NOTE]\n{}\n\n", head_tail(text, 1_500))),
                    _ => {}
                }
            }
            out
        };
        let mut transcript = render(1_500);
        if transcript.len() > max_chars {
            transcript = render(300);
        }
        if transcript.len() > max_chars {
            let mut cut = transcript.len() - max_chars;
            while !transcript.is_char_boundary(cut) {
                cut += 1;
            }
            transcript = format!("[… oldest part left out …]\n{}", &transcript[cut..]);
        }
        earlier + &transcript
    }

    /// Automatically or manually compacts older conversation turns into a dense, structured memory block.
    /// Preserves system prompt and root user prompt (anchor) and latest active turns.
    pub async fn compact_messages(
        &self,
        messages: &mut Vec<Message>,
        force: bool,
    ) -> Result<Option<String>> {
        self.compact_messages_cancellable(messages, force, None).await
    }

    /// Same as [`Self::compact_messages`], aborting any in-flight summarization request immediately
    /// when `cancel_token` fires and bounding network summarization to [`COMPACTION_TIMEOUT`].
    pub async fn compact_messages_cancellable(
        &self,
        messages: &mut Vec<Message>,
        force: bool,
        cancel_token: Option<&CancellationToken>,
    ) -> Result<Option<String>> {
        let cfg = self.get_config();
        let current_tokens = self.context_tokens(messages);

        let effective_threshold = if cfg.model.starts_with("local") {
            cfg.effective_compact_threshold().min(24_000)
        } else {
            cfg.effective_compact_threshold()
        };

        if !force && (!cfg.auto_compact || current_tokens <= effective_threshold) {
            return Ok(None);
        }

        // Preserve non-message overhead (tool definitions, MCP schemas, tokenizer ratio) reported
        // by `last_prompt` so pruning/compaction estimates never ignore schema weight.
        let pre_prune_est = Self::estimate_messages_tokens(messages);
        let non_msg_overhead = current_tokens.saturating_sub(pre_prune_est);

        let total_msgs = messages.len();
        let min_msgs = if force { 5 } else { 8 };
        let is_deepseek = cfg.is_deepseek_endpoint() && !cfg.model.starts_with("local");

        let run_standalone_prune = !is_deepseek || force || total_msgs < min_msgs;
        let prune_note = if run_standalone_prune {
            crate::context_prune::collapse_stale_browser_snapshots(messages);
            if cfg.recent_images > 0 {
                crate::context_prune::collapse_stale_inline_images(messages, cfg.recent_images);
            }
            let prune = crate::context_prune::prune_tool_results(messages);
            let post_prune_est = Self::estimate_messages_tokens(messages);
            let post_prune_tokens = non_msg_overhead + post_prune_est;
            let freed = current_tokens.saturating_sub(post_prune_tokens);
            let note = if prune.pruned > 0 {
                Some(format!(
                    "Trimmed {} oversized tool result(s), freeing ~{} tokens.",
                    prune.pruned, freed
                ))
            } else if freed > 0 {
                Some(format!(
                    "Collapsed stale browser snapshots/images, freeing ~{} tokens.",
                    freed
                ))
            } else {
                None
            };
            let prune_relief_target = effective_threshold - effective_threshold / 8;
            if !force && note.is_some() && post_prune_tokens <= prune_relief_target {
                *self.last_prompt.lock().unwrap_or_else(|e| e.into_inner()) = None;
                return Ok(note);
            }
            note
        } else {
            None
        };

        if total_msgs < min_msgs {
            if prune_note.is_some() {
                *self.last_prompt.lock().unwrap_or_else(|e| e.into_inner()) = None;
            }
            return Ok(prune_note);
        }

        if !run_standalone_prune {
            crate::context_prune::collapse_stale_browser_snapshots(messages);
            if cfg.recent_images > 0 {
                crate::context_prune::collapse_stale_inline_images(messages, cfg.recent_images);
            }
        }

        // Root user prompt anchor (first non-system message).
        let first_non_system = messages.iter().position(|m| m.role != "system").unwrap_or(0);

        // Locate the last real user message (active directive that initiated the current work),
        // skipping synthetic tool-image or task-report user messages.
        let last_user_idx = messages.iter().rposition(|m| {
            m.role == "user"
                && !crate::tool_images::is_tool_image_message(m)
                && !m.text_content().is_some_and(crate::is_runtime_notification)
        });

        // Kept verbatim: the system prompt, the root prompt, a recent tail of up to a quarter of the
        // threshold, and the active user directive even when it falls inside the compacted range.
        let middle_start = first_non_system + 1;
        let tail_len = Self::recent_tail_len(messages, middle_start, current_tokens, effective_threshold);
        if tail_len == 0 {
            if prune_note.is_some() {
                *self.last_prompt.lock().unwrap_or_else(|e| e.into_inner()) = None;
            }
            return Ok(prune_note);
        }
        let mut split_at = total_msgs - tail_len;
        while split_at > middle_start && messages[split_at].role == "tool" {
            split_at -= 1;
        }
        if split_at.saturating_sub(middle_start) < 2 {
            if prune_note.is_some() {
                *self.last_prompt.lock().unwrap_or_else(|e| e.into_inner()) = None;
            }
            return Ok(prune_note);
        }
        let kept_directive = last_user_idx.filter(|&i| (middle_start..split_at).contains(&i));
        let compacted: Vec<Message> = messages[middle_start..split_at]
            .iter()
            .enumerate()
            .filter(|(i, _)| Some(middle_start + i) != kept_directive)
            .map(|(_, m)| m.clone())
            .collect();
        let older_slice = compacted.as_slice();
        let older_count = older_slice.len();

        // Extract intermediate user requests, tool actions, and errors
        let mut user_requests = Vec::new();
        let mut tool_actions = Vec::new();
        let mut assistant_notes = Vec::new();
        let mut prev_summary: Option<String> = None;

        for m in older_slice {
            // A prompt that carries images is multipart: `display_text` keeps the user's words.
            let full_text = m.display_text();
            let text = full_text.as_deref().unwrap_or("").trim();
            if m.role == "system" && text.contains("<CONTEXT_SUMMARY>") {
                prev_summary = Some(text.to_string());
                continue;
            }

            if m.role == "user" {
                if !text.is_empty() && !crate::tool_images::is_tool_image_message(m) {
                    user_requests.push(crate::types::truncate_ellipsis(text, 500));
                }
            } else if m.role == "assistant" {
                if !text.is_empty() {
                    assistant_notes.push(crate::types::truncate_ellipsis(text, 300));
                }
                if let Some(ref calls) = m.tool_calls {
                    for c in calls {
                        let short_args = crate::types::truncate_ellipsis(&c.function.arguments, 160);
                        tool_actions.push(format!("{}({})", c.function.name, short_args));
                    }
                }
            } else if m.role == "tool" && (text.starts_with("Error") || text.contains("failed") || text.contains("error:")) {
                let err_snip = crate::types::truncate_ellipsis(text, 160);
                tool_actions.push(format!("Tool result error: {}", err_snip));
            }
        }

        // Anti-thrashing guard: when uncompactable anchors + tool schemas already hold the prompt
        // near 80%–95%, avoid re-summarizing `<CONTEXT_SUMMARY>` on every single turn unless new
        // intermediate turns hold meaningful tokens (at least 10% of the threshold, min 2k).
        if !force && prev_summary.is_some() {
            let reclaimable: usize = older_slice
                .iter()
                .filter(|m| {
                    !(m.role == "system"
                        && m.text_content().is_some_and(|t| t.contains("<CONTEXT_SUMMARY>")))
                })
                .map(Self::estimate_message_tokens)
                .sum();
            let min_worthwhile = (effective_threshold / 10).max(2_000);
            if reclaimable < min_worthwhile {
                if prune_note.is_some() {
                    *self.last_prompt.lock().unwrap_or_else(|e| e.into_inner()) = None;
                }
                return Ok(prune_note);
            }
        }

        if cancel_token.is_some_and(|c| c.is_cancelled()) {
            bail!("Request cancelled by user");
        }

        let mut summary_opt: Option<String> = None;

        // 1. If local SLM is enabled, try local compaction first with a bounded transcript & timeout
        if cfg.local_llm_enabled {
            let local_digest = Self::compaction_transcript(
                older_slice,
                prev_summary.as_deref(),
                LOCAL_COMPACTION_TRANSCRIPT_CHARS,
            );
            let local_client = self.local_client();
            let local_fut = tokio::time::timeout(
                Duration::from_secs(25),
                local_client.compact_conversation(&local_digest),
            );
            let local_res = match cancel_token {
                Some(ct) => tokio::select! {
                    _ = ct.cancelled() => bail!("Request cancelled by user"),
                    r = local_fut => r,
                },
                None => local_fut.await,
            };
            if let Ok(Ok(local_summary)) = local_res {
                if !local_summary.trim().is_empty() {
                    summary_opt = Some(local_summary.trim().to_string());
                }
            }
        }

        // 2. If no local SLM (and not running a local-only model), try calling Cloud API for semantic summary
        let (ep_base_url, ep_api_key) = cfg.endpoint();
        if summary_opt.is_none()
            && !cfg.local_llm_enabled
            && !cfg.model.starts_with("local")
            && !ep_api_key.trim().is_empty()
        {
            let summary_system = COMPACTION_PROMPT;
            let max_transcript_chars = Self::compaction_transcript_limit(&cfg);
            let digest = Self::compaction_transcript(older_slice, prev_summary.as_deref(), max_transcript_chars);
            let cloud_fut = async {
                let provider_kind = cfg.provider_kind();
                let raw_target_model = cfg.effective_compact_model();
                let target_model = resolve_api_model(&raw_target_model, cfg.is_deepseek_endpoint(), provider_kind);
                if provider_kind == crate::providers::ProviderKind::Anthropic {
                    let trimmed_base = ep_base_url.trim_end_matches('/');
                    let url = if trimmed_base.ends_with("/v1") {
                        format!("{}/messages", trimmed_base)
                    } else {
                        format!("{}/v1/messages", trimmed_base)
                    };
                    let profile = crate::anthropic::model_profile(&target_model);
                    let mut request_body = serde_json::json!({
                        "model": target_model,
                        "max_tokens": COMPACTION_MAX_TOKENS,
                        "system": summary_system,
                        "messages": [
                            {"role": "user", "content": digest}
                        ]
                    });
                    if profile.accepts_temperature {
                        request_body["temperature"] = serde_json::json!(0.3);
                    }
                    if let Ok(resp) = self.http
                        .post(&url)
                        .header("x-api-key", &ep_api_key)
                        .header("anthropic-version", "2023-06-01")
                        .header("Content-Type", "application/json")
                        .json(&request_body)
                        .send()
                        .await
                    {
                        if let Ok(json_resp) = resp.json::<serde_json::Value>().await {
                            if let Some(u) = json_resp.get("usage") {
                                let field = |k: &str| u.get(k).and_then(|v| v.as_u64()).unwrap_or(0);
                                let hit = field("cache_read_input_tokens");
                                let miss = field("input_tokens") + field("cache_creation_input_tokens");
                                let out = field("output_tokens");
                                self.record_usage(&target_model, &Usage {
                                    prompt_tokens: hit + miss,
                                    prompt_cache_hit_tokens: hit,
                                    prompt_cache_miss_tokens: miss,
                                    completion_tokens: out,
                                    total_tokens: hit + miss + out,
                                });
                            }
                            let truncated = json_resp.get("stop_reason").and_then(|r| r.as_str()) == Some("max_tokens");
                            if let Some(text) = json_resp
                                .get("content")
                                .filter(|_| !truncated)
                                .and_then(|c| c.as_array())
                                .and_then(|arr| arr.iter().find_map(|item| item.get("text").and_then(|t| t.as_str())))
                            {
                                return Some(text.trim().to_string());
                            }
                        }
                    }
                    None
                } else if crate::responses_api::uses_responses_api(provider_kind, &target_model) {
                    let url = crate::responses_api::responses_url(&ep_base_url);
                    let request_body = serde_json::json!({
                        "model": target_model,
                        "instructions": summary_system,
                        "input": [{
                            "role": "user",
                            "content": [{"type": "input_text", "text": digest}]
                        }],
                        "max_output_tokens": COMPACTION_MAX_TOKENS,
                        "stream": false
                    });
                    if let Ok(resp) = self.http
                        .post(&url)
                        .header("Authorization", format!("Bearer {}", ep_api_key))
                        .header("Content-Type", "application/json")
                        .json(&request_body)
                        .send()
                        .await
                    {
                        if let Ok(json_resp) = resp.json::<serde_json::Value>().await {
                            if let Some(u) = json_resp.get("usage") {
                                let input = u.get("input_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
                                let cached = u
                                    .get("input_tokens_details")
                                    .and_then(|d| d.get("cached_tokens"))
                                    .and_then(|v| v.as_u64())
                                    .unwrap_or(0);
                                let out = u.get("output_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
                                self.record_usage(&target_model, &Usage {
                                    prompt_tokens: input,
                                    prompt_cache_hit_tokens: cached,
                                    prompt_cache_miss_tokens: input.saturating_sub(cached),
                                    completion_tokens: out,
                                    total_tokens: input + out,
                                });
                            }
                            let incomplete = json_resp.get("status").and_then(|s| s.as_str()) == Some("incomplete");
                            if !incomplete {
                                if let Some(text) = json_resp.get("output_text").and_then(|t| t.as_str()).filter(|s| !s.trim().is_empty()) {
                                    return Some(text.trim().to_string());
                                }
                                if let Some(outputs) = json_resp.get("output").and_then(|o| o.as_array()) {
                                    let joined: String = outputs
                                        .iter()
                                        .filter_map(|item| item.get("content").and_then(|c| c.as_array()))
                                        .flatten()
                                        .filter_map(|part| part.get("text").and_then(|t| t.as_str()))
                                        .collect::<Vec<_>>()
                                        .join("");
                                    if !joined.trim().is_empty() {
                                        return Some(joined.trim().to_string());
                                    }
                                }
                            }
                        }
                    }
                    None
                } else {
                    let supports_temp = crate::providers::applies_temperature(&target_model)
                        && !target_model.contains("reasoner");
                    let mut request_body = serde_json::json!({
                        "model": target_model,
                        "messages": [
                            {"role": "system", "content": summary_system},
                            {"role": "user", "content": digest}
                        ],
                        "max_tokens": COMPACTION_MAX_TOKENS
                    });
                    // DeepSeek thinks by default, and the reasoning would eat the summary's token budget.
                    if cfg.is_deepseek_endpoint() {
                        request_body["thinking"] = serde_json::json!({"type": "disabled"});
                    }
                    if supports_temp {
                        request_body["temperature"] = serde_json::json!(0.3);
                    }

                    let url = format!("{}/chat/completions", ep_base_url.trim_end_matches('/'));
                    if let Ok(resp) = self.http
                        .post(&url)
                        .header("Authorization", format!("Bearer {}", ep_api_key))
                        .header("Content-Type", "application/json")
                        .json(&request_body)
                        .send()
                        .await
                    {
                        if let Ok(json_resp) = resp.json::<serde_json::Value>().await {
                            if let Some(usage) = json_resp.get("usage").and_then(|u| serde_json::from_value::<Usage>(u.clone()).ok()) {
                                self.record_usage(&target_model, &usage);
                            }
                            let choice = json_resp.get("choices").and_then(|c| c.get(0));
                            let truncated = choice.and_then(|c| c.get("finish_reason")).and_then(|r| r.as_str()) == Some("length");
                            if let Some(text) = choice
                                .filter(|_| !truncated)
                                .and_then(|c| c.get("message"))
                                .and_then(|m| m.get("content"))
                                .and_then(|t| t.as_str())
                            {
                                return Some(text.trim().to_string());
                            }
                        }
                    }
                    None
                }
            };
            let timed_cloud = tokio::time::timeout(COMPACTION_TIMEOUT, cloud_fut);
            let cloud_res = match cancel_token {
                Some(ct) => tokio::select! {
                    _ = ct.cancelled() => bail!("Request cancelled by user"),
                    r = timed_cloud => r,
                },
                None => timed_cloud.await,
            };
            if let Ok(found) = cloud_res {
                summary_opt = found;
            }
        }
        summary_opt = summary_opt.filter(|s| !s.trim().is_empty());

        // 3. Fallback: structured deterministic extractive summary
        let summary_text = summary_opt.unwrap_or_else(|| {
            let mut parts = Vec::new();
            if let Some(ref prev) = prev_summary {
                parts.push(format!("## Previous Compacted History:\n{}", prev));
            }
            if !user_requests.is_empty() {
                parts.push(format!(
                    "## User Directives in Compacted Turns:\n{}",
                    user_requests.iter().map(|u| format!("- {}", u)).collect::<Vec<_>>().join("\n")
                ));
            }
            if !tool_actions.is_empty() {
                parts.push(format!(
                    "## Touched Files & Actions:\n{}",
                    tool_actions.iter().rev().take(40).rev().map(|a| format!("- {}", a)).collect::<Vec<_>>().join("\n")
                ));
            }
            if !assistant_notes.is_empty() {
                parts.push(format!(
                    "## What the Assistant Said Last:\n{}",
                    assistant_notes.iter().rev().take(10).rev().map(|a| format!("- {}", a)).collect::<Vec<_>>().join("\n")
                ));
            }
            if parts.is_empty() {
                parts.push("Intermediate conversation history compacted to conserve context window.".to_string());
            }
            parts.join("\n\n")
        });

        let compacted_content = format!(
            "<CONTEXT_SUMMARY>\nThe following is a structured memory compaction of {} intermediate turns to fit within the context window:\n\n{}\n</CONTEXT_SUMMARY>",
            older_count,
            summary_text.trim()
        );

        let directive = kept_directive.map(|i| messages[i].clone());
        messages.splice(
            middle_start..split_at,
            directive.into_iter().chain(std::iter::once(Message::system(compacted_content))),
        );

        *self.last_prompt.lock().unwrap_or_else(|e| e.into_inner()) = None;
        let new_tokens = non_msg_overhead + Self::estimate_messages_tokens(messages);
        let saved_tokens = current_tokens.saturating_sub(new_tokens);
        let notice = if force {
            format!(
                "Context compacted: preserved initial user prompt + active window (saved ~{} tokens).",
                saved_tokens
            )
        } else {
            format!(
                "Context compacted at ~{} tokens (auto-compact limit {}): preserved initial user prompt + active window (saved ~{} tokens). Change it with /context-limit, or turn it off with `auto_compact: false` in ~/.corex/settings.json.",
                current_tokens, effective_threshold, saved_tokens
            )
        };

        Ok(Some(notice))
    }

    /// If the estimated prompt token count is above the threshold, drop the oldest
    /// intermediate messages (preserving system prompt, root user prompt when possible,
    /// and atomic tool-call groups) until we are back under the limit.
    const LOCAL_HISTORY_TOKEN_LIMIT: usize = 24_000;

    pub fn cap_history_with_limit(messages: &mut Vec<Message>, token_limit: usize) {
        let _ = Self::cap_history_with_hysteresis(messages, token_limit);
    }

    fn cap_history_with_hysteresis(messages: &mut Vec<Message>, token_limit: usize) -> usize {
        let initial_tokens = Self::estimate_messages_tokens(messages);
        let mut current_tokens = initial_tokens;
        if current_tokens <= token_limit {
            return 0;
        }
        let target_tokens = (token_limit.saturating_mul(70) / 100)
            .max(1_024)
            .min(token_limit);

        let first_non_system = messages
            .iter()
            .position(|m| m.role != "system")
            .unwrap_or(messages.len());

        // Prefer dropping after the root user anchor (first_non_system + 1) while there are enough turns;
        // fall back to first_non_system only if the anchor itself makes history exceed the limit.
        while messages.len() > first_non_system + 2 && current_tokens > target_tokens {
            let last_user_idx = messages.iter().rposition(|m| {
                m.role == "user"
                    && !crate::tool_images::is_tool_image_message(m)
                    && !m.text_content().is_some_and(crate::is_runtime_notification)
            });
            let mut drop_idx = if messages.len() > first_non_system + 3 {
                first_non_system + 1
            } else {
                first_non_system
            };

            let protected = |i: usize, m: &Message| {
                Some(i) == last_user_idx
                    || (m.role == "system" && m.text_content().is_some_and(|t| t.contains("<CONTEXT_SUMMARY>")))
            };
            while drop_idx + 1 < messages.len() && protected(drop_idx, &messages[drop_idx]) {
                drop_idx += 1;
            }
            if protected(drop_idx, &messages[drop_idx]) {
                break;
            }

            if drop_idx >= messages.len() {
                break;
            }

            let removed = messages.remove(drop_idx);
            current_tokens = current_tokens.saturating_sub(Self::estimate_message_tokens(&removed));
            // If we removed an assistant message with tool calls, also remove its immediate tool responses
            if removed.role == "assistant" && removed.tool_calls.is_some() {
                while drop_idx < messages.len() && messages[drop_idx].role == "tool" {
                    let removed_tool = messages.remove(drop_idx);
                    current_tokens = current_tokens.saturating_sub(Self::estimate_message_tokens(&removed_tool));
                }
            }
        }

        let freed = initial_tokens.saturating_sub(current_tokens);
        debug!(
            "[HISTORY] Capped history to limit {} (hysteresis target {}). Estimated tokens now: {} (freed ~{})",
            token_limit,
            target_tokens,
            current_tokens,
            freed
        );
        freed
    }

    pub fn spend(&self) -> crate::pricing::Spend {
        let mut total = self.meter.spend();
        if self.include_global_tool_meter {
            total.merge_from(&crate::pricing::global_tool_meter().spend());
        }
        total
    }

    pub fn model_spends(&self) -> Vec<crate::pricing::ModelSpend> {
        let mut list = self.meter.model_spends();
        if self.include_global_tool_meter {
            for extra in crate::pricing::global_tool_meter().model_spends() {
                if let Some(existing) = list.iter_mut().find(|m| m.label == extra.label) {
                    existing.requests += extra.requests;
                    existing.spend.merge_from(&extra.spend);
                } else {
                    list.push(extra);
                }
            }
        }
        list
    }

    fn record_usage_for(&self, cfg: &Config, model: &str, usage: &Usage) {
        let label = if model == cfg.model {
            crate::pricing::model_display_label(cfg)
        } else {
            let mut effective_cfg = cfg.clone();
            effective_cfg.model = model.to_string();
            crate::pricing::model_display_label(&effective_cfg)
        };
        self.meter
            .record_for(&label, usage, crate::pricing::rates_for(cfg, model));
    }

    fn record_usage(&self, model: &str, usage: &Usage) {
        let cfg = self.get_config();
        self.record_usage_for(&cfg, model, usage);
    }

    fn note_prompt_size(&self, usage: &Usage, sent_messages: usize) {
        if usage.prompt_tokens > 0 {
            *self.last_prompt.lock().unwrap_or_else(|e| e.into_inner()) = Some((usage.prompt_tokens, sent_messages));
        }
    }

    pub fn context_tokens(&self, messages: &[Message]) -> usize {
        match *self.last_prompt.lock().unwrap_or_else(|e| e.into_inner()) {
            Some((tokens, len)) if len <= messages.len() => {
                tokens as usize + Self::estimate_messages_tokens(&messages[len..])
            }
            _ => Self::estimate_messages_tokens(messages),
        }
    }

    pub async fn stream_chat(
        &self,
        mut messages: Vec<Message>,
        tools: Option<Vec<ToolDefinition>>,
        cancel_token: CancellationToken,
    ) -> Result<mpsc::Receiver<StreamEvent>> {
        // Compact once before retries so transient errors never bill multiple compactions.
        let cfg = self.get_config();
        let is_local_model = cfg.model.starts_with("local");
        let mut pre_compact_event: Option<StreamEvent> = None;

        if is_local_model {
            let local_client = self.local_client();
            if !local_client.ensure_healthy().await {
                let err_msg = format!(
                    "Local LLM not reachable at {}. Start your llama-server/Ollama or switch model with /model.",
                    cfg.local_llm_url
                );
                let (tx, rx) = mpsc::channel::<StreamEvent>(1);
                tokio::spawn(async move {
                    let _ = tx.send(StreamEvent::Error(err_msg)).await;
                });
                return Ok(rx);
            }
            let compact_notice = match self
                .compact_messages_cancellable(&mut messages, false, Some(&cancel_token))
                .await
            {
                Ok(n) => n,
                Err(e) if cancel_token.is_cancelled() => return Err(e),
                Err(_) => None,
            };
            Self::sanitize_tool_call_sequences(&mut messages);
            let freed_by_cap = Self::cap_history_with_hysteresis(&mut messages, Self::LOCAL_HISTORY_TOKEN_LIMIT);
            if freed_by_cap > 0 {
                Self::sanitize_tool_call_sequences(&mut messages);
                self.clear_last_prompt();
            }
            if let Some(notice) = compact_notice.or_else(|| {
                (freed_by_cap > 0).then(|| {
                    format!(
                        "Trimmed oldest turns to stay within the local history cap (freed ~{} tokens).",
                        freed_by_cap
                    )
                })
            }) {
                let compacted_messages = if messages.len() > 1 { messages[1..].to_vec() } else { Vec::new() };
                pre_compact_event = Some(StreamEvent::ContextCompacted { compacted_messages, notice });
            }
        } else {
            let (_, api_key) = cfg.endpoint();
            let is_deepseek = cfg.is_deepseek_endpoint();
            if api_key.is_empty() {
                crate::forensic::ForensicLogger::log_error("stream_chat", "Missing API key in Config");
                if is_deepseek {
                    bail!("API key is missing. Please set COREX_API_KEY / DEEPSEEK_API_KEY or save one with /key");
                } else {
                    bail!(
                        "API key for provider '{}' is missing. Export its API key environment variable (see /model) or switch provider.",
                        cfg.active_provider.as_deref().unwrap_or("?")
                    );
                }
            }
            let compact_notice = match self
                .compact_messages_cancellable(&mut messages, false, Some(&cancel_token))
                .await
            {
                Ok(n) => n,
                Err(e) if cancel_token.is_cancelled() => return Err(e),
                Err(_) => None,
            };
            Self::sanitize_tool_call_sequences(&mut messages);
            let freed_by_cap = Self::cap_history_with_hysteresis(&mut messages, cfg.effective_history_limit());
            if freed_by_cap > 0 {
                Self::sanitize_tool_call_sequences(&mut messages);
                self.clear_last_prompt();
            }
            if let Some(notice) = compact_notice.or_else(|| {
                (freed_by_cap > 0).then(|| {
                    format!(
                        "Trimmed oldest turns to stay within the history cap (freed ~{} tokens).",
                        freed_by_cap
                    )
                })
            }) {
                let compacted_messages = if messages.len() > 1 { messages[1..].to_vec() } else { Vec::new() };
                pre_compact_event = Some(StreamEvent::ContextCompacted { compacted_messages, notice });
            }
        }

        // Look at the first real event. Rejections (context overflow, rate limits, overloaded
        // servers) arrive before any content, so this is the one moment where retrying is
        // invisible to the consumer: nothing has been shown or run yet.
        let mut notices = Vec::new();
        let mut attempt = 0;
        let (mut rx, mut prefix, first) = loop {
            let mut rx = self
                .stream_chat_once(messages.clone(), tools.clone(), cancel_token.clone())
                .await?;
            let mut prefix = Vec::new();
            let first = loop {
                match rx.recv().await {
                    Some(ev @ StreamEvent::ContextCompacted { .. }) => prefix.push(ev),
                    other => break other,
                }
            };
            let transient = match &first {
                Some(StreamEvent::Error(m)) if is_transient_error(m) => Some(m.clone()),
                _ => None,
            };
            match (transient, RETRY_DELAYS_SECS.get(attempt)) {
                (Some(reason), Some(&delay)) if !cancel_token.is_cancelled() => {
                    attempt += 1;
                    notices.push(StreamEvent::Notice(format!(
                        "{} Retried after {}s (attempt {}/{}).",
                        reason.trim_end_matches('.'),
                        delay,
                        attempt + 1,
                        RETRY_DELAYS_SECS.len() + 1
                    )));
                    tokio::select! {
                        _ = tokio::time::sleep(std::time::Duration::from_secs(delay)) => {}
                        _ = cancel_token.cancelled() => break (rx, prefix, first),
                    }
                }
                _ => break (rx, prefix, first),
            }
        };
        if let Some(ev) = pre_compact_event {
            prefix.insert(0, ev);
        }
        prefix.splice(0..0, notices);
        let overflow = matches!(&first, Some(StreamEvent::Error(m)) if is_context_overflow_error(m));
        let image_rejected = matches!(&first, Some(StreamEvent::Error(m)) if is_image_rejection_error(m))
            && messages.iter().any(Self::has_images);

        let (tx, out) = mpsc::channel::<StreamEvent>(100);
        let sent_messages = prefix
            .iter()
            .rev()
            .find_map(|ev| match ev {
                StreamEvent::ContextCompacted { compacted_messages, .. } => {
                    Some(compacted_messages.len() + 1)
                }
                _ => None,
            })
            .unwrap_or(messages.len());
        // Snapshot the config that served this request so switching models mid-stream
        // never attributes this turn's usage or cost to the newly selected model.
        let req_cfg = self.get_config();
        if overflow {
            let mut retry_messages = messages;
            let client = self.clone();
            tokio::spawn(async move {
                let _ = tx.send(StreamEvent::Compacting).await;
                let before_est = Self::estimate_messages_tokens(&retry_messages);
                let mut notice_opt = match client
                    .compact_messages_cancellable(&mut retry_messages, true, Some(&cancel_token))
                    .await
                {
                    Ok(n) => n,
                    Err(e) => {
                        let _ = tx.send(StreamEvent::Error(e.to_string())).await;
                        return;
                    }
                };

                // If history had too few turns to summarize or kept anchors/tail still hold >85%
                // of the overflowed payload, shed oversized tool outputs and oldest turns directly
                // so the retry does not hit the exact same 100% wall.
                let after_compact_est = Self::estimate_messages_tokens(&retry_messages);
                if notice_opt.is_none() || after_compact_est > before_est.saturating_mul(85) / 100 {
                    Self::truncate_tool_outputs(&mut retry_messages);
                    let emergency_cap = (before_est.saturating_mul(70) / 100).max(1_024);
                    Self::cap_history_with_limit(&mut retry_messages, emergency_cap);
                    Self::sanitize_tool_call_sequences(&mut retry_messages);
                    let after_cap_est = Self::estimate_messages_tokens(&retry_messages);
                    if notice_opt.is_none() && after_cap_est < before_est {
                        *client.last_prompt.lock().unwrap_or_else(|e| e.into_inner()) = None;
                        notice_opt = Some(format!(
                            "Dropped oldest turns to fit the context window (saved ~{} tokens).",
                            before_est.saturating_sub(after_cap_est)
                        ));
                    }
                }

                let Some(notice) = notice_opt else {
                    for ev in prefix {
                        if tx.send(ev).await.is_err() {
                            return;
                        }
                    }
                    if let Some(ev) = first {
                        let _ = tx.send(ev).await;
                    }
                    return;
                };

                let compacted_session = if retry_messages.len() > 1 {
                    retry_messages[1..].to_vec()
                } else {
                    Vec::new()
                };
                let retry_sent = retry_messages.len();
                let mut retry_rx = match client
                    .stream_chat_once(retry_messages, tools, cancel_token)
                    .await
                {
                    Ok(rx) => rx,
                    Err(e) => {
                        let _ = tx.send(StreamEvent::Error(e.to_string())).await;
                        return;
                    }
                };
                let notice = format!("The request exceeded the model's context window. {} Retrying.", notice);
                let _ = tx
                    .send(StreamEvent::ContextCompacted { compacted_messages: compacted_session, notice })
                    .await;
                while let Some(ev) = retry_rx.recv().await {
                    if let StreamEvent::UsageUpdate(ref usage) = ev {
                        client.record_usage_for(&req_cfg, &req_cfg.model, usage);
                        client.note_prompt_size(usage, retry_sent);
                    }
                    if tx.send(ev).await.is_err() {
                        break;
                    }
                }
            });
            return Ok(out);
        } else if image_rejected {
            // The model does not take images after all. Send the same conversation with a note in
            // place of each image; the session keeps the images for a model that can see them.
            let mut retry_messages = messages;
            Self::replace_images_with_notes(&mut retry_messages);
            let retry_sent = retry_messages.len();
            let mut retry_rx = self.stream_chat_once(retry_messages, tools, cancel_token).await?;
            let notice = "The active model rejected the image, so it was sent as a note. \
                          Switch with /model to one that can see images."
                .to_string();
            let client = self.clone();
            tokio::spawn(async move {
                let _ = tx.send(StreamEvent::Notice(notice)).await;
                while let Some(ev) = retry_rx.recv().await {
                    if let StreamEvent::UsageUpdate(ref usage) = ev {
                        client.record_usage_for(&req_cfg, &req_cfg.model, usage);
                        client.note_prompt_size(usage, retry_sent);
                    }
                    if tx.send(ev).await.is_err() {
                        break;
                    }
                }
            });
            return Ok(out);
        }

        let client = self.clone();
        tokio::spawn(async move {
            for ev in prefix {
                if tx.send(ev).await.is_err() {
                    return;
                }
            }
            if let Some(ev) = first {
                if let StreamEvent::UsageUpdate(ref usage) = ev {
                    client.record_usage_for(&req_cfg, &req_cfg.model, usage);
                    client.note_prompt_size(usage, sent_messages);
                }
                if tx.send(ev).await.is_err() {
                    return;
                }
            }
            while let Some(ev) = rx.recv().await {
                if let StreamEvent::UsageUpdate(ref usage) = ev {
                    client.record_usage_for(&req_cfg, &req_cfg.model, usage);
                    client.note_prompt_size(usage, sent_messages);
                }
                if tx.send(ev).await.is_err() {
                    break;
                }
            }
        });
        Ok(out)
    }

    async fn stream_chat_once(
        &self,
        mut messages: Vec<Message>,
        mut tools: Option<Vec<ToolDefinition>>,
        cancel_token: CancellationToken,
    ) -> Result<mpsc::Receiver<StreamEvent>> {
        let cfg = self.get_config();
        if let Some(ref mut t_list) = tools {
            Self::dedup_and_sort_tools(t_list);
        }

        let is_local_model = cfg.model.starts_with("local");

        if is_local_model {
            let local_client = self.local_client();
            if local_client.ensure_healthy().await {
                Self::sanitize_tool_call_sequences(&mut messages);
                crate::context_prune::collapse_stale_browser_snapshots(&mut messages);
                if cfg.recent_images > 0 {
                    crate::context_prune::collapse_stale_inline_images(&mut messages, cfg.recent_images);
                }
                Self::truncate_tool_outputs(&mut messages);
                if !cfg.can_see_images() {
                    Self::replace_images_with_notes(&mut messages);
                }
                crate::language::sanitize_messages_cjk_drift(&mut messages);
                Self::strip_extra_key(&mut messages, crate::deepseek_reminder::REMINDER_DATE_EXTRA_KEY);

                crate::forensic::ForensicLogger::log_event(
                    "LOCAL_LLM",
                    "STANDALONE_OFFLINE",
                    "Routing request to local LLM endpoint.",
                );
                return local_client.stream_chat(messages, tools, cancel_token).await;
            } else {
                let err_msg = format!(
                    "Local LLM not reachable at {}. Start your llama-server/Ollama or switch model with /model.",
                    cfg.local_llm_url
                );
                let (tx, rx) = mpsc::channel::<StreamEvent>(1);
                tokio::spawn(async move {
                    let _ = tx.send(StreamEvent::Error(err_msg)).await;
                });
                return Ok(rx);
            }
        }

        let (endpoint_url, api_key_owned) = cfg.endpoint();
        let api_key = &api_key_owned;
        let is_deepseek = cfg.is_deepseek_endpoint();
        // API key check
        if api_key.is_empty() {
            crate::forensic::ForensicLogger::log_error("stream_chat", "Missing API key in Config");
            if is_deepseek {
                bail!("API key is missing. Please set COREX_API_KEY / DEEPSEEK_API_KEY or save one with /key");
            } else {
                bail!(
                    "API key for provider '{}' is missing. Export its API key environment variable (see /model) or switch provider.",
                    cfg.active_provider.as_deref().unwrap_or("?")
                );
            }
        }

        let auto_compact_event: Option<(Vec<Message>, String)> = None;
        Self::sanitize_tool_call_sequences(&mut messages);
        if cfg.provider_kind() == crate::providers::ProviderKind::Google {
            Self::sanitize_for_google_tool_calls(&mut messages);
            if let Some(ref mut defs) = tools {
                Self::sanitize_tools_for_google(defs);
            }
        }
        if !is_deepseek {
            // Mutating older tool outputs in-place on every wire turn invalidates DeepSeek's prefix
            // KV cache (50x miss penalty); on DeepSeek, stale browser snapshots are collapsed only
            // when `compact_messages_cancellable` actually runs.
            crate::context_prune::collapse_stale_browser_snapshots(&mut messages);
        }
        Self::truncate_tool_outputs(&mut messages);
        crate::language::sanitize_messages_cjk_drift(&mut messages);

        // Strip legacy recency anchors spliced onto trailing tool outputs by older builds
        // before applying a fresh standalone anchor.
        crate::language::sanitize_messages_recency_anchor(&mut messages);

        // Re-anchor the conversation language at the tail of the context window as a
        // standalone message (never spliced into untrusted tool payloads) for third-party
        // hosted DeepSeek endpoints (Azure/OpenRouter) that lack `latest_reminder`.
        // Skip on native DeepSeek (`is_deepseek`), where transient trailing system messages
        // shift between sub-turns and break Disk KV Cache prefix reuse (50x miss penalty).
        if !is_deepseek && cfg.model.to_ascii_lowercase().contains("deepseek") {
            crate::language::apply_recency_anchor(&mut messages);
        }

        let provider_kind = cfg.provider_kind();
        if provider_kind != crate::providers::ProviderKind::Anthropic {
            // Signed Claude thinking blocks are only meaningful to Anthropic; never forward
            // them to OpenAI-compatible endpoints after a mid-session provider switch.
            Self::strip_anthropic_thinking(&mut messages);
        }
        let uses_responses_api = crate::responses_api::uses_responses_api(provider_kind, &cfg.model);
        if !uses_responses_api {
            Self::strip_extra_key(&mut messages, crate::responses_api::REPLAY_EXTRA_KEY);
        }
        if !cfg.can_see_images() {
            Self::replace_images_with_notes(&mut messages);
        }
        if provider_kind == crate::providers::ProviderKind::Anthropic {
            Self::strip_extra_key(&mut messages, crate::deepseek_reminder::REMINDER_DATE_EXTRA_KEY);
            return self.stream_chat_anthropic(
                &endpoint_url,
                api_key,
                &cfg.model,
                messages,
                tools,
                cancel_token,
                auto_compact_event,
            ).await;
        }
        if uses_responses_api {
            Self::strip_extra_key(&mut messages, crate::deepseek_reminder::REMINDER_DATE_EXTRA_KEY);
            return self.stream_chat_responses(
                &endpoint_url,
                api_key,
                &cfg.model,
                messages,
                tools,
                cancel_token,
                auto_compact_event,
            ).await;
        }

        let base_url = endpoint_url.trim_end_matches('/');
        let url = format!("{}/chat/completions", base_url);

        let tools_count = tools.as_ref().map(|t| t.len()).unwrap_or(0);
        let messages_count = messages.len();
        let (api_model, body_bytes) = build_chat_completion_body(
            &cfg,
            is_deepseek,
            provider_kind,
            &self.reasoning_cache,
            messages,
            tools,
            chrono::Local::now().date_naive(),
            self.suppress_title,
        )?;

        let provider_label = match provider_kind {
            crate::providers::ProviderKind::DeepSeek => "DeepSeek Cloud",
            crate::providers::ProviderKind::OpenAi => "OpenAI Cloud",
            crate::providers::ProviderKind::Google => "Google Gemini",
            crate::providers::ProviderKind::GitHub => "GitHub Models",
            crate::providers::ProviderKind::Groq => "Groq Cloud",
            crate::providers::ProviderKind::OpenRouter => "OpenRouter",
            crate::providers::ProviderKind::Mistral => "Mistral AI",
            crate::providers::ProviderKind::Azure => "Azure AI Foundry",
            crate::providers::ProviderKind::Local => "Local LLM",
            crate::providers::ProviderKind::Anthropic => "Anthropic Claude",
            crate::providers::ProviderKind::GenericOpenAi => "OpenAI Compatible",
        };

        if crate::forensic::ForensicLogger::is_enabled() {
            let log_bytes = body_bytes.clone();
            let log_model = api_model.clone();
            let log_url = url.clone();
            tokio::task::spawn_blocking(move || {
                crate::forensic::ForensicLogger::log_llm_request_bytes(
                    provider_label,
                    &log_model,
                    &log_url,
                    messages_count,
                    tools_count,
                    &log_bytes,
                );
            });
        }

        debug!("[REQUEST] POST {} (api_model: {})", url, api_model);

        let mut req_builder = self
            .http
            .post(&url)
            .header("Authorization", format!("Bearer {}", api_key))
            .header("Content-Type", "application/json");
        if provider_kind == crate::providers::ProviderKind::Azure {
            req_builder = req_builder.header("api-key", api_key.as_str());
        }
        let req_builder = req_builder.body(body_bytes);

        let mut event_source = req_builder.eventsource()?;
        let (tx, rx) = mpsc::channel::<StreamEvent>(100);

        let api_model_clone = api_model.clone();
        let provider_label_clone = provider_label.to_string();
        tokio::spawn(async move {
            if let Some((compacted_messages, notice)) = auto_compact_event {
                let _ = tx.send(StreamEvent::ContextCompacted { compacted_messages, notice }).await;
            }
            let start_time = std::time::Instant::now();
            let mut first_token_time = None;
            let timeout_duration = std::time::Duration::from_secs(180);
            let mut total_content_chars = 0;
            let mut total_reasoning_chars = 0;
            let mut final_usage: Option<Usage> = None;
            let mut final_reason: Option<String> = None;
            let mut server_calls = std::collections::HashMap::new();
            let idle_sleep = tokio::time::sleep(timeout_duration);
            tokio::pin!(idle_sleep);

            loop {
                tokio::select! {
                    _ = cancel_token.cancelled() => {
                        crate::forensic::ForensicLogger::log_error("stream_chat", "Request cancelled by user (CancellationToken fired)");
                        let _ = tx.send(StreamEvent::Error("Request cancelled by user".to_string())).await;
                        break;
                    }
                    _ = &mut idle_sleep => {
                        crate::forensic::ForensicLogger::log_error("stream_chat", "Stream idle timeout: API did not respond for 180 seconds.");
                        let _ = tx.send(StreamEvent::Error("Stream idle timeout: API did not respond for 180 seconds.".to_string())).await;
                        break;
                    }
                    event = event_source.next() => {
                        idle_sleep.as_mut().reset(tokio::time::Instant::now() + timeout_duration);
                        match event {
                            Some(Ok(Event::Open)) => {
                                debug!("[SSE] Stream opened");
                            }
                            Some(Ok(Event::Message(msg))) => {
                                if let Some(events) = parse_openai_sse_data(&msg.data) {
                                    let mut should_break = false;
                                    for ev in events {
                                        match ev {
                                            StreamEvent::UsageUpdate(ref u) => {
                                                final_usage = Some(u.clone());
                                                if tx.send(ev).await.is_err() { return; }
                                                if final_reason.is_some() {
                                                    let duration_ms = start_time.elapsed().as_millis();
                                                    crate::forensic::ForensicLogger::log_llm_response(
                                                        &provider_label_clone,
                                                        &api_model_clone,
                                                        total_content_chars,
                                                        total_reasoning_chars,
                                                        duration_ms,
                                                        first_token_time,
                                                        final_reason.as_deref(),
                                                        final_usage.as_ref(),
                                                    );
                                                    let _ = tx.send(StreamEvent::Completed { finish_reason: final_reason.clone() }).await;
                                                    should_break = true;
                                                }
                                            }
                                            StreamEvent::ReasoningDelta(ref cot) => {
                                                if first_token_time.is_none() {
                                                    first_token_time = Some(start_time.elapsed().as_millis());
                                                }
                                                total_reasoning_chars += cot.len();
                                                if tx.send(ev).await.is_err() { return; }
                                            }
                                            StreamEvent::ContentDelta(ref text) => {
                                                if first_token_time.is_none() {
                                                    first_token_time = Some(start_time.elapsed().as_millis());
                                                }
                                                total_content_chars += text.len();
                                                if tx.send(ev).await.is_err() { return; }
                                            }
                                            StreamEvent::ToolCallDelta { .. } => {
                                                if first_token_time.is_none() {
                                                    first_token_time = Some(start_time.elapsed().as_millis());
                                                }
                                                if tx.send(ev).await.is_err() { return; }
                                            }
                                            StreamEvent::ExtraContentDelta(_) => {
                                                if tx.send(ev).await.is_err() { return; }
                                            }
                                            StreamEvent::Completed { ref finish_reason } => {
                                                if finish_reason.is_some() {
                                                    final_reason = finish_reason.clone();
                                                }
                                                // If usage has already arrived or this is the terminal [DONE] marker
                                                // (finish_reason is None), complete the stream immediately.
                                                // Otherwise wait for the trailing usage chunk / [DONE] sent by
                                                // OpenAI-compatible servers when `stream_options.include_usage` is true.
                                                if final_usage.is_some() || finish_reason.is_none() {
                                                    let duration_ms = start_time.elapsed().as_millis();
                                                    crate::forensic::ForensicLogger::log_llm_response(
                                                        &provider_label_clone,
                                                        &api_model_clone,
                                                        total_content_chars,
                                                        total_reasoning_chars,
                                                        duration_ms,
                                                        first_token_time,
                                                        final_reason.as_deref(),
                                                        final_usage.as_ref(),
                                                    );
                                                    let _ = tx.send(StreamEvent::Completed { finish_reason: final_reason.clone() }).await;
                                                    should_break = true;
                                                }
                                            }
                                            StreamEvent::ServerTool { id, done, summary } => {
                                                let summary = if done {
                                                    join_server_tool_summary(server_calls.remove(&id), &summary)
                                                } else {
                                                    server_calls.insert(id.clone(), summary.clone());
                                                    summary
                                                };
                                                if tx.send(StreamEvent::ServerTool { id, done, summary }).await.is_err() { return; }
                                            }
                                            StreamEvent::Error(_) => {
                                                crate::forensic::ForensicLogger::log_error("stream_chat_generation", &format!("{ev:?}"));
                                                let _ = tx.send(ev).await;
                                                should_break = true;
                                            }
                                            other => {
                                                let _ = tx.send(other).await;
                                            }
                                        }
                                    }
                                    if should_break {
                                        break;
                                    }
                                }
                            }
                            Some(Err(reqwest_eventsource::Error::StreamEnded)) if final_reason.is_some() => {
                                let duration_ms = start_time.elapsed().as_millis();
                                crate::forensic::ForensicLogger::log_llm_response(
                                    &provider_label_clone,
                                    &api_model_clone,
                                    total_content_chars,
                                    total_reasoning_chars,
                                    duration_ms,
                                    first_token_time,
                                    final_reason.as_deref(),
                                    final_usage.as_ref(),
                                );
                                let _ = tx.send(StreamEvent::Completed { finish_reason: final_reason }).await;
                                break;
                            }
                            Some(Err(err)) => {
                                let full_chain = {
                                    let mut msg = err.to_string();
                                    let mut cur = std::error::Error::source(&err);
                                    while let Some(cause) = cur {
                                        msg.push_str(&format!(" | caused by: {cause}"));
                                        cur = cause.source();
                                    }
                                    msg
                                };
                                error!("[SSE] Error: {}", full_chain);
                                crate::forensic::ForensicLogger::log_error("stream_chat_sse", &full_chain);
                                let friendly_err = match err {
                                    reqwest_eventsource::Error::InvalidStatusCode(status, resp) => {
                                        let retry_header = retry_after_header(resp.headers());
                                        let body_text = resp.text().await.unwrap_or_default();
                                        crate::forensic::ForensicLogger::log_error("stream_chat_sse_body", &body_text);
                                        if status == reqwest::StatusCode::UNAUTHORIZED {
                                            format!("Authentication error (401 Unauthorized): Invalid or missing API key for {}. Run /key to enter a new one, press E in /model to change another provider's key, or fix the environment variable that supplies it.", provider_label_clone)
                                        } else if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                                            rate_limit_message(&provider_label_clone, retry_header.or_else(|| retry_delay_in_body(&body_text)))
                                        } else if !body_text.is_empty() {
                                            format!("API error ({}): {}", status, body_text)
                                        } else {
                                            format!("Stream error: Invalid status code {}", status)
                                        }
                                    }
                                    reqwest_eventsource::Error::StreamEnded => format!(
                                        "{} closed the connection before the answer finished.",
                                        provider_label_clone
                                    ),
                                    other => format!("Stream error: {}", other),
                                };
                                let _ = tx.send(StreamEvent::Error(friendly_err)).await;
                                break;
                            }
                            None => {
                                let duration_ms = start_time.elapsed().as_millis();
                                crate::forensic::ForensicLogger::log_llm_response(
                                    &provider_label_clone,
                                    &api_model_clone,
                                    total_content_chars,
                                    total_reasoning_chars,
                                    duration_ms,
                                    first_token_time,
                                    final_reason.as_deref(),
                                    final_usage.as_ref(),
                                );
                                let _ = tx.send(StreamEvent::Completed { finish_reason: final_reason }).await;
                                break;
                            }
                        }
                    }
                }
            }
        });

        Ok(rx)
    }

    /// Handles streaming requests to Anthropic's official `/v1/messages` endpoint.
    #[allow(clippy::too_many_arguments)]
    pub async fn stream_chat_anthropic(
        &self,
        endpoint_url: &str,
        api_key: &str,
        model: &str,
        messages: Vec<Message>,
        tools: Option<Vec<ToolDefinition>>,
        cancel_token: CancellationToken,
        auto_compact_event: Option<(Vec<Message>, String)>,
    ) -> Result<mpsc::Receiver<StreamEvent>> {
        let base_url = endpoint_url.trim_end_matches('/');
        let url = if base_url.ends_with("/v1") {
            format!("{}/messages", base_url)
        } else {
            format!("{}/v1/messages", base_url)
        };

        let (system, anthropic_messages, anthropic_tools) =
            crate::anthropic::convert_messages_and_tools(&messages, tools.as_deref());

        let cfg = self.get_config();
        let profile = crate::anthropic::model_profile(model);
        let max_tokens = profile.max_output_tokens;

        let effort_setting = cfg.reasoning_effort.as_str();
        let thinking_off = matches!(effort_setting, "none" | "off" | "false");
        let thinking_config = match profile.thinking {
            crate::anthropic::ThinkingMode::Adaptive => Some(crate::anthropic::AnthropicThinkingConfig {
                thinking_type: "adaptive".to_string(),
                budget_tokens: None,
            }),
            crate::anthropic::ThinkingMode::Budget if !thinking_off && effort_setting != "low" => {
                Some(crate::anthropic::AnthropicThinkingConfig {
                    thinking_type: "enabled".to_string(),
                    budget_tokens: Some((max_tokens / 4).clamp(1024, 16_000)),
                })
            }
            _ => None,
        };
        let output_config = crate::anthropic::effort_for(&profile, effort_setting)
            .map(|effort| crate::anthropic::AnthropicOutputConfig { effort });

        // Thinking requires the default sampling, and 4.7+/5.x models reject `temperature`.
        let temperature = if thinking_config.is_some() || !profile.accepts_temperature {
            None
        } else {
            Some(cfg.temperature.clamp(0.0, 1.0))
        };

        let request_body = crate::anthropic::AnthropicRequest {
            model: model.to_string(),
            max_tokens,
            system,
            messages: anthropic_messages,
            tools: anthropic_tools,
            stream: true,
            temperature,
            thinking: thinking_config,
            output_config,
            cache_control: Some(serde_json::json!({ "type": "ephemeral" })),
        };

        let body_bytes = serde_json::to_vec(&request_body)?;
        if crate::forensic::ForensicLogger::is_enabled() {
            crate::forensic::ForensicLogger::log_llm_request_bytes(
                "Anthropic Claude",
                model,
                &url,
                messages.len(),
                tools.as_ref().map(|t| t.len()).unwrap_or(0),
                &body_bytes,
            );
        }

        let req_builder = self
            .http
            .post(&url)
            .header("x-api-key", api_key)
            .header("anthropic-version", "2023-06-01")
            .header("Content-Type", "application/json")
            .body(body_bytes);

        let mut event_source = req_builder.eventsource()?;
        let (tx, rx) = mpsc::channel::<StreamEvent>(100);
        let model_clone = model.to_string();

        tokio::spawn(async move {
            if let Some((compacted_messages, notice)) = auto_compact_event {
                let _ = tx.send(StreamEvent::ContextCompacted { compacted_messages, notice }).await;
            }
            let start_time = std::time::Instant::now();
            let mut first_token_time = None;
            let timeout_duration = std::time::Duration::from_secs(180);
            let mut total_content_chars = 0;
            let mut total_reasoning_chars = 0;
            let mut stream_state = crate::anthropic::AnthropicStreamState::new();
            let mut final_reason: Option<String> = None;
            let idle_sleep = tokio::time::sleep(timeout_duration);
            tokio::pin!(idle_sleep);

            loop {
                tokio::select! {
                    _ = cancel_token.cancelled() => {
                        crate::forensic::ForensicLogger::log_error("stream_chat_anthropic", "Request cancelled by user");
                        let _ = tx.send(StreamEvent::Error("Request cancelled by user".to_string())).await;
                        break;
                    }
                    _ = &mut idle_sleep => {
                        crate::forensic::ForensicLogger::log_error("stream_chat_anthropic", "Stream idle timeout: Anthropic API did not respond for 180 seconds.");
                        let _ = tx.send(StreamEvent::Error("Stream idle timeout: Anthropic API did not respond for 180 seconds.".to_string())).await;
                        break;
                    }
                    event = event_source.next() => {
                        idle_sleep.as_mut().reset(tokio::time::Instant::now() + timeout_duration);
                        match event {
                            Some(Ok(Event::Open)) => {
                                debug!("[ANTHROPIC SSE] Stream opened");
                            }
                            Some(Ok(Event::Message(msg))) => {
                                if let Some(evs) = crate::anthropic::parse_anthropic_sse_data(&msg.data, &mut stream_state) {
                                    for ev in evs {
                                        match &ev {
                                            StreamEvent::ContentDelta(text) => {
                                                if first_token_time.is_none() {
                                                    first_token_time = Some(start_time.elapsed().as_millis());
                                                }
                                                total_content_chars += text.len();
                                            }
                                            StreamEvent::ReasoningDelta(cot) => {
                                                if first_token_time.is_none() {
                                                    first_token_time = Some(start_time.elapsed().as_millis());
                                                }
                                                total_reasoning_chars += cot.len();
                                            }
                                            StreamEvent::Completed { finish_reason } => {
                                                final_reason = finish_reason.clone();
                                                let duration_ms = start_time.elapsed().as_millis();
                                                crate::forensic::ForensicLogger::log_llm_response(
                                                    "Anthropic Claude",
                                                    &model_clone,
                                                    total_content_chars,
                                                    total_reasoning_chars,
                                                    duration_ms,
                                                    first_token_time,
                                                    final_reason.as_deref().or(Some("stop")),
                                                    Some(&stream_state.usage),
                                                );
                                                let _ = tx.send(ev).await;
                                                return;
                                            }
                                            _ => {}
                                        }
                                        if tx.send(ev).await.is_err() { return; }
                                    }
                                }
                            }
                            Some(Err(err)) => {
                                error!("[ANTHROPIC SSE] Error: {}", err);
                                crate::forensic::ForensicLogger::log_error("stream_chat_anthropic_sse", &err.to_string());
                                let friendly_err = match err {
                                    reqwest_eventsource::Error::InvalidStatusCode(status, resp) => {
                                        let retry_header = retry_after_header(resp.headers());
                                        let body_text = resp.text().await.unwrap_or_default();
                                        crate::forensic::ForensicLogger::log_error("stream_chat_anthropic_sse_body", &body_text);
                                        if status == reqwest::StatusCode::UNAUTHORIZED {
                                            "Authentication error (401 Unauthorized): Invalid or missing Anthropic API key. Run /key to enter a new one, or fix ANTHROPIC_API_KEY.".to_string()
                                        } else if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                                            rate_limit_message("Anthropic API", retry_header.or_else(|| retry_delay_in_body(&body_text)))
                                        } else if !body_text.is_empty() {
                                            format!("Anthropic API error ({}): {}", status, body_text)
                                        } else {
                                            format!("Anthropic Stream error: Invalid status code {}", status)
                                        }
                                    }
                                    other => format!("Anthropic Stream error: {}", other),
                                };
                                let _ = tx.send(StreamEvent::Error(friendly_err)).await;
                                break;
                            }
                            None => {
                                let duration_ms = start_time.elapsed().as_millis();
                                crate::forensic::ForensicLogger::log_llm_response(
                                    "Anthropic Claude",
                                    &model_clone,
                                    total_content_chars,
                                    total_reasoning_chars,
                                    duration_ms,
                                    first_token_time,
                                    final_reason.as_deref(),
                                    Some(&stream_state.usage),
                                );
                                let _ = tx.send(StreamEvent::Completed { finish_reason: None }).await;
                                break;
                            }
                        }
                    }
                }
            }
        });

        Ok(rx)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn stream_chat_responses(
        &self,
        endpoint_url: &str,
        api_key: &str,
        model: &str,
        messages: Vec<Message>,
        tools: Option<Vec<ToolDefinition>>,
        cancel_token: CancellationToken,
        auto_compact_event: Option<(Vec<Message>, String)>,
    ) -> Result<mpsc::Receiver<StreamEvent>> {
        let url = crate::responses_api::responses_url(endpoint_url);

        let cfg = self.get_config();
        let request_body = crate::responses_api::build_responses_request(
            model,
            &messages,
            tools.as_deref(),
            &cfg.reasoning_effort,
        );
        let body_bytes = serde_json::to_vec(&request_body)?;
        if crate::forensic::ForensicLogger::is_enabled() {
            crate::forensic::ForensicLogger::log_llm_request_bytes(
                "Azure AI Foundry",
                model,
                &url,
                messages.len(),
                tools.as_ref().map(|t| t.len()).unwrap_or(0),
                &body_bytes,
            );
        }

        let req_builder = self
            .http
            .post(&url)
            .header("Authorization", format!("Bearer {}", api_key))
            .header("api-key", api_key)
            .header("Content-Type", "application/json")
            .body(body_bytes);

        let mut event_source = req_builder.eventsource()?;
        let (tx, rx) = mpsc::channel::<StreamEvent>(100);
        let model_clone = model.to_string();

        tokio::spawn(async move {
            if let Some((compacted_messages, notice)) = auto_compact_event {
                let _ = tx.send(StreamEvent::ContextCompacted { compacted_messages, notice }).await;
            }
            let start_time = std::time::Instant::now();
            let mut first_token_time = None;
            let timeout_duration = std::time::Duration::from_secs(180);
            let mut total_content_chars = 0;
            let mut total_reasoning_chars = 0;
            let mut stream_state = crate::responses_api::ResponsesStreamState::new(&model_clone);
            let mut final_usage: Option<Usage> = None;
            let mut final_reason: Option<String> = None;
            let idle_sleep = tokio::time::sleep(timeout_duration);
            tokio::pin!(idle_sleep);

            loop {
                tokio::select! {
                    _ = cancel_token.cancelled() => {
                        crate::forensic::ForensicLogger::log_error("stream_chat_responses", "Request cancelled by user");
                        let _ = tx.send(StreamEvent::Error("Request cancelled by user".to_string())).await;
                        break;
                    }
                    _ = &mut idle_sleep => {
                        crate::forensic::ForensicLogger::log_error("stream_chat_responses", "Stream idle timeout: Responses API did not respond for 180 seconds.");
                        let _ = tx.send(StreamEvent::Error("Stream idle timeout: Responses API did not respond for 180 seconds.".to_string())).await;
                        break;
                    }
                    event = event_source.next() => {
                        idle_sleep.as_mut().reset(tokio::time::Instant::now() + timeout_duration);
                        match event {
                            Some(Ok(Event::Open)) => {
                                debug!("[RESPONSES SSE] Stream opened");
                            }
                            Some(Ok(Event::Message(msg))) => {
                                let evs = crate::responses_api::parse_responses_sse_data(&msg.data, &mut stream_state);
                                for ev in evs {
                                    match &ev {
                                        StreamEvent::ContentDelta(text) => {
                                            if first_token_time.is_none() {
                                                first_token_time = Some(start_time.elapsed().as_millis());
                                            }
                                            total_content_chars += text.len();
                                        }
                                        StreamEvent::ReasoningDelta(cot) => {
                                            if first_token_time.is_none() {
                                                first_token_time = Some(start_time.elapsed().as_millis());
                                            }
                                            total_reasoning_chars += cot.len();
                                        }
                                        StreamEvent::UsageUpdate(u) => {
                                            final_usage = Some(u.clone());
                                        }
                                        StreamEvent::Error(msg) => {
                                            crate::forensic::ForensicLogger::log_error("stream_chat_responses", msg);
                                            let _ = tx.send(ev).await;
                                            return;
                                        }
                                        StreamEvent::Completed { finish_reason } => {
                                            final_reason = finish_reason.clone();
                                            let duration_ms = start_time.elapsed().as_millis();
                                            crate::forensic::ForensicLogger::log_llm_response(
                                                "Azure AI Foundry",
                                                &model_clone,
                                                total_content_chars,
                                                total_reasoning_chars,
                                                duration_ms,
                                                first_token_time,
                                                final_reason.as_deref().or(Some("stop")),
                                                final_usage.as_ref(),
                                            );
                                            let _ = tx.send(ev).await;
                                            return;
                                        }
                                        _ => {}
                                    }
                                    if tx.send(ev).await.is_err() {
                                        return;
                                    }
                                }
                            }
                            Some(Err(err)) => {
                                error!("[RESPONSES SSE] Error: {}", err);
                                crate::forensic::ForensicLogger::log_error("stream_chat_responses_sse", &err.to_string());
                                let friendly_err = match err {
                                    reqwest_eventsource::Error::InvalidStatusCode(status, resp) => {
                                        let retry_header = retry_after_header(resp.headers());
                                        let body_text = resp.text().await.unwrap_or_default();
                                        crate::forensic::ForensicLogger::log_error("stream_chat_responses_sse_body", &body_text);
                                        if status == reqwest::StatusCode::UNAUTHORIZED {
                                            "Authentication error (401 Unauthorized): Invalid or missing Azure API key. Run /key to enter a new one.".to_string()
                                        } else if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                                            rate_limit_message("Azure AI Foundry", retry_header.or_else(|| retry_delay_in_body(&body_text)))
                                        } else if !body_text.is_empty() {
                                            format!("Azure AI Foundry API error ({}): {}", status, body_text)
                                        } else {
                                            format!("Azure AI Foundry Stream error: Invalid status code {}", status)
                                        }
                                    }
                                    other => format!("Azure AI Foundry Stream error: {}", other),
                                };
                                let _ = tx.send(StreamEvent::Error(friendly_err)).await;
                                break;
                            }
                            None => {
                                let duration_ms = start_time.elapsed().as_millis();
                                crate::forensic::ForensicLogger::log_llm_response(
                                    "Azure AI Foundry",
                                    &model_clone,
                                    total_content_chars,
                                    total_reasoning_chars,
                                    duration_ms,
                                    first_token_time,
                                    final_reason.as_deref(),
                                    final_usage.as_ref(),
                                );
                                let _ = tx.send(StreamEvent::Completed { finish_reason: None }).await;
                                break;
                            }
                        }
                    }
                }
            }
        });

        Ok(rx)
    }

    /// Ensures tool parameter schemas conform to Google Gemini's OpenAI-compatibility subset:
    /// removes `additionalProperties` and ensures every property declares a concrete `type`.
    pub fn sanitize_tools_for_google(tools: &mut [ToolDefinition]) {
        fn clean_schema(val: &mut serde_json::Value) {
            let Some(obj) = val.as_object_mut() else { return };
            obj.remove("additionalProperties");
            if let Some(props) = obj.get_mut("properties").and_then(|p| p.as_object_mut()) {
                for prop_val in props.values_mut() {
                    if let Some(prop_obj) = prop_val.as_object_mut() {
                        if !prop_obj.contains_key("type") {
                            prop_obj.insert("type".to_string(), serde_json::Value::String("string".to_string()));
                        }
                    }
                    clean_schema(prop_val);
                }
            }
            if let Some(items) = obj.get_mut("items") {
                clean_schema(items);
            }
        }
        for def in tools {
            clean_schema(&mut def.function.parameters);
        }
    }

    pub async fn check_balance(&self) -> Result<BalanceResponse> {
        let cfg = self.get_config();
        if !cfg.is_deepseek_endpoint() {
            bail!("Balance lookup is only available for the DeepSeek provider.");
        }
        let (raw_base_url, api_key) = cfg.endpoint();
        if api_key.trim().is_empty() {
            bail!("API key is missing.");
        }

        let base_url = raw_base_url.trim_end_matches('/').trim_end_matches("/v1");
        let url = format!("{}/user/balance", base_url);

        let resp = self
            .http
            .get(&url)
            .timeout(Duration::from_secs(10))
            .header("Authorization", format!("Bearer {}", api_key))
            .send()
            .await
            .context("Failed to contact DeepSeek user/balance endpoint")?;

        if !resp.status().is_success() {
            bail!("Failed to get balance: HTTP {}", resp.status());
        }

        let bal = resp.json::<BalanceResponse>().await?;
        Ok(bal)
    }
}

/// Parses a single raw OpenAI-compatible SSE data payload (e.g. from DeepSeek, OpenAI, Gemini, Groq, Mistral, Ollama)
/// into a list of `StreamEvent`s.
pub fn parse_openai_sse_data(data: &str) -> Option<Vec<StreamEvent>> {
    let trimmed = data.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed == "[DONE]" {
        return Some(vec![StreamEvent::Completed { finish_reason: None }]);
    }

    let chunk = serde_json::from_str::<ChatCompletionChunk>(trimmed).ok()?;
    let mut events = Vec::new();

    if let Some(usage) = chunk.usage {
        events.push(StreamEvent::UsageUpdate(usage));
    }

    // DeepSeek reports a failure after the answer started as a last chunk with `error`, no choices and no [DONE].
    if let Some(error) = chunk.error {
        let message = error["message"].as_str().unwrap_or("the provider stopped the answer with an error");
        events.push(StreamEvent::Error(format!("The answer was cut off by the provider: {message}")));
        return Some(events);
    }

    if let Some(choice) = chunk.choices.first() {
        if let Some(summary) = choice.server_tool_event.as_ref().and_then(describe_server_tool_event) {
            events.push(summary);
        }

        if let Some(ref cot) = choice.delta.reasoning_content {
            if !cot.is_empty() {
                events.push(StreamEvent::ReasoningDelta(cot.clone()));
            }
        }

        if let Some(ref text) = choice.delta.content {
            if !text.is_empty() {
                events.push(StreamEvent::ContentDelta(text.clone()));
            }
        }

        if let Some(ref tc_deltas) = choice.delta.tool_calls {
            for (pos, tc) in tc_deltas.iter().enumerate() {
                let effective_index = if tc.index == 0 && pos > 0 { pos } else { tc.index };
                events.push(StreamEvent::ToolCallDelta {
                    index: effective_index,
                    id: tc.id.clone(),
                    name: tc.function.as_ref().and_then(|f| f.name.clone()),
                    arguments: tc.function.as_ref().and_then(|f| f.arguments.clone()),
                    extra_content: tc.extra_content.clone(),
                });
            }
        }

        if let Some(ref ec) = choice.delta.extra_content {
            events.push(StreamEvent::ExtraContentDelta(ec.clone()));
        }

        if let Some(ref calls) = choice.delta.server_tool_calls {
            events.push(StreamEvent::ServerToolCalls(calls.clone()));
        }
        if let Some(title) = choice.delta.title.as_deref().map(str::trim).filter(|t| !t.is_empty()) {
            events.push(StreamEvent::Title(title.to_string()));
        }
        if let Some(refusal) = choice.delta.refusal.as_deref().filter(|r| !r.trim().is_empty()) {
            events.push(StreamEvent::Notice(format!("The provider refused the answer: {refusal}")));
        }

        if let Some(ref reason) = choice.finish_reason {
            events.push(StreamEvent::Completed { finish_reason: Some(reason.clone()) });
        }
    }

    Some(events)
}

const COMPACTION_MAX_TOKENS: u32 = 8_000;
const COMPACTION_TRANSCRIPT_CHARS: usize = 400_000;
const LOCAL_COMPACTION_TRANSCRIPT_CHARS: usize = 24_000;
const COMPACTION_TIMEOUT: Duration = Duration::from_secs(60);
const COMPACTION_PROMPT: &str = "You compact a coding agent's conversation so it can keep working without the original turns. \
Write in the language the user writes in. Be dense and concrete: exact file paths, function names, commands, error messages, numbers and decisions. \
Use these sections, skipping any that would be empty:\n\
## Task — the user's core request, success criteria and constraints, quoting them where the wording matters, and any ambiguity that was resolved and how.\n\
## Progress — what was changed or found, file by file, with the commands run and their real outcome. Keep files only read or partly edited apart from finished work, and never mark an unverified test as passed.\n\
## Findings — facts that are expensive to rediscover (where code lives, how it behaves, values, limits) and decisions with their reasons.\n\
## Errors — every error, failed command or failing test, resolved or not, how each was handled, and approaches tried and abandoned with why.\n\
## Active context — running processes, sessions, subagents and working hypotheses.\n\
## Next steps — every remaining step in order, including verification and cleanup, with blockers and open questions. Keep unfinished checklist items, do not collapse them.\n\
## Commitments — the user's standing rules, preferences and boundaries, and anything promised to them.\n\
Do not invent anything that is not in the transcript.";

fn head_tail(text: &str, max_chars: usize) -> String {
    if text.len() <= max_chars {
        return text.to_string();
    }
    let head_count = max_chars * 2 / 3;
    let tail_count = max_chars / 3;
    let mut total = 0usize;
    let mut head_end = text.len();
    for (idx, (byte_pos, _)) in text.char_indices().enumerate() {
        if idx == head_count {
            head_end = byte_pos;
        }
        total += 1;
    }
    if total <= max_chars {
        return text.to_string();
    }
    let tail_start = if tail_count == 0 {
        text.len()
    } else {
        text.char_indices()
            .rev()
            .nth(tail_count - 1)
            .map_or(0, |(b, _)| b)
    };
    format!("{}\n[…]\n{}", &text[..head_end], &text[tail_start..])
}

fn resolve_api_model(
    cfg_model: &str,
    is_deepseek: bool,
    provider_kind: crate::providers::ProviderKind,
) -> String {
    if !is_deepseek {
        if provider_kind == crate::providers::ProviderKind::Google {
            if cfg_model == "gemini-2.5-flash" || cfg_model == "gemini-2.0-flash" || cfg_model == "gemini-1.5-flash" {
                "gemini-3.5-flash-lite".to_string()
            } else if cfg_model == "gemini-2.5-pro" {
                "gemini-3.8-flash".to_string()
            } else {
                cfg_model.to_string()
            }
        } else {
            cfg_model.to_string()
        }
    } else if crate::config::is_pro_model(cfg_model) {
        "deepseek-v4-pro".to_string()
    } else if cfg_model == "deepseek-flash"
        || cfg_model == "deepseek-v4.1-flash"
        || cfg_model == "deepseek-v4.1-flash-1017"
        || cfg_model == "deepseek-v4.1-flash-1214"
        || cfg_model == "deepseek-v4-flash"
        || cfg_model == "deepseek-v4-flash-vision-exp"
        || cfg_model == "deepseek-chat"
        || cfg_model.contains("flash")
        || cfg_model.contains("Flash")
        || cfg_model.contains("vision")
        || cfg_model.contains("Vision")
    {
        "deepseek-flash".to_string()
    } else {
        cfg_model.to_string()
    }
}

fn build_chat_completion_body(
    cfg: &Config,
    is_deepseek: bool,
    provider_kind: crate::providers::ProviderKind,
    reasoning_cache: &ReasoningCache,
    mut messages: Vec<Message>,
    mut tools: Option<Vec<ToolDefinition>>,
    today: chrono::NaiveDate,
    suppress_title: bool,
) -> Result<(String, Vec<u8>)> {
    let api_model = resolve_api_model(&cfg.model, is_deepseek, provider_kind);
    let is_deepseek_flash = is_deepseek && api_model == "deepseek-flash";

    let has_tools = tools.is_some();
    let has_client_tools = tools.as_ref().is_some_and(|t| !t.is_empty());

    let raw_reasoning_effort = match cfg.reasoning_effort.as_str() {
        "dynamic" if is_deepseek => "high".to_string(),
        other => other.to_string(),
    };

    let normalized_reasoning_effort = match raw_reasoning_effort.to_lowercase().as_str() {
        "medium" => "high".to_string(),
        "minimal" => "low".to_string(),
        other => other.to_string(),
    };

    let is_thinking_disabled = normalized_reasoning_effort == "none"
        || normalized_reasoning_effort == "off"
        || normalized_reasoning_effort == "false";

    // In DeepSeek V4.1-Flash-1214, once `deepseek_web_search` fires on DeepSeek's server, the
    // upstream server harness replaces the active tool environment with internal `[search, open]`
    // tools and hides all client `type: "function"` tools (`read_file`, `run_shell_command`, etc.)
    // for that turn. Keep client `web_search`/`web_fetch` (which call DeepSeek `/v1/tools/search`
    // and `/v1/tools/fetch` natively) whenever client function tools are present, and only attach
    // `deepseek_web_search`/`deepseek_read_url` on tool-less chat requests.
    let server_web_tools =
        is_deepseek_flash && cfg.deepseek_web_tools && !is_thinking_disabled && !has_client_tools;
    if !server_web_tools {
        for msg in &mut messages {
            msg.server_tool_calls = None;
        }
    }

    for msg in &mut messages {
        if msg.role == "assistant" {
            if msg.content.is_none() {
                msg.content = Some(MessageContent::Text(String::new()));
            }

            if has_tools && is_deepseek && !is_thinking_disabled {
                if msg.reasoning_content.is_none() {
                    if let Some(text) = msg.text_content() {
                        let key = ReasoningCache::compute_key(text, msg.tool_calls.as_deref());
                        if let Some(cached) = reasoning_cache.get(&key) {
                            msg.reasoning_content = Some(cached);
                        }
                    }
                }
                if msg.reasoning_content.is_none() {
                    msg.reasoning_content = Some(String::new());
                }
            } else {
                msg.reasoning_content = None;
            }
        }
    }

    let is_openai_reasoning = api_model.starts_with("o1") || api_model.starts_with("o3");

    let thinking_config = if !is_deepseek {
        None
    } else if is_thinking_disabled {
        Some(ThinkingConfig { thinking_type: "disabled".to_string() })
    } else {
        Some(ThinkingConfig { thinking_type: "enabled".to_string() })
    };

    let effective_reasoning_effort = if is_deepseek {
        if is_thinking_disabled { Some("none".to_string()) } else { Some(normalized_reasoning_effort) }
    } else if provider_kind == crate::providers::ProviderKind::Azure
        && api_model.to_ascii_lowercase().contains("deepseek")
    {
        Some(normalize_azure_deepseek_reasoning_effort(&normalized_reasoning_effort).to_string())
    } else if is_openai_reasoning {
        match normalized_reasoning_effort.to_lowercase().as_str() {
            "low" => Some("low".to_string()),
            "high" | "max" | "xhigh" => Some("high".to_string()),
            _ => Some("medium".to_string()),
        }
    } else {
        None
    };

    let effective_temperature = if !cfg.temperature_enabled || !crate::providers::applies_temperature(&api_model) {
        None
    } else if !is_deepseek {
        let (lo, hi) = crate::providers::temperature_range(provider_kind, &api_model);
        Some(cfg.temperature.clamp(lo, hi))
    } else if is_thinking_disabled {
        if api_model.contains("flash") { Some(cfg.flash_settings.temperature) } else { Some(cfg.temperature) }
    } else {
        None
    };

    // Server web tools, title generation and latest_reminder are supported only by deepseek-flash.
    if server_web_tools {
        if let Some(ref mut list) = tools {
            list.retain(|t| !SERVER_WEB_REPLACED_TOOLS.contains(&t.function.name.as_str()));
        }
        if let Some(MessageContent::Text(prompt)) = messages.first_mut().filter(|m| m.role == "system").and_then(|m| m.content.as_mut()) {
            if has_client_tools {
                prompt.push_str(SERVER_WEB_PROMPT_NOTE);
            } else {
                prompt.push_str(SERVER_WEB_TOOLLESS_NOTE);
            }
        }
    }

    let title = (!suppress_title
        && is_deepseek_flash
        && !is_thinking_disabled
        && !messages.iter().any(|m| m.role == "assistant"))
        .then(|| serde_json::json!({"enabled": true}));
    // DeepSeek and OpenAI-compatible Chat Completions hoist or ignore trailing non-leading
    // `system` messages, which turns `[..., assistant, system("TASK_DONE|...")]` into an
    // illegal request ending in `assistant` (HTTP 400). Convert background/shell/schedule system
    // notices to `user` on the wire, matching Anthropic and Responses API adapters.
    for msg in messages.iter_mut().skip(1) {
        if msg.role == "system" && msg.text_content().is_some_and(crate::is_runtime_notification) {
            msg.role = "user".to_string();
        }
    }

    let _ = today;
    // Note: Do NOT inject `role: "latest_reminder"` (`...,App,...`). In DeepSeek V4.1-Flash-1214,
    // the `,App,` platform marker combined with `deepseek_web_search` triggers DeepSeek's consumer
    // mobile/web chat-app RLHF persona ("I have no shell or local file access, only web tools").
    // Date and language are already anchored in `CURRENT ENVIRONMENT` and `CORE_ENGINEERING_MANDATES`.
    LlmClient::strip_extra_key(&mut messages, crate::deepseek_reminder::REMINDER_DATE_EXTRA_KEY);

    let request_body = ChatCompletionRequest {
        model: api_model.clone(),
        messages,
        tools,
        stream: true,
        thinking: thinking_config,
        reasoning_effort: effective_reasoning_effort,
        temperature: effective_temperature,
        top_p: None,
        max_tokens: cfg.effective_max_output_tokens(is_thinking_disabled),
        stream_options: Some(StreamOptions { include_usage: true }),
        title,
    };

    let body_bytes = if server_web_tools {
        let mut body = serde_json::to_value(&request_body)?;
        with_deepseek_web_tools(&mut body);
        serde_json::to_vec(&body)?
    } else {
        serde_json::to_vec(&request_body)?
    };
    Ok((api_model, body_bytes))
}

const SERVER_WEB_REPLACED_TOOLS: [&str; 2] = ["web_search", "web_fetch"];
const SERVER_WEB_TOOLLESS_NOTE: &str = "\n\nSERVER WEB TOOLS ACTIVE: You are STILL running locally on the user's PC, with `deepseek_web_search` and `deepseek_read_url` enabled strictly for public `http(s)://` internet lookups. Never pass local file paths to server `open`, and never announce a search before running it.";
const SERVER_WEB_PROMPT_NOTE: &str = "\n\nSERVER WEB TOOLS ACTIVE: `deepseek_web_search` and `deepseek_read_url` replace client `web_search` and `web_fetch` strictly for public `http(s)://` internet lookups.\n\
- TWO SEPARATE TOOL LAYERS: Server web actions (internal thinking `search` / `open`) run on DeepSeek's remote servers and CANNOT read local files or `file://` paths — NEVER pass local paths to server `open`!\n\
- LOCAL CLIENT TOOLS ARE ACTIVE: You are STILL running locally on the user's PC with full client `function` tools (`read_file`, `list_directory`, `glob`, `grep_search`, `run_shell_command`, `edit`, `apply_patch`, etc.). To read local files or run commands — even in the same turn after a server web search — finish your web search and emit standard client `tool_calls` (e.g. `read_file`). NEVER claim that only web `search`/`open` tools exist in this session.\n\
- LOCAL-FIRST: Whenever the user asks to check/review ('revisa', 'mira', 'check') or configure any app, dotfile, WM, shell, or service (even without saying 'my'/'mi'), emit client `tool_calls` (`read_file` / `list_directory` / `glob` on `~/.config/<app>`, workspace, etc.) to inspect their actual local files on disk before answering. Reserve `browser` for interactive visual UI (never open search engines in `browser`), and never announce a search before running it.";

pub fn with_deepseek_web_tools(body: &mut serde_json::Value) {
    let server = [
        serde_json::json!({"type": "deepseek_web_search"}),
        serde_json::json!({"type": "deepseek_read_url"}),
    ];
    match body["tools"].as_array_mut() {
        Some(list) => list.extend(server),
        None => body["tools"] = serde_json::Value::Array(server.to_vec()),
    }
}

/// A completed call carries no `action`, so its `summary` is only the outcome; the stream loop joins it to the started call by `id`.
fn describe_server_tool_event(event: &serde_json::Value) -> Option<StreamEvent> {
    let call = &event["call"];
    let id = call["id"].as_str().unwrap_or_default().to_string();
    match event["type"].as_str()? {
        "call_started" => {
            let action = &call["action"];
            let url = action["url"].as_str().unwrap_or_default();
            let summary = match action["type"].as_str()? {
                "search" if call["kind"].as_str().unwrap_or_default().contains("image") => "Image search".to_string(),
                "search" => {
                    let queries: Vec<&str> = action["queries"].as_array().into_iter().flatten().filter_map(|q| q.as_str()).collect();
                    format!("Web search: {}", queries.join(" · "))
                }
                "open_page" => format!("Opened {url}"),
                "find_in_page" => format!("Searched \"{}\" in {url}", action["pattern"].as_str().unwrap_or_default()),
                "read_link" => format!("Read {url}"),
                _ => return None,
            };
            Some(StreamEvent::ServerTool { id, done: false, summary })
        }
        "call_completed" => {
            let summary = if call["status"] == "failed" {
                format!("failed ({})", call["error"]["code"].as_str().unwrap_or("unavailable"))
            } else if let Some(sources) = call["sources"].as_array() {
                format!("{} sources", sources.len())
            } else {
                call["page"]["title"].as_str().unwrap_or_default().to_string()
            };
            Some(StreamEvent::ServerTool { id, done: true, summary })
        }
        _ => None,
    }
}

fn join_server_tool_summary(started: Option<String>, outcome: &str) -> String {
    let started = started.unwrap_or_else(|| "Web tool".to_string());
    if outcome.is_empty() {
        started
    } else {
        format!("{started} — {outcome}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_sanitize_tool_call_sequences() {
        let mut messages = vec![
            Message::system("system prompt"),
            Message::user("do something"),
            Message::assistant_with_tools(
                None,
                None,
                vec![ToolCall::new("call_123", "run_shell_command", "{\"command\":\"ls\"}")],
            ),
            Message::tool_response("call_123", "file1.txt\nfile2.txt"),
        ];

        // Should maintain intact sequence
        LlmClient::sanitize_tool_call_sequences(&mut messages);
        assert_eq!(messages.len(), 4);

        // Add an orphan tool response
        messages.push(Message::tool_response("orphan_call", "some output"));
        LlmClient::sanitize_tool_call_sequences(&mut messages);
        // Orphan should be stripped
        assert_eq!(messages.len(), 4);

        // Test intervening system message between assistant tool call and tool response
        let mut messages_with_intervening = vec![
            Message::assistant_with_tools(
                None,
                None,
                vec![ToolCall::new("call_sudo", "run_shell_command", "{\"command\":\"sudo whoami\"}")],
            ),
            Message::system("Sudo password saved in session RAM"),
            Message::tool_response("call_sudo", "root\n"),
        ];

        LlmClient::sanitize_tool_call_sequences(&mut messages_with_intervening);
        // Should not insert "cancelled", should put tool response right after assistant!
        assert_eq!(messages_with_intervening.len(), 3);
        assert_eq!(messages_with_intervening[0].role, "assistant");
        assert_eq!(messages_with_intervening[1].role, "tool");
        assert_eq!(messages_with_intervening[1].tool_call_id.as_deref(), Some("call_sudo"));
        assert_eq!(messages_with_intervening[1].text_content(), Some("root\n"));
        assert_eq!(messages_with_intervening[2].role, "system");
    }

    #[tokio::test]
    async fn test_compact_messages_force() {
        let client = LlmClient::new(Config::default());
        let mut messages = vec![
            Message::system("System prompt instructions"),
            Message::user("Hello 1"),
            Message::assistant("Answer 1", None),
            Message::user("Hello 2"),
            Message::assistant("Answer 2", None),
            Message::user("Hello 3"),
            Message::assistant("Answer 3", None),
            Message::user("Hello 4"),
            Message::assistant("Answer 4", None),
            Message::user("Hello 5"),
            Message::assistant("Answer 5", None),
            Message::user("Hello 6"),
            Message::assistant("Answer 6", None),
        ];

        let initial_count = messages.len();
        let result = client.compact_messages(&mut messages, true).await;
        assert!(result.is_ok());
        let notice = result.unwrap();
        assert!(notice.is_some());
        // Should have compacted middle turns, keeping system, root user prompt (anchor), and active window
        assert!(messages.len() < initial_count);
        assert_eq!(messages[0].role, "system");
        assert_eq!(messages[1].role, "user");
        assert_eq!(messages[1].text_content().unwrap(), "Hello 1");
        assert!(messages[2].text_content().unwrap().contains("<CONTEXT_SUMMARY>"));
        let last_user = messages.iter().rfind(|m| m.role == "user").unwrap();
        assert_eq!(last_user.text_content().unwrap(), "Hello 6");
        assert_eq!(messages.last().unwrap().text_content().unwrap(), "Answer 6");
    }

    #[tokio::test]
    async fn the_active_directive_survives_when_most_of_the_work_came_before_it() {
        let client = LlmClient::new(Config::default());
        let mut messages = vec![Message::system("sys"), Message::user("root prompt")];
        for i in 0..30 {
            messages.push(Message::assistant(format!("step {i} {}", "x".repeat(400)), None));
        }
        messages.push(Message::user("ACTIVE: now fix the parser"));
        for i in 0..3 {
            let id = format!("c{i}");
            messages.push(Message::assistant_with_tools(None, None, vec![ToolCall::new(&id, "read_file", "{}")]));
            messages.push(Message::tool_response(&id, format!("fn parse() {{}} {}", "z".repeat(3_000))));
        }

        client.compact_messages(&mut messages, true).await.unwrap().expect("compacted");

        assert_eq!(messages[1].text_content(), Some("root prompt"));
        assert_eq!(messages[2].text_content(), Some("ACTIVE: now fix the parser"));
        assert!(messages[3].text_content().unwrap().contains("<CONTEXT_SUMMARY>"));
        assert!(messages.len() < 20, "{}", messages.len());
        assert_ne!(messages[4].role, "tool");
    }

    #[test]
    fn the_summarizer_reads_what_was_said_and_found_not_just_the_calls() {
        let slice = vec![
            Message::user("why is login slow?"),
            Message::assistant_with_tools(Some("Checking the handler.".into()), None, vec![ToolCall::new("c1", "read_file", r#"{"path":"auth.rs"}"#)]),
            Message::tool_response("c1", format!("fn login() {{ sleep(5) }}{}", "y".repeat(5_000))),
            Message::assistant("The handler sleeps 5 s before answering.".to_string(), None),
        ];
        let t = LlmClient::compaction_transcript(&slice, Some("earlier: user wants speed"), 100_000);
        assert!(t.contains("[EARLIER SUMMARY]\nearlier: user wants speed"), "{t}");
        assert!(t.contains("[USER]\nwhy is login slow?"), "{t}");
        assert!(t.contains(r#"[CALL] read_file({"path":"auth.rs"})"#), "{t}");
        assert!(t.contains("fn login() { sleep(5) }"), "{t}");
        assert!(t.contains("[…]"), "long results keep head and tail");
        assert!(t.contains("The handler sleeps 5 s"), "{t}");

        let small = LlmClient::compaction_transcript(&slice, None, 300);
        assert!(small.len() < 400 && small.starts_with("[… oldest part left out …]"), "{small}");
        assert!(small.contains("The handler sleeps 5 s"), "the newest part is kept");
    }

    #[tokio::test]
    async fn an_empty_summary_falls_back_to_the_extractive_one() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 1 << 20];
                let _ = sock.read(&mut buf).await;
                let body = r#"{"choices":[{"message":{"content":""},"finish_reason":"length"}]}"#;
                let response = format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = sock.write_all(response.as_bytes()).await;
            }
        });
        let client = LlmClient::new(Config {
            base_url: addr,
            api_key: "test-key".to_string(),
            model: "some-model".to_string(),
            context_window_tokens: Some(128_000),
            ..Config::default()
        });
        let mut messages = vec![Message::system("sys"), Message::user("root")];
        for i in 0..10 {
            messages.push(Message::user(format!("request number {i}")));
            messages.push(Message::assistant(format!("answer {i}"), None));
        }

        client.compact_messages(&mut messages, true).await.unwrap().expect("compacted");

        let summary = messages.iter().find_map(|m| m.text_content().filter(|t| t.contains("<CONTEXT_SUMMARY>"))).unwrap();
        assert!(summary.contains("request number 0"), "{summary}");
    }

    #[tokio::test]
    async fn test_compact_preserves_latest_user_prompt_during_heavy_tool_task() {
        let client = LlmClient::new(Config::default());
        let mut messages = vec![
            Message::system("System prompt instructions"),
            Message::user("First ancient request from hours ago"),
            Message::assistant("Ancient response", None),
            Message::user("ACTIVE DIRECTIVE: Fix the database connection pool leak!"),
        ];

        // Simulate 8 tool turns executed under this active directive (16 tool messages)
        for i in 1..=8 {
            let call_id = format!("call_{}", i);
            messages.push(Message::assistant_with_tools(
                None,
                None,
                vec![ToolCall::new(&call_id, "run_shell_command", "{\"command\":\"test\"}")],
            ));
            messages.push(Message::tool_response(&call_id, format!("Output from tool step {}", i)));
        }

        let initial_count = messages.len();
        assert_eq!(initial_count, 20); // 1 sys + 1 old user + 1 old asst + 1 active user + 16 tool msgs

        let result = client.compact_messages(&mut messages, true).await;
        assert!(result.is_ok());
        let notice = result.unwrap();
        assert!(notice.is_some(), "Expected compaction to shrink heavy tool turns after active user prompt");
        assert!(messages.len() < initial_count, "Expected message count to shrink after compaction");

        // Verify that the active user prompt was NEVER deleted or forgotten!
        let has_active_directive = messages.iter().any(|m| {
            m.role == "user" && m.text_content().unwrap_or("").contains("Fix the database connection pool leak!")
        });
        assert!(has_active_directive, "CRITICAL: The active user prompt was deleted during compaction!");

        // The latest user prompt should still be in messages
        let last_user = messages.iter().filter(|m| m.role == "user").last().unwrap();
        assert_eq!(last_user.text_content().unwrap(), "ACTIVE DIRECTIVE: Fix the database connection pool leak!");
    }

    #[test]
    fn context_tokens_uses_the_reported_size_until_a_compaction() {
        let client = LlmClient::new(Config::default());
        let messages = vec![Message::system("sys"), Message::user("hi"), Message::user("hello there")];
        assert_eq!(client.context_tokens(&messages), LlmClient::estimate_messages_tokens(&messages));
        client.note_prompt_size(&Usage { prompt_tokens: 50_000, ..Default::default() }, 2);
        assert_eq!(client.context_tokens(&messages), 50_000 + LlmClient::estimate_messages_tokens(&messages[2..]));
        assert_eq!(client.context_tokens(&messages[..1]), LlmClient::estimate_messages_tokens(&messages[..1]));
    }

    #[test]
    fn compaction_transcript_limit_scales_down_for_smaller_context_windows() {
        let mut small = Config::default();
        small.active_provider = Some("openai".to_string());
        small.model = "gpt-4o".to_string();
        small.context_window_tokens = Some(32_000);
        let limit_32k = LlmClient::compaction_transcript_limit(&small);
        assert!(limit_32k <= 60_000 && limit_32k >= 12_000, "32k window limit: {limit_32k}");

        small.context_window_tokens = Some(128_000);
        let limit_128k = LlmClient::compaction_transcript_limit(&small);
        assert!(limit_128k < COMPACTION_TRANSCRIPT_CHARS, "128k window must stay below 400k chars: {limit_128k}");

        let ds = Config::default();
        assert_eq!(LlmClient::compaction_transcript_limit(&ds), COMPACTION_TRANSCRIPT_CHARS);
    }

    #[tokio::test]
    async fn auto_compact_does_not_recompact_every_turn_when_anchors_stay_above_threshold() {
        let cfg = Config {
            auto_compact: true,
            compact_threshold_tokens: Some(10_000),
            context_window_tokens: Some(16_000),
            api_key: String::new(),
            ..Config::default()
        };
        let client = LlmClient::new(cfg);
        let huge_root = "R".repeat(32_000); // ~10,667 tokens alone (> 10_000 threshold)
        let mut messages = vec![
            Message::system("sys"),
            Message::user(huge_root),
            Message::system("<CONTEXT_SUMMARY>\nprevious summary\n</CONTEXT_SUMMARY>"),
            Message::assistant("small step 1", None),
            Message::user("small follow-up"),
            Message::assistant("small answer 1", None),
            Message::assistant("small answer 2", None),
            Message::assistant("small answer 3", None),
            Message::assistant("small answer 4", None),
        ];
        // Even though total tokens exceed 10_000, the turns between `<CONTEXT_SUMMARY>` and the
        // tail hold almost nothing (< 2_000 tokens), so auto-compact must NOT thrash every turn.
        let res = client.compact_messages(&mut messages, false).await.unwrap();
        assert!(res.is_none(), "expected anti-thrashing guard to skip futile re-compaction, got {res:?}");
    }

    #[tokio::test]
    async fn cancelling_aborts_in_flight_compaction_immediately() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            let Ok((_sock, _)) = listener.accept().await else { return };
            // Hold connection open without answering to simulate a slow 100% compaction call
            tokio::time::sleep(Duration::from_secs(30)).await;
        });
        let client = LlmClient::new(Config {
            base_url: addr,
            api_key: "test-key".to_string(),
            model: "some-model".to_string(),
            context_window_tokens: Some(128_000),
            ..Config::default()
        });
        let mut messages = vec![Message::system("sys"), Message::user("root")];
        for i in 0..8 {
            messages.push(Message::user(format!("turn {i}")));
            messages.push(Message::assistant(format!("ans {i}"), None));
        }
        let cancel = CancellationToken::new();
        let stopper = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            stopper.cancel();
        });
        let started = std::time::Instant::now();
        let res = client.compact_messages_cancellable(&mut messages, true, Some(&cancel)).await;
        assert!(res.is_err(), "expected cancelled error");
        assert!(started.elapsed() < Duration::from_secs(2), "took {:?}", started.elapsed());
    }

    #[tokio::test]
    async fn overflow_at_100_percent_recovers_with_few_huge_messages_and_tracks_prompt_size() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = format!("http://{}", listener.local_addr().unwrap());
        let calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_srv = calls.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                let n = calls_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 256 * 1024];
                    let _ = sock.read(&mut buf).await;
                    let response = if n == 0 {
                        // 1st POST: initial chat request overflows 100%
                        let body = r#"{"error":{"message":"This model's maximum context length is 16000 tokens"}}"#;
                        format!("HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body)
                    } else if n == 1 {
                        // 2nd POST: compaction summary request
                        let body = r#"{"choices":[{"message":{"content":"Summary of middle turns"},"finish_reason":"stop"}]}"#;
                        format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body)
                    } else {
                        // 3rd POST: retried chat stream succeeds and reports prompt_tokens
                        let body = "data: {\"choices\":[{\"delta\":{\"content\":\"recovered\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":4200,\"completion_tokens\":5,\"total_tokens\":4205}}\n\ndata: [DONE]\n\n";
                        format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body)
                    };
                    let _ = sock.write_all(response.as_bytes()).await;
                });
            }
        });

        let client = LlmClient::new(Config {
            base_url: addr,
            api_key: "test-key".to_string(),
            model: "some-model".to_string(),
            auto_compact: false,
            context_window_tokens: Some(128_000),
            ..Config::default()
        });
        // Only 5 messages (< 8!), which previously failed to compact on 100% overflow
        let messages = vec![
            Message::system("sys"),
            Message::user(format!("root {}", "A".repeat(12_000))),
            Message::assistant(format!("old reply {}", "B".repeat(18_000)), None),
            Message::assistant(format!("old reply 2 {}", "C".repeat(18_000)), None),
            Message::user("latest question"),
        ];

        let mut rx = client.stream_chat(messages, None, CancellationToken::new()).await.unwrap();
        let mut saw_compacting = false;
        let mut compacted_len = None;
        let mut answer = String::new();
        while let Some(ev) = rx.recv().await {
            match ev {
                StreamEvent::Compacting => saw_compacting = true,
                StreamEvent::ContextCompacted { compacted_messages, .. } => {
                    compacted_len = Some(compacted_messages.len());
                }
                StreamEvent::ContentDelta(d) => answer.push_str(&d),
                _ => {}
            }
        }
        assert!(saw_compacting, "expected StreamEvent::Compacting before overflow retry");
        let c_len = compacted_len.expect("expected ContextCompacted on overflow recovery");
        assert_eq!(answer, "recovered");
        // Verify `last_prompt` recorded the post-overflow `retry_sent` (c_len + 1), not None!
        let probe: Vec<Message> = (0..=c_len).map(|_| Message::user("x")).collect();
        assert_eq!(client.context_tokens(&probe), 4200);
    }

    #[tokio::test]
    async fn compaction_ignores_synthetic_image_messages() {
        let client = LlmClient::new(Config::default());
        let mut messages = vec![
            Message::system("System prompt instructions"),
            Message::user("Initial anchor request"),
            Message::assistant("Initial answer", None),
            Message::user("ACTIVE DIRECTIVE: Inspect the screenshot and fix layout"),
        ];
        for i in 1..=6 {
            let call_id = format!("call_{}", i);
            messages.push(Message::assistant_with_tools(
                None,
                None,
                vec![ToolCall::new(&call_id, "run_shell_command", "{\"command\":\"ls\"}")],
            ));
            messages.push(Message::tool_response(&call_id, format!("Output {}", i)));
        }
        messages.push(Message::user_parts(vec![
            crate::types::ContentPart::text("[Image(s) loaded by the read_image tool: a.png]"),
            crate::types::ContentPart::image_url("data:image/png;base64,QUJD"),
        ]));

        let _ = client.compact_messages(&mut messages, true).await.unwrap();
        let has_active_directive = messages.iter().any(|m| {
            m.role == "user"
                && m.text_content()
                    .unwrap_or("")
                    .contains("ACTIVE DIRECTIVE: Inspect the screenshot and fix layout")
        });
        assert!(
            has_active_directive,
            "Compaction must not mistake a synthetic tool-image user message for the active user directive"
        );
    }

    #[test]
    fn test_provider_kind_classification() {
        let mut cfg = Config::default();
        assert_eq!(cfg.provider_kind(), crate::providers::ProviderKind::DeepSeek);

        cfg.active_provider = Some("openai".to_string());
        assert_eq!(cfg.provider_kind(), crate::providers::ProviderKind::OpenAi);

        cfg.active_provider = Some("anthropic".to_string());
        assert_eq!(cfg.provider_kind(), crate::providers::ProviderKind::Anthropic);

        cfg.active_provider = Some("google".to_string());
        assert_eq!(cfg.provider_kind(), crate::providers::ProviderKind::Google);

        cfg.active_provider = Some("github".to_string());
        assert_eq!(cfg.provider_kind(), crate::providers::ProviderKind::GitHub);

        cfg.local_llm_enabled = true;
        assert_eq!(cfg.provider_kind(), crate::providers::ProviderKind::Local);
    }

    #[test]
    fn test_google_and_openai_endpoint_resolution() {
        let mut cfg = Config::default();
        cfg.active_provider = Some("google".to_string());
        let (url, _) = cfg.endpoint();
        assert!(url.contains("generativelanguage.googleapis.com"));
        assert!(!cfg.is_deepseek_endpoint());

        cfg.active_provider = Some("openai".to_string());
        let (url_oai, _) = cfg.endpoint();
        assert!(url_oai.contains("api.openai.com"));
        assert!(!cfg.is_deepseek_endpoint());

        cfg.active_provider = Some("anthropic".to_string());
        let (url_ant, _) = cfg.endpoint();
        assert!(url_ant.contains("api.anthropic.com"));
        assert!(!cfg.is_deepseek_endpoint());

        cfg.active_provider = Some("groq".to_string());
        let (url_groq, _) = cfg.endpoint();
        assert!(url_groq.contains("api.groq.com"));
        assert_eq!(cfg.provider_kind(), crate::providers::ProviderKind::Groq);

        cfg.active_provider = Some("openrouter".to_string());
        let (url_or, _) = cfg.endpoint();
        assert!(url_or.contains("openrouter.ai"));
        assert_eq!(cfg.provider_kind(), crate::providers::ProviderKind::OpenRouter);

        cfg.active_provider = Some("mistral".to_string());
        let (url_mis, _) = cfg.endpoint();
        assert!(url_mis.contains("api.mistral.ai"));
        assert_eq!(cfg.provider_kind(), crate::providers::ProviderKind::Mistral);

        cfg.active_provider = Some("azure".to_string());
        assert_eq!(cfg.provider_kind(), crate::providers::ProviderKind::Azure);

        cfg.active_provider = None;
        cfg.base_url = "https://example.services.ai.azure.com/openai/v1".to_string();
        assert_eq!(cfg.provider_kind(), crate::providers::ProviderKind::Azure);
    }

    #[test]
    fn test_model_inference_without_explicit_provider() {
        let mut cfg = Config::default();
        cfg.active_provider = None;
        cfg.model = "gemini-3.5-flash-lite".to_string();
        let (url, _) = cfg.endpoint();
        assert!(url.contains("generativelanguage.googleapis.com"));
        assert_eq!(cfg.provider_kind(), crate::providers::ProviderKind::Google);

        cfg.model = "claude-3-7-sonnet-20250219".to_string();
        let (url_ant, _) = cfg.endpoint();
        assert!(url_ant.contains("api.anthropic.com"));
        assert_eq!(cfg.provider_kind(), crate::providers::ProviderKind::Anthropic);

        cfg.model = "gpt-4o".to_string();
        let (url_oai, _) = cfg.endpoint();
        assert!(url_oai.contains("api.openai.com"));
        assert_eq!(cfg.provider_kind(), crate::providers::ProviderKind::OpenAi);
    }

    #[test]
    fn transcript_cut_keeps_the_earlier_summary() {
        let slice: Vec<Message> = (0..200).map(|i| Message::user(format!("turn {i} {}", "x".repeat(900)))).collect();
        let transcript = LlmClient::compaction_transcript(&slice, Some("EARLIER GOAL"), 20_000);
        assert!(transcript.starts_with("[EARLIER SUMMARY]\nEARLIER GOAL"));
        assert!(transcript.contains("oldest part left out") && transcript.contains("turn 199"));
        assert!(transcript.len() <= 20_100, "{}", transcript.len());
    }

    #[test]
    fn history_cap_drops_turns_before_the_summary() {
        let mut messages = vec![
            Message::system("system prompt"),
            Message::user("root"),
            Message::system("<CONTEXT_SUMMARY>\nwhat happened\n</CONTEXT_SUMMARY>"),
        ];
        for i in 0..6 {
            messages.push(Message::assistant(format!("step {i} {}", "y".repeat(3_000)), None));
        }
        messages.push(Message::user("latest"));
        LlmClient::cap_history_with_limit(&mut messages, 3_500);
        let texts: Vec<String> = messages.iter().filter_map(|m| m.text_content().map(str::to_string)).collect();
        assert!(texts.iter().any(|t| t.contains("<CONTEXT_SUMMARY>")), "{texts:?}");
        assert!(texts.iter().any(|t| t == "latest"));
        assert!(!texts.iter().any(|t| t.starts_with("step 0")));
    }

    #[test]
    fn azure_deepseek_reasoning_effort_maps_to_allowed_values() {
        assert_eq!(normalize_azure_deepseek_reasoning_effort("none"), "none");
        assert_eq!(normalize_azure_deepseek_reasoning_effort("off"), "none");
        assert_eq!(normalize_azure_deepseek_reasoning_effort("false"), "none");
        assert_eq!(normalize_azure_deepseek_reasoning_effort("low"), "high");
        assert_eq!(normalize_azure_deepseek_reasoning_effort("minimal"), "high");
        assert_eq!(normalize_azure_deepseek_reasoning_effort("medium"), "high");
        assert_eq!(normalize_azure_deepseek_reasoning_effort("high"), "high");
        assert_eq!(normalize_azure_deepseek_reasoning_effort("xhigh"), "high");
        assert_eq!(normalize_azure_deepseek_reasoning_effort("max"), "max");
        assert_eq!(normalize_azure_deepseek_reasoning_effort(""), "high");
    }
}

/// Azure AI Foundry's DeepSeek deployments only accept `none`, `high`, and `max`
/// (rejecting `low`, `minimal`, `medium`, `xhigh`, and `off`).
fn normalize_azure_deepseek_reasoning_effort(effort: &str) -> &'static str {
    match effort.trim().to_ascii_lowercase().as_str() {
        "none" | "off" | "false" => "none",
        "max" => "max",
        _ => "high",
    }
}

#[cfg(test)]
mod overflow_tests {
    use super::is_context_overflow_error;

    #[test]
    fn recognises_context_overflow_but_not_rate_limits() {
        assert!(is_context_overflow_error("API error (400): This model's maximum context length is 131072 tokens"));
        assert!(is_context_overflow_error("prompt is too long: 250000 tokens > 200000 maximum"));
        assert!(is_context_overflow_error("code: context_length_exceeded"));
        assert!(!is_context_overflow_error("Rate limit or quota exceeded (429 Too Many Requests) from DeepSeek."));
        assert!(!is_context_overflow_error("Too many tokens per minute"));
    }
}

#[cfg(test)]
mod image_note_tests {
    use super::LlmClient;
    use crate::types::{ContentPart, Message, MessageContent};

    #[test]
    fn text_only_models_get_a_note_instead_of_the_image() {
        let mut messages = vec![
            Message::user("plain"),
            Message::user_parts(vec![
                ContentPart::text("what is this? [Image #1]"),
                ContentPart::image_url("data:image/png;base64,AAAA"),
            ]),
        ];
        LlmClient::replace_images_with_notes(&mut messages);
        assert_eq!(messages[0].text_content(), Some("plain"));
        let converted = messages[1].text_content().expect("now plain text");
        assert!(converted.starts_with("what is this? [Image #1]"));
        assert!(converted.contains("cannot see images"));
        assert!(converted.contains("do not search the disk"));
        assert!(!converted.contains("base64"));
    }

    #[test]
    fn rejections_of_image_input_are_recognised() {
        use super::is_image_rejection_error;
        assert!(is_image_rejection_error("API error (400): unknown variant `image_url`, expected `text`"));
        assert!(is_image_rejection_error("This model does not support image input"));
        assert!(!is_image_rejection_error("Rate limit or quota exceeded (429 Too Many Requests)"));
        assert!(!is_image_rejection_error("maximum context length is 131072 tokens"));
    }

    #[test]
    fn a_prompt_with_images_keeps_its_words_for_titles_and_digests() {
        let msg = Message::user_parts(vec![
            ContentPart::text("look at [Image #1]"),
            ContentPart::image_url("data:image/png;base64,AAAA"),
        ]);
        assert_eq!(msg.text_content(), None);
        assert_eq!(msg.display_text().as_deref(), Some("look at [Image #1]"));
        assert!(matches!(msg.content, Some(MessageContent::Parts(_))));
    }
}

#[cfg(test)]
mod image_fallback_tests {
    use super::*;
    use crate::types::ContentPart;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Serves two requests: a 400 that rejects image input, then a normal streamed answer. Returns
    /// the address and the bodies of the requests it received.
    async fn mock_server() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = format!("http://{}", listener.local_addr().unwrap());
        let bodies = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let seen = bodies.clone();
        tokio::spawn(async move {
            for attempt in 0..2 {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                let mut buf = vec![0u8; 256 * 1024];
                let mut total = 0;
                loop {
                    let n = sock.read(&mut buf[total..]).await.unwrap_or(0);
                    total += n;
                    let text = String::from_utf8_lossy(&buf[..total]).to_string();
                    let done = text.split_once("\r\n\r\n").is_some_and(|(head, body)| {
                        let len = head
                            .lines()
                            .find_map(|l| l.to_ascii_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap_or(0)))
                            .unwrap_or(0);
                        body.len() >= len
                    });
                    if n == 0 || done {
                        seen.lock().unwrap().push(text);
                        break;
                    }
                }
                let response = if attempt == 0 {
                    let body = r#"{"error":{"message":"Failed to deserialize the JSON body: unknown variant `image_url`, expected `text`"}}"#;
                    format!("HTTP/1.1 400 Bad Request\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body)
                } else {
                    let body = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
                    format!("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}", body.len(), body)
                };
                let _ = sock.write_all(response.as_bytes()).await;
            }
        });
        (addr, bodies)
    }

    #[tokio::test]
    async fn a_model_that_rejects_images_gets_the_conversation_with_a_note_instead() {
        let (addr, bodies) = mock_server().await;
        let cfg = Config {
            base_url: addr,
            api_key: "test-key".to_string(),
            model: "some-text-model".to_string(),
            // Pinned, so no window lookup takes the mock server's first connection.
            context_window_tokens: Some(128_000),
            ..Config::default()
        };
        let client = LlmClient::new(cfg);
        let messages = vec![
            Message::system("sys"),
            Message::user_parts(vec![
                ContentPart::text("what is this? [Image #1]"),
                ContentPart::image_url("data:image/png;base64,AAAA"),
            ]),
        ];

        let mut rx = client.stream_chat(messages, None, CancellationToken::new()).await.unwrap();
        let mut events = Vec::new();
        while let Some(ev) = rx.recv().await {
            events.push(ev);
        }

        assert!(events.iter().any(|e| matches!(e, StreamEvent::Notice(n) if n.contains("rejected the image"))), "{events:?}");
        assert!(events.iter().any(|e| matches!(e, StreamEvent::ContentDelta(t) if t == "ok")), "{events:?}");
        assert!(!events.iter().any(|e| matches!(e, StreamEvent::Error(_))), "{events:?}");

        let bodies = bodies.lock().unwrap();
        assert_eq!(bodies.len(), 2);
        assert!(bodies[0].contains("image_url") && bodies[0].contains("AAAA"));
        assert!(!bodies[1].contains("AAAA") && bodies[1].contains("do not search the disk"));
    }

    #[test]
    fn a_generation_failure_chunk_becomes_an_error() {
        let data = r#"{"error":{"message":"The model failed to generate a complete response. Please retry.","type":"api_error"},"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":5,"total_tokens":15}}"#;
        let events = parse_openai_sse_data(data).unwrap();
        assert!(matches!(events[0], StreamEvent::UsageUpdate(_)), "{events:?}");
        assert!(matches!(&events[1], StreamEvent::Error(m) if m.contains("failed to generate a complete response")), "{events:?}");
    }

    #[test]
    fn server_tool_events_are_described() {
        let started = r#"{"choices":[{"delta":{},"server_tool_event":{"type":"call_started","step":0,"call":{"index":0,"id":"s1","type":"deepseek_web_search","kind":"deep_search","action":{"type":"search","queries":["rust 2026","tokio"]}}}}]}"#;
        let events = parse_openai_sse_data(started).unwrap();
        assert!(matches!(&events[0], StreamEvent::ServerTool { id, done: false, summary } if id == "s1" && summary == "Web search: rust 2026 · tokio"), "{events:?}");

        let searched = r#"{"choices":[{"delta":{},"server_tool_event":{"type":"call_completed","step":0,"call":{"index":0,"id":"s1","status":"completed","sources":[{"url":"a"},{"url":"b"}]}}}]}"#;
        let events = parse_openai_sse_data(searched).unwrap();
        assert!(matches!(&events[0], StreamEvent::ServerTool { done: true, summary, .. } if summary == "2 sources"), "{events:?}");

        let opened = r#"{"choices":[{"delta":{},"server_tool_event":{"type":"call_completed","step":1,"call":{"index":0,"id":"s2","status":"completed","page":{"url":"https://example.com","title":"Example Domain"}}}}]}"#;
        let events = parse_openai_sse_data(opened).unwrap();
        assert!(matches!(&events[0], StreamEvent::ServerTool { summary, .. } if summary == "Example Domain"), "{events:?}");

        let failed = r#"{"choices":[{"delta":{},"server_tool_event":{"type":"call_completed","step":1,"call":{"id":"s3","status":"failed","error":{"code":"unavailable"}}}}]}"#;
        let events = parse_openai_sse_data(failed).unwrap();
        assert!(matches!(&events[0], StreamEvent::ServerTool { summary, .. } if summary == "failed (unavailable)"), "{events:?}");

        let reasoning_done = r#"{"choices":[{"delta":{},"server_tool_event":{"type":"step_reasoning_done","step":0}}]}"#;
        assert!(parse_openai_sse_data(reasoning_done).unwrap().is_empty());

        assert_eq!(join_server_tool_summary(Some("Web search: x".into()), "2 sources"), "Web search: x — 2 sources");
        assert_eq!(join_server_tool_summary(Some("Opened https://a".into()), ""), "Opened https://a");
        assert_eq!(join_server_tool_summary(None, "failed (unavailable)"), "Web tool — failed (unavailable)");
    }

    #[test]
    fn the_last_deepseek_chunk_carries_title_server_calls_and_refusal() {
        let data = r#"{"choices":[{"delta":{"title":" Mutex en Rust ","server_tool_calls":[{"index":0,"calls":[{"id":"s1","signature":"abc"}]}],"refusal":"The following images were blocked"},"finish_reason":"stop"}]}"#;
        let events = parse_openai_sse_data(data).unwrap();
        assert!(events.iter().any(|e| matches!(e, StreamEvent::Title(t) if t == "Mutex en Rust")), "{events:?}");
        assert!(events.iter().any(|e| matches!(e, StreamEvent::ServerToolCalls(v) if v[0]["calls"][0]["signature"] == "abc")), "{events:?}");
        assert!(events.iter().any(|e| matches!(e, StreamEvent::Notice(n) if n.contains("images were blocked"))), "{events:?}");
    }

    #[test]
    fn deepseek_web_tools_join_the_function_tools() {
        let mut body = serde_json::json!({"tools": [{"type": "function", "function": {"name": "read_file"}}]});
        with_deepseek_web_tools(&mut body);
        let types: Vec<&str> = body["tools"].as_array().unwrap().iter().map(|t| t["type"].as_str().unwrap()).collect();
        assert_eq!(types, ["function", "deepseek_web_search", "deepseek_read_url"]);

        let mut bare = serde_json::json!({"model": "deepseek-flash"});
        with_deepseek_web_tools(&mut bare);
        assert_eq!(bare["tools"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn dedup_and_sort_tools_sorts_and_drops_duplicates() {
        let mk = |name: &str| ToolDefinition {
            tool_type: "function".to_string(),
            function: FunctionDefinition {
                name: name.to_string(),
                description: String::new(),
                parameters: serde_json::json!({}),
            },
        };
        let mut tools = vec![mk("zeta"), mk("alpha"), mk("zeta"), mk("beta"), mk("alpha")];
        LlmClient::dedup_and_sort_tools(&mut tools);
        let names: Vec<&str> = tools.iter().map(|t| t.function.name.as_str()).collect();
        assert_eq!(names, vec!["alpha", "beta", "zeta"]);
    }

    #[test]
    fn deepseek_pro_omits_flash_only_features() {
        let mut cfg = Config::default();
        cfg.model = "deepseek-v4-pro".to_string();
        cfg.reasoning_effort = "high".to_string();
        cfg.deepseek_web_tools = true;

        let mut prior_assistant = Message::assistant("earlier", None);
        prior_assistant.server_tool_calls = Some(serde_json::json!([{"index": 0, "calls": [{"id": "s1"}]}]));
        let first_turn = vec![Message::system("sys"), Message::user("hola, revisa esto por favor")];
        let tools = Some(vec![ToolDefinition {
            tool_type: "function".to_string(),
            function: FunctionDefinition {
                name: "web_search".to_string(),
                description: String::new(),
                parameters: serde_json::json!({}),
            },
        }]);

        let (api_model, bytes) = build_chat_completion_body(
            &cfg,
            true,
            crate::providers::ProviderKind::DeepSeek,
            &ReasoningCache::new(),
            first_turn,
            tools,
            chrono::NaiveDate::from_ymd_opt(2026, 11, 25).unwrap(),
            false,
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(api_model, "deepseek-v4-pro");
        assert_eq!(v["model"], "deepseek-v4-pro");
        assert!(v.get("title").is_none(), "Pro must not receive title: {v}");
        let roles: Vec<&str> = v["messages"].as_array().unwrap().iter().map(|m| m["role"].as_str().unwrap()).collect();
        assert!(!roles.contains(&"latest_reminder"), "Pro must not receive latest_reminder: {roles:?}");
        let tool_types: Vec<&str> = v["tools"].as_array().unwrap().iter().map(|t| t["type"].as_str().unwrap()).collect();
        assert_eq!(tool_types, vec!["function"]);
        assert_eq!(v["tools"][0]["function"]["name"], "web_search");

        let (_, follow_bytes) = build_chat_completion_body(
            &cfg,
            true,
            crate::providers::ProviderKind::DeepSeek,
            &ReasoningCache::new(),
            vec![Message::system("sys"), Message::user("q1"), prior_assistant, Message::user("q2")],
            None,
            chrono::NaiveDate::from_ymd_opt(2026, 11, 25).unwrap(),
            false,
        )
        .unwrap();
        let fv: serde_json::Value = serde_json::from_slice(&follow_bytes).unwrap();
        assert!(fv["messages"][2].get("server_tool_calls").is_none());
    }

    #[test]
    fn deepseek_flash_and_1017_alias_keep_flash_features_without_app_reminder_poisoning() {
        for model in ["deepseek-flash", "deepseek-v4.1-flash-1017", "deepseek-v4.1-flash-1214"] {
            let mut cfg = Config::default();
            cfg.model = model.to_string();
            cfg.reasoning_effort = "high".to_string();
            cfg.deepseek_web_tools = true;
            let (api_model, bytes) = build_chat_completion_body(
                &cfg,
                true,
                crate::providers::ProviderKind::DeepSeek,
                &ReasoningCache::new(),
                vec![Message::system("sys"), Message::user("hola, qué hay para hoy")],
                None,
                chrono::NaiveDate::from_ymd_opt(2026, 11, 25).unwrap(),
                false,
            )
            .unwrap();
            let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert_eq!(api_model, "deepseek-flash");
            assert_eq!(v["model"], "deepseek-flash");
            assert_eq!(v["title"]["enabled"], true);
            let roles: Vec<&str> = v["messages"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["role"].as_str().unwrap())
                .collect();
            assert!(
                !roles.contains(&"latest_reminder"),
                "App latest_reminder must not be injected into agent/CLI sessions: {roles:?}"
            );
            assert!(
                v["messages"][0]["content"]
                    .as_str()
                    .unwrap_or_default()
                    .contains("STILL running locally on the user's PC"),
                "server web prompt note must anchor local tool availability"
            );
            assert_eq!(v["tools"].as_array().unwrap().len(), 2);
        }
    }

    #[test]
    fn trailing_task_done_system_notice_becomes_user() {
        let mut cfg = Config::default();
        cfg.model = "deepseek-flash".to_string();
        let (_, bytes) = build_chat_completion_body(
            &cfg,
            true,
            crate::providers::ProviderKind::DeepSeek,
            &ReasoningCache::new(),
            vec![
                Message::system("sys"),
                Message::user("ejecuta el build en segundo plano"),
                Message::assistant("Lanzado.", None),
                Message::system("TASK_DONE|42|0|2.1s\nfinished ok"),
            ],
            None,
            chrono::NaiveDate::from_ymd_opt(2026, 12, 13).unwrap(),
            false,
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        let roles: Vec<&str> = v["messages"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["role"].as_str().unwrap())
            .collect();
        assert_eq!(roles, vec!["system", "user", "assistant", "user"]);
    }

    #[test]
    fn deepseek_flash_strips_stale_server_tool_calls_and_reasoning_when_disabled() {
        let mut cfg = Config::default();
        cfg.model = "deepseek-flash".to_string();
        cfg.reasoning_effort = "off".to_string();
        cfg.deepseek_web_tools = false;

        let mut prior = Message::assistant_with_tools(
            Some("Searched.".into()),
            Some("prior reasoning".into()),
            vec![ToolCall::new("c1", "read_file", r#"{"file_path":"a.txt"}"#)],
        );
        prior.server_tool_calls = Some(serde_json::json!([{"index": 0, "calls": [{"id": "s1"}]}]));
        let tools = Some(vec![ToolDefinition {
            tool_type: "function".to_string(),
            function: FunctionDefinition {
                name: "read_file".to_string(),
                description: String::new(),
                parameters: serde_json::json!({}),
            },
        }]);

        let (_, bytes) = build_chat_completion_body(
            &cfg,
            true,
            crate::providers::ProviderKind::DeepSeek,
            &ReasoningCache::new(),
            vec![
                Message::system("sys"),
                Message::user("q1"),
                prior,
                Message::tool_response("c1", "ok"),
                Message::user("q2"),
            ],
            tools,
            chrono::NaiveDate::from_ymd_opt(2026, 12, 15).unwrap(),
            false,
        )
        .unwrap();
        let v: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(v["thinking"]["type"], "disabled");
        assert!(
            v["messages"][2].get("server_tool_calls").is_none(),
            "stale server_tool_calls must be stripped when server web tools / thinking are disabled"
        );
        assert!(
            v["messages"][2].get("reasoning_content").is_none(),
            "reasoning_content must be omitted when thinking is disabled"
        );
    }

    #[test]
    fn runtime_notifications_are_preserved_across_all_wire_formats() {
        let messages = vec![
            Message::system("base system prompt"),
            Message::user("start job"),
            Message::assistant("running", None),
            Message::system("TASK_WAITING_INPUT|99|10s|quiet\nEnter passphrase:"),
            Message::system("SCHEDULE_FIRED|sched_1|TIMER|1|in 5m\nCheck status"),
        ];

        // 1. OpenAI / DeepSeek Chat Completions
        let cfg = Config::default();
        let (_, body_bytes) = build_chat_completion_body(
            &cfg,
            false,
            crate::providers::ProviderKind::DeepSeek,
            &ReasoningCache::new(),
            messages.clone(),
            None,
            chrono::NaiveDate::from_ymd_opt(2026, 12, 15).unwrap(),
            false,
        )
        .unwrap();
        let body_str = String::from_utf8(body_bytes).unwrap();
        assert!(body_str.contains("TASK_WAITING_INPUT|99"), "{body_str}");
        assert!(body_str.contains("SCHEDULE_FIRED|sched_1"), "{body_str}");

        // 2. Anthropic Messages API (chronological timeline, not hoisted into top-level system)
        let (anth_sys, anth_msgs, _) =
            crate::anthropic::convert_messages_and_tools(&messages, None);
        let anth_sys_str = anth_sys.unwrap_or_default();
        assert!(!anth_sys_str.contains("TASK_WAITING_INPUT|99"));
        assert!(!anth_sys_str.contains("SCHEDULE_FIRED|sched_1"));
        let anth_msgs_json = serde_json::to_string(&anth_msgs).unwrap();
        assert!(anth_msgs_json.contains("TASK_WAITING_INPUT|99"), "{anth_msgs_json}");
        assert!(anth_msgs_json.contains("SCHEDULE_FIRED|sched_1"), "{anth_msgs_json}");

        // 3. Responses API (chronological input items, not hoisted into instructions)
        let resp_body = crate::responses_api::build_responses_request(
            "gpt-5",
            &messages,
            None,
            "medium",
        );
        let instructions = resp_body["instructions"].as_str().unwrap_or("");
        assert!(!instructions.contains("TASK_WAITING_INPUT|99"));
        assert!(!instructions.contains("SCHEDULE_FIRED|sched_1"));
        let input_json = serde_json::to_string(&resp_body["input"]).unwrap();
        assert!(input_json.contains("TASK_WAITING_INPUT|99"), "{input_json}");
        assert!(input_json.contains("SCHEDULE_FIRED|sched_1"), "{input_json}");
    }

    #[test]
    fn subagent_fork_isolates_last_prompt_and_shares_usage_meter() {
        let parent = LlmClient::new(Config::default());
        parent.note_prompt_size(&Usage { prompt_tokens: 180_000, ..Default::default() }, 2);
        let probe = vec![Message::system("sys"), Message::user("hi")];
        assert_eq!(parent.context_tokens(&probe), 180_000);

        let mut pro_cfg = parent.get_config();
        pro_cfg.model = "deepseek-v4-pro".to_string();
        let child = parent.fork_for_subagent(Some(pro_cfg));
        // Child must NOT inherit parent's 180k last_prompt.
        assert_eq!(child.context_tokens(&probe), LlmClient::estimate_messages_tokens(&probe));
        assert!(child.suppress_title);

        // Child recording usage on an overridden model rolls up into parent's shared UsageMeter.
        let child_usage = Usage {
            prompt_tokens: 10_000,
            completion_tokens: 500,
            total_tokens: 10_500,
            prompt_cache_hit_tokens: 8_000,
            prompt_cache_miss_tokens: 2_000,
        };
        child.record_usage("deepseek-v4-pro", &child_usage);
        assert_eq!(parent.spend().usage.total_tokens, 10_500);
        assert!(parent.spend().cost > 0.0);

        // Clearing last_prompt on parent drops stale observation cleanly.
        parent.clear_last_prompt();
        assert_eq!(parent.context_tokens(&probe), LlmClient::estimate_messages_tokens(&probe));
    }

    #[test]
    fn deepseek_requests_bound_max_tokens_and_isolated_side_query_disables_thinking() {
        let mut cfg = Config::default();
        cfg.model = "deepseek-flash".to_string();
        cfg.reasoning_effort = "high".to_string();
        let (_, bytes_thinking) = build_chat_completion_body(
            &cfg,
            true,
            crate::providers::ProviderKind::DeepSeek,
            &ReasoningCache::new(),
            vec![Message::system("sys"), Message::user("hello")],
            None,
            chrono::NaiveDate::from_ymd_opt(2026, 12, 22).unwrap(),
            false,
        )
        .unwrap();
        let v_think: serde_json::Value = serde_json::from_slice(&bytes_thinking).unwrap();
        assert_eq!(v_think["max_tokens"], 32_768);
        assert_eq!(v_think["title"]["enabled"], true);

        let side = LlmClient::new(cfg).isolated_side_query();
        let side_cfg = side.get_config();
        assert_eq!(side_cfg.reasoning_effort, "none");
        assert_eq!(side_cfg.max_output_tokens, Some(4_096));
        assert!(side.suppress_title);

        let (_, bytes_side) = build_chat_completion_body(
            &side_cfg,
            true,
            crate::providers::ProviderKind::DeepSeek,
            &ReasoningCache::new(),
            vec![Message::system("sys"), Message::user("quick question")],
            None,
            chrono::NaiveDate::from_ymd_opt(2026, 12, 22).unwrap(),
            side.suppress_title,
        )
        .unwrap();
        let v_side: serde_json::Value = serde_json::from_slice(&bytes_side).unwrap();
        assert_eq!(v_side["thinking"]["type"], "disabled");
        assert_eq!(v_side["max_tokens"], 4_096);
        assert!(v_side.get("title").is_none());
    }

    #[tokio::test]
    async fn transient_retry_does_not_repeat_compaction_calls() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = format!("http://{}", listener.local_addr().unwrap());
        let compact_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let chat_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let compact_srv = compact_calls.clone();
        let chat_srv = chat_calls.clone();

        tokio::spawn(async move {
            loop {
                let Ok((mut sock, _)) = listener.accept().await else { return };
                let compact_srv = compact_srv.clone();
                let chat_srv = chat_srv.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 256 * 1024];
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let is_compaction = !req.contains("\"stream\":true");
                    let response = if is_compaction {
                        compact_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        let body = r#"{"choices":[{"message":{"content":"Compacted summary"},"finish_reason":"stop"}]}"#;
                        format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                            body.len(),
                            body
                        )
                    } else {
                        let attempt = chat_srv.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        if attempt == 0 {
                            let body = r#"{"error":{"message":"Service temporarily unavailable"}}"#;
                            format!(
                                "HTTP/1.1 503 Service Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            )
                        } else {
                            let body = "data: {\"choices\":[{\"delta\":{\"content\":\"ok\"},\"finish_reason\":null}]}\n\ndata: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":1200,\"completion_tokens\":2,\"total_tokens\":1202}}\n\ndata: [DONE]\n\n";
                            format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                body.len(),
                                body
                            )
                        }
                    };
                    let _ = sock.write_all(response.as_bytes()).await;
                });
            }
        });

        let client = LlmClient::new(Config {
            base_url: addr,
            api_key: "test-key".to_string(),
            model: "deepseek-flash".to_string(),
            auto_compact: true,
            compact_threshold_tokens: Some(5_000),
            context_window_tokens: Some(64_000),
            ..Config::default()
        });
        let mut messages = vec![Message::system("sys"), Message::user("root")];
        for i in 0..8 {
            messages.push(Message::user(format!("turn {i} {}", "A".repeat(4_000))));
            messages.push(Message::assistant(format!("reply {i} {}", "B".repeat(4_000)), None));
        }

        let mut rx = client.stream_chat(messages, None, CancellationToken::new()).await.unwrap();
        let mut answer = String::new();
        while let Some(ev) = rx.recv().await {
            if let StreamEvent::ContentDelta(d) = ev {
                answer.push_str(&d);
            }
        }
        assert_eq!(answer, "ok");
        assert_eq!(chat_calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(
            compact_calls.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "compaction must run at most once even when transient HTTP errors trigger retries"
        );
    }

    #[tokio::test]
    async fn complete_fim_posts_to_beta_completions_and_records_usage() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = format!("http://{}", listener.local_addr().unwrap());
        let seen_req = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let seen_srv = seen_req.clone();
        tokio::spawn(async move {
            if let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = vec![0u8; 16 * 1024];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                *seen_srv.lock().unwrap() = String::from_utf8_lossy(&buf[..n]).into_owned();
                let body = r#"{"choices":[{"text":"    if a <= 1: return a\n"}],"usage":{"prompt_tokens":12,"completion_tokens":8,"total_tokens":20}}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                let _ = sock.write_all(resp.as_bytes()).await;
            }
        });
        let client = LlmClient::new(Config {
            base_url: addr,
            api_key: "test-key".to_string(),
            model: "deepseek-flash".to_string(),
            ..Config::default()
        });
        let out = client
            .complete_fim("def fib(a):\n", "    return fib(a-1) + fib(a-2)\n", 128, CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(out, "    if a <= 1: return a\n");
        let raw = seen_req.lock().unwrap();
        assert!(raw.starts_with("POST /beta/completions "), "{raw}");
        assert!(raw.contains("\"suffix\":\"    return fib(a-1) + fib(a-2)\\n\""), "{raw}");
        assert_eq!(client.spend().usage.total_tokens, 20);
    }
}

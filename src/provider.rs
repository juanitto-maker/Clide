// ============================================
// provider.rs - Provider Abstraction & Cascade
// ============================================
// Tries providers in quality order, falling through on rate limits (429),
// server errors (5xx), or auth errors (401/403).

use anyhow::Result;
use log::{info, warn};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::openai_client::OpenAIClient;

/// HTTP client for model calls: a stalled provider must not hang a task forever.
pub fn llm_client() -> Client {
    Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(120))
        .build()
        .unwrap_or_default()
}

/// How long to try a provider last after it answered with `status`.
fn cooldown_for(status: u16) -> Option<Duration> {
    match status {
        429 => Some(Duration::from_secs(60)),
        401 | 403 | 404 => Some(Duration::from_secs(600)),
        _ => None,
    }
}

/// Wire format the provider speaks.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum ApiType {
    OpenAI,
    Gemini,
}

/// Configuration for a single provider, as loaded from config.yaml.
#[derive(Debug, Clone)]
pub struct ProviderConfig {
    pub name: String,
    pub api_type: ApiType,
    pub api_base: String,
    pub api_key: String,
    pub model: String,
    pub rpm_limit: u32,
    pub rpd_limit: u32,
}

/// YAML-friendly version that uses `api_key_env` for deferred resolution.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProviderConfigYaml {
    pub name: String,
    pub api_type: ApiType,
    pub api_base: String,
    /// The name of the key in secrets.yaml / env vars (e.g. "GROQ_API_KEY").
    pub api_key_env: String,
    pub model: String,
    #[serde(default = "default_rpm")]
    pub rpm: u32,
    #[serde(default = "default_rpd")]
    pub rpd: u32,
}

fn default_rpm() -> u32 {
    30
}
fn default_rpd() -> u32 {
    1000
}

/// The cascade: tries providers in order, falls through on errors.
pub struct ProviderCascade {
    providers: Vec<ProviderEntry>,
    /// Providers already reported to the user as broken.
    reported: Mutex<HashSet<String>>,
    /// Warnings waiting to be shown in the chat.
    notices: Mutex<Vec<String>>,
}

struct ProviderEntry {
    config: ProviderConfig,
    /// Only set for OpenAI-type providers.
    openai_client: Option<OpenAIClient>,
    /// Shared reqwest client for Gemini calls.
    http_client: Client,
    /// Until then this provider is only tried after all the others.
    cooling_until: Mutex<Option<Instant>>,
}

impl ProviderEntry {
    fn is_cooling(&self, now: Instant) -> bool {
        self.cooling_until
            .lock()
            .map(|t| t.is_some_and(|t| t > now))
            .unwrap_or(false)
    }
}

/// Unified response from any provider, already in a format the agent can use.
#[derive(Debug)]
pub struct CascadeResponse {
    /// The provider that successfully answered.
    pub provider_name: String,
    /// HTTP status (200 on success).
    pub status: u16,
    /// Tool calls in OpenAI format (may be empty).
    pub tool_calls: Vec<CascadeToolCall>,
    /// Text content (final answer), if any.
    pub text: Option<String>,
    /// Raw response value (for debugging / Gemini-specific extraction).
    pub raw: Value,
}

#[derive(Debug, Clone)]
pub struct CascadeToolCall {
    pub id: String,
    pub function_name: String,
    pub arguments: String,
}

impl ProviderCascade {
    /// Build a cascade from resolved provider configs.
    /// Providers with empty API keys are silently skipped.
    pub fn new(configs: Vec<ProviderConfig>) -> Self {
        let providers = configs
            .into_iter()
            .filter(|c| !c.api_key.is_empty())
            .map(|c| {
                let openai_client = if c.api_type == ApiType::OpenAI {
                    Some(OpenAIClient::new(
                        c.api_key.clone(),
                        c.api_base.clone(),
                        c.model.clone(),
                        c.name.clone(),
                    ))
                } else {
                    None
                };
                ProviderEntry {
                    config: c,
                    openai_client,
                    http_client: llm_client(),
                    cooling_until: Mutex::new(None),
                }
            })
            .collect::<Vec<_>>();

        if providers.is_empty() {
            warn!("ProviderCascade: no providers configured with valid API keys!");
        } else {
            info!(
                "ProviderCascade: {} provider(s) loaded: {}",
                providers.len(),
                providers
                    .iter()
                    .map(|p| format!("{} ({})", p.config.name, p.config.model))
                    .collect::<Vec<_>>()
                    .join(" → ")
            );
        }

        Self {
            providers,
            reported: Mutex::new(HashSet::new()),
            notices: Mutex::new(Vec::new()),
        }
    }

    /// Take the warnings collected since the last call.
    pub fn take_notices(&self) -> Vec<String> {
        self.notices
            .lock()
            .map(|mut n| std::mem::take(&mut *n))
            .unwrap_or_default()
    }

    /// Return the number of active providers.
    pub fn len(&self) -> usize {
        self.providers.len()
    }

    /// Summary string for logging / debug.
    pub fn summary(&self) -> String {
        self.providers
            .iter()
            .map(|p| p.config.name.clone())
            .collect::<Vec<_>>()
            .join(" → ")
    }

    /// Call the cascade with OpenAI-format messages and tools.
    ///
    /// For OpenAI-type providers the messages/tools are sent as-is.
    /// For Gemini-type providers they are translated to Gemini's format.
    ///
    /// `system_prompt` is extracted separately because Gemini uses
    /// `system_instruction` while OpenAI uses a system role message.
    pub async fn call(
        &self,
        system_prompt: &str,
        messages: &[Value],
        tools: &[Value],
    ) -> Result<CascadeResponse> {
        let mut failures: Vec<String> = Vec::new();

        // Providers that recently refused us go to the back of the queue; they
        // are never skipped outright.
        let now = Instant::now();
        let mut order: Vec<&ProviderEntry> = self.providers.iter().collect();
        order.sort_by_key(|p| p.is_cooling(now));

        for entry in order {
            let result = match entry.config.api_type {
                ApiType::OpenAI => {
                    self.call_openai(entry, system_prompt, messages, tools)
                        .await
                }
                ApiType::Gemini => {
                    self.call_gemini(entry, system_prompt, messages, tools)
                        .await
                }
            };

            let name = &entry.config.name;
            match result {
                Ok(resp) if resp.status == 200 => {
                    if let Ok(mut until) = entry.cooling_until.lock() {
                        *until = None;
                    }
                    return Ok(resp);
                }
                Ok(resp) => {
                    warn!("[{}] HTTP {}, trying next provider", name, resp.status);
                    if let Some(pause) = cooldown_for(resp.status) {
                        if let Ok(mut until) = entry.cooling_until.lock() {
                            *until = Some(Instant::now() + pause);
                        }
                    }
                    if matches!(resp.status, 401 | 403 | 404) {
                        self.report_once(name, resp.status);
                    }
                    failures.push(format!("{}: HTTP {}", name, resp.status));
                }
                Err(e) => {
                    warn!("[{}] Request failed: {}, trying next provider", name, e);
                    failures.push(format!("{}: {}", name, e));
                }
            }
        }

        if failures.is_empty() {
            return Err(anyhow::anyhow!("No providers configured"));
        }
        Err(anyhow::anyhow!("All AI providers failed — {}", failures.join("; ")))
    }

    /// Queue one chat warning per provider with a bad key or a dead model.
    fn report_once(&self, name: &str, status: u16) {
        let first = self
            .reported
            .lock()
            .map(|mut r| r.insert(name.to_string()))
            .unwrap_or(false);
        if first {
            if let Ok(mut notices) = self.notices.lock() {
                notices.push(format!(
                    "⚠️ {name} refused the request (HTTP {status}). Check its API key and model in config.yaml."
                ));
            }
        }
    }

    /// Call a Gemini-only endpoint for non-tool calls (reflection, fact extraction, summaries).
    /// Falls through cascade like `call()` but without tools.
    pub async fn call_simple(
        &self,
        system_prompt: &str,
        messages: &[Value],
    ) -> Result<CascadeResponse> {
        self.call(system_prompt, messages, &[]).await
    }

    // ── OpenAI path ──────────────────────────────────────────────────────────

    async fn call_openai(
        &self,
        entry: &ProviderEntry,
        system_prompt: &str,
        messages: &[Value],
        tools: &[Value],
    ) -> Result<CascadeResponse> {
        let client = entry
            .openai_client
            .as_ref()
            .expect("OpenAI client must exist for OpenAI-type provider");

        // Prepend system message
        let mut full_messages = vec![json!({"role": "system", "content": system_prompt})];
        full_messages.extend_from_slice(messages);

        let resp = client.chat_completion(&full_messages, tools).await?;

        Ok(CascadeResponse {
            provider_name: entry.config.name.clone(),
            status: resp.status,
            tool_calls: resp
                .tool_calls
                .into_iter()
                .map(|tc| CascadeToolCall {
                    id: tc.id,
                    function_name: tc.function_name,
                    arguments: tc.arguments,
                })
                .collect(),
            text: resp.text,
            raw: resp.raw,
        })
    }

    // ── Gemini path ──────────────────────────────────────────────────────────

    async fn call_gemini(
        &self,
        entry: &ProviderEntry,
        system_prompt: &str,
        messages: &[Value],
        tools: &[Value],
    ) -> Result<CascadeResponse> {
        // The key goes in a header: error messages and logs print the URL.
        let url = format!(
            "{}/models/{}:generateContent",
            entry.config.api_base.trim_end_matches('/'),
            entry.config.model
        );

        // Convert OpenAI messages → Gemini contents
        let contents = openai_messages_to_gemini(messages);

        // Convert OpenAI tools → Gemini tools
        let gemini_tools = openai_tools_to_gemini(tools);

        let mut body = json!({
            "system_instruction": {
                "parts": [{"text": system_prompt}]
            },
            "contents": contents,
        });

        if !gemini_tools.is_empty() {
            body["tools"] = json!([{"function_declarations": gemini_tools}]);
        }

        let resp = entry
            .http_client
            .post(&url)
            .header("x-goog-api-key", &entry.config.api_key)
            .json(&body)
            .send()
            .await?;

        let status = resp.status().as_u16();
        let body_text = resp.text().await?;
        let raw: Value = serde_json::from_str(&body_text).unwrap_or_else(|_| {
            json!({"error": {"message": format!("Non-JSON: {}", crate::truncate_utf8(&body_text, 500))}})
        });

        if status != 200 {
            return Ok(CascadeResponse {
                provider_name: entry.config.name.clone(),
                status,
                tool_calls: vec![],
                text: None,
                raw,
            });
        }

        // Check for Gemini API-level errors in 200 responses
        if raw.get("error").is_some() {
            let code = raw["error"]["code"].as_u64().unwrap_or(500) as u16;
            return Ok(CascadeResponse {
                provider_name: entry.config.name.clone(),
                status: code,
                tool_calls: vec![],
                text: None,
                raw,
            });
        }

        // Parse Gemini response → CascadeResponse
        let parts = raw["candidates"][0]["content"]["parts"]
            .as_array()
            .cloned()
            .unwrap_or_default();

        let mut tool_calls = Vec::new();
        let mut text = None;

        for part in &parts {
            if let Some(fc) = part.get("functionCall") {
                let name = fc["name"].as_str().unwrap_or("").to_string();
                let args = fc["args"].clone();
                // Gemini returns args as an object; serialize to string for consistency
                let arguments = serde_json::to_string(&args).unwrap_or_else(|_| "{}".to_string());
                tool_calls.push(CascadeToolCall {
                    id: format!("gemini_{}", tool_calls.len()),
                    function_name: name,
                    arguments,
                });
            }
            if part.get("thought").and_then(Value::as_bool) != Some(true) {
                if let Some(t) = part.get("text").and_then(Value::as_str) {
                    text.get_or_insert_with(String::new).push_str(t);
                }
            }
        }

        Ok(CascadeResponse {
            provider_name: entry.config.name.clone(),
            status: 200,
            tool_calls,
            text,
            raw,
        })
    }
}

// ── Format translation: OpenAI → Gemini ──────────────────────────────────────

/// Convert OpenAI-format messages to Gemini `contents` array.
fn openai_messages_to_gemini(messages: &[Value]) -> Vec<Value> {
    let mut contents = Vec::new();

    for msg in messages {
        let role = msg["role"].as_str().unwrap_or("user");

        match role {
            "system" => {
                // System messages are handled via system_instruction, skip here
            }
            "user" => {
                let mut parts = Vec::new();
                if let Some(content) = msg["content"].as_str() {
                    parts.push(json!({"text": content}));
                } else if let Some(content_arr) = msg["content"].as_array() {
                    // Multi-modal content (text + images)
                    for item in content_arr {
                        if item["type"].as_str() == Some("text") {
                            parts.push(json!({"text": item["text"]}));
                        } else if item["type"].as_str() == Some("image_url") {
                            // Convert OpenAI image_url format to Gemini inlineData
                            if let Some(url) = item["image_url"]["url"].as_str() {
                                if let Some(b64_data) = parse_data_url(url) {
                                    parts.push(json!({"inlineData": {
                                        "mimeType": b64_data.0,
                                        "data": b64_data.1
                                    }}));
                                }
                            }
                        }
                    }
                }
                if !parts.is_empty() {
                    contents.push(json!({"role": "user", "parts": parts}));
                }
            }
            "assistant" => {
                let mut parts = Vec::new();
                if let Some(content) = msg["content"].as_str() {
                    if !content.is_empty() {
                        parts.push(json!({"text": content}));
                    }
                }
                // Convert tool_calls → Gemini functionCall parts
                if let Some(tcs) = msg["tool_calls"].as_array() {
                    for tc in tcs {
                        let name = tc["function"]["name"].as_str().unwrap_or("");
                        let args_str = tc["function"]["arguments"].as_str().unwrap_or("{}");
                        let args: Value =
                            serde_json::from_str(args_str).unwrap_or_else(|_| json!({}));
                        parts.push(json!({"functionCall": {"name": name, "args": args}}));
                    }
                }
                if !parts.is_empty() {
                    contents.push(json!({"role": "model", "parts": parts}));
                }
            }
            "tool" => {
                // Convert OpenAI tool response → Gemini functionResponse
                let tool_call_id = msg["tool_call_id"].as_str().unwrap_or("");
                let content = msg["content"].as_str().unwrap_or("");
                // Extract function name from the tool_call_id or use a generic name
                let name = msg["name"].as_str().unwrap_or(
                    // Try to match by tool_call_id in previous messages (best effort)
                    tool_call_id,
                );
                let part = json!({"functionResponse": {
                    "name": name,
                    "response": {"output": content}
                }});
                // Gemini wants all answers to one turn's calls in one message.
                match contents.last_mut() {
                    Some(last) if last["parts"][0].get("functionResponse").is_some() => {
                        if let Some(parts) = last["parts"].as_array_mut() {
                            parts.push(part);
                        }
                    }
                    _ => contents.push(json!({"role": "user", "parts": [part]})),
                }
            }
            _ => {
                // Unknown role — treat as user text
                if let Some(content) = msg["content"].as_str() {
                    contents.push(json!({"role": "user", "parts": [{"text": content}]}));
                }
            }
        }
    }

    contents
}

/// Convert OpenAI tools array to Gemini function_declarations.
fn openai_tools_to_gemini(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .filter_map(|tool| {
            if tool["type"].as_str() == Some("function") {
                Some(tool["function"].clone())
            } else {
                None
            }
        })
        .collect()
}

/// Parse a data URL like "data:image/jpeg;base64,/9j/..." into (mime_type, base64_data).
fn parse_data_url(url: &str) -> Option<(String, String)> {
    if !url.starts_with("data:") {
        return None;
    }
    let rest = &url[5..];
    let semicolon = rest.find(';')?;
    let mime = &rest[..semicolon];
    let after_semi = &rest[semicolon + 1..];
    if !after_semi.starts_with("base64,") {
        return None;
    }
    let data = &after_semi[7..];
    Some((mime.to_string(), data.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// A one-route HTTP server.  Records each request head.
    async fn mock(status: u16, body: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let log = seen.clone();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut data = Vec::new();
                let mut buf = [0u8; 4096];
                // Read the head, then as much body as it announces.
                loop {
                    let n = sock.read(&mut buf).await.unwrap_or(0);
                    data.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&data).to_lowercase();
                    if let Some(end) = text.find("\r\n\r\n") {
                        let len: usize = text
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse().ok())
                            .unwrap_or(0);
                        if data.len() >= end + 4 + len {
                            break;
                        }
                    }
                    if n == 0 {
                        break;
                    }
                }
                log.lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&data).to_string());
                let reply = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(reply.as_bytes()).await;
            }
        });
        (base, seen)
    }

    fn gemini(name: &str, base: &str) -> ProviderConfig {
        ProviderConfig {
            name: name.to_string(),
            api_type: ApiType::Gemini,
            api_base: base.to_string(),
            api_key: "test-key-value".to_string(),
            model: "m".to_string(),
            rpm_limit: 0,
            rpd_limit: 0,
        }
    }

    const TWO_PARTS: &str =
        r#"{"candidates":[{"content":{"parts":[{"text":"one "},{"text":"two"}]}}]}"#;

    #[tokio::test]
    async fn key_travels_in_a_header_and_all_text_parts_are_kept() {
        let (base, seen) = mock(200, TWO_PARTS).await;
        let cascade = ProviderCascade::new(vec![gemini("G", &base)]);
        let resp = cascade.call("sys", &[], &[]).await.unwrap();
        assert_eq!(resp.text.as_deref(), Some("one two"));
        let request = seen.lock().unwrap()[0].clone();
        assert!(request.to_lowercase().contains("x-goog-api-key: test-key-value"));
        assert!(!request.lines().next().unwrap().contains("test-key-value"));
    }

    #[tokio::test]
    async fn refused_provider_is_reported_once_and_then_tried_last() {
        let (bad, bad_seen) = mock(401, "{}").await;
        let (good, _) = mock(200, TWO_PARTS).await;
        let cascade = ProviderCascade::new(vec![gemini("Bad", &bad), gemini("Good", &good)]);
        for _ in 0..3 {
            assert_eq!(cascade.call("s", &[], &[]).await.unwrap().provider_name, "Good");
        }
        assert_eq!(bad_seen.lock().unwrap().len(), 1);
        assert_eq!(cascade.take_notices().len(), 1);
        assert!(cascade.take_notices().is_empty());
    }

    #[test]
    fn answers_to_parallel_calls_share_one_gemini_message() {
        let call = |n: &str| json!({"id": n, "type": "function", "function": {"name": "run_command", "arguments": "{}"}});
        let out = |n: &str| json!({"role": "tool", "tool_call_id": n, "name": "run_command", "content": n});
        let contents = openai_messages_to_gemini(&[
            json!({"role": "user", "content": "go"}),
            json!({"role": "assistant", "content": null, "tool_calls": [call("a"), call("b")]}),
            out("a"),
            out("b"),
        ]);
        assert_eq!(contents.len(), 3);
        assert_eq!(contents[1]["parts"].as_array().unwrap().len(), 2);
        assert_eq!(contents[2]["parts"].as_array().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn error_lists_every_provider() {
        let (a, _) = mock(429, "{}").await;
        let (b, _) = mock(500, "{}").await;
        let cascade = ProviderCascade::new(vec![gemini("A", &a), gemini("B", &b)]);
        let err = cascade.call("s", &[], &[]).await.unwrap_err().to_string();
        assert!(err.contains("A: HTTP 429") && err.contains("B: HTTP 500"), "{err}");
    }
}

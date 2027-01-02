#[cfg(feature = "meetings")]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(feature = "meetings")]
use std::sync::Arc;
use std::time::Duration;

use crate::settings::PostProcessProvider;
use log::debug;
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE, REFERER, USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const LLM_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const LLM_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
pub const LOCAL_PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
#[cfg(feature = "meetings")]
pub const LOCAL_NOTES_TIMEOUT: Duration = Duration::from_secs(120);

#[derive(Debug, Serialize)]
struct ChatMessage {
    role: String,
    content: String,
}

#[derive(Debug, Serialize)]
struct JsonSchema {
    name: String,
    strict: bool,
    schema: Value,
}

#[derive(Debug, Serialize)]
struct ResponseFormat {
    #[serde(rename = "type")]
    format_type: String,
    json_schema: JsonSchema,
}

#[derive(Debug, Serialize, Clone, Default)]
pub struct ReasoningConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exclude: Option<bool>,
}

#[derive(Debug, Serialize)]
struct ChatCompletionRequest {
    model: String,
    messages: Vec<ChatMessage>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    response_format: Option<ResponseFormat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<ReasoningConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    chat_template_kwargs: Option<Value>,
}

#[derive(Debug, Deserialize)]
struct ChatCompletionResponse {
    choices: Vec<ChatChoice>,
}

#[derive(Debug, Deserialize)]
struct ChatChoice {
    message: ChatMessageResponse,
}

#[derive(Debug, Deserialize)]
struct ChatMessageResponse {
    content: Option<String>,
}

#[cfg(target_os = "macos")]
fn log_request_cause(category: &'static str, status: Option<u16>) {
    if let Some(status) = status {
        debug!("Provider request failed: cause={category} status={status}");
    } else {
        debug!("Provider request failed: cause={category}");
    }
}

fn request_error(message: &str, error: reqwest::Error) -> String {
    #[cfg(target_os = "macos")]
    {
        let category = if error.is_timeout() {
            "timeout"
        } else if error.is_connect() {
            "connect"
        } else if error.is_decode() {
            "decode"
        } else if error.is_body() {
            "body"
        } else if error.is_redirect() {
            "redirect"
        } else if error.is_builder() {
            "builder"
        } else if error.is_status() {
            "http_status"
        } else if error.is_request() {
            "request"
        } else {
            "other"
        };
        log_request_cause(category, error.status().map(|status| status.as_u16()));
        message.to_string()
    }
    #[cfg(not(target_os = "macos"))]
    {
        format!("{message}: {error}")
    }
}

fn header_error(message: &str, _error: reqwest::header::InvalidHeaderValue) -> String {
    #[cfg(target_os = "macos")]
    {
        log_request_cause("invalid_header", None);
        message.to_string()
    }
    #[cfg(not(target_os = "macos"))]
    {
        format!("{message}: {_error}")
    }
}

#[derive(Debug)]
pub enum LlmRequestError {
    #[cfg(target_os = "macos")]
    ProviderResponseContainedKey,
    Request(String),
}

impl From<String> for LlmRequestError {
    fn from(message: String) -> Self {
        Self::Request(message)
    }
}

impl std::fmt::Display for LlmRequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(target_os = "macos")]
            Self::ProviderResponseContainedKey => f.write_str("provider_response_contained_key"),
            Self::Request(message) => f.write_str(message),
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn reflects_key(value: &str, key: &str) -> bool {
    !key.is_empty() && value.contains(key)
}

/// Build headers for API requests based on provider type
fn build_headers(provider: &PostProcessProvider, api_key: &str) -> Result<HeaderMap, String> {
    let mut headers = HeaderMap::new();

    // Common headers
    headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
    headers.insert(
        REFERER,
        HeaderValue::from_static("https://github.com/coco-research/Coco-Voice"),
    );
    headers.insert(
        USER_AGENT,
        HeaderValue::from_static("CocoVoice/1.0 (+https://github.com/coco-research/Coco-Voice)"),
    );
    headers.insert("X-Title", HeaderValue::from_static("Coco Voice"));

    // Provider-specific auth headers
    if !api_key.is_empty() {
        if provider.id == "anthropic" {
            let mut header = HeaderValue::from_str(api_key)
                .map_err(|e| header_error("Invalid API key header value", e))?;
            header.set_sensitive(true);
            headers.insert("x-api-key", header);
            headers.insert("anthropic-version", HeaderValue::from_static("2023-06-01"));
        } else {
            let mut header = HeaderValue::from_str(&format!("Bearer {}", api_key))
                .map_err(|e| header_error("Invalid authorization header value", e))?;
            header.set_sensitive(true);
            headers.insert(AUTHORIZATION, header);
        }
    }

    Ok(headers)
}

/// Create an HTTP client with provider-specific headers
fn create_client(provider: &PostProcessProvider, api_key: &str) -> Result<reqwest::Client, String> {
    create_client_with_timeouts(provider, api_key, LLM_REQUEST_TIMEOUT, LLM_CONNECT_TIMEOUT)
}

pub(crate) fn create_client_with_timeouts(
    provider: &PostProcessProvider,
    api_key: &str,
    request: Duration,
    connect: Duration,
) -> Result<reqwest::Client, String> {
    let headers = build_headers(provider, api_key)?;
    reqwest::Client::builder()
        .default_headers(headers)
        .timeout(request)
        .connect_timeout(connect)
        .build()
        .map_err(|e| request_error("Failed to build HTTP client", e))
}

/// Send a chat completion request to an OpenAI-compatible API
/// Returns Ok(Some(content)) on success, Ok(None) if response has no content,
/// or Err on actual errors (HTTP, parsing, etc.)
pub async fn send_chat_completion(
    provider: &PostProcessProvider,
    api_key: String,
    model: &str,
    prompt: String,
    reasoning_effort: Option<String>,
    reasoning: Option<ReasoningConfig>,
) -> Result<Option<String>, LlmRequestError> {
    send_chat_completion_with_schema(
        provider,
        api_key,
        model,
        prompt,
        None,
        None,
        reasoning_effort,
        reasoning,
    )
    .await
}

/// Send a chat completion request with structured output support
/// When json_schema is provided, uses structured outputs mode
/// system_prompt is used as the system message when provided
/// reasoning_effort sets the OpenAI-style top-level field (e.g., "none", "low", "medium", "high")
/// reasoning sets the OpenRouter-style nested object (effort + exclude)
#[allow(clippy::too_many_arguments)]
pub async fn send_chat_completion_with_schema(
    provider: &PostProcessProvider,
    api_key: String,
    model: &str,
    user_content: String,
    system_prompt: Option<String>,
    json_schema: Option<Value>,
    reasoning_effort: Option<String>,
    reasoning: Option<ReasoningConfig>,
) -> Result<Option<String>, LlmRequestError> {
    let base_url = provider.base_url.trim_end_matches('/');
    let url = format!("{}/chat/completions", base_url);

    debug!("Sending chat completion request to: {}", url);

    let client = create_client(provider, &api_key)?;

    // Build messages vector
    let mut messages = Vec::new();

    // Add system prompt if provided
    if let Some(system) = system_prompt {
        messages.push(ChatMessage {
            role: "system".to_string(),
            content: system,
        });
    }

    // Add user message
    messages.push(ChatMessage {
        role: "user".to_string(),
        content: user_content,
    });

    // Build response_format if schema is provided
    let response_format = json_schema.map(|schema| ResponseFormat {
        format_type: "json_schema".to_string(),
        json_schema: JsonSchema {
            name: "transcription_output".to_string(),
            strict: true,
            schema,
        },
    });

    let chat_template_kwargs = (provider.id == "custom"
        && crate::local_server::validate_loopback_base_url(&provider.base_url).is_ok()
        && reasoning_effort.as_deref() == Some("none"))
    .then(|| serde_json::json!({ "enable_thinking": false }));

    let request_body = ChatCompletionRequest {
        model: model.to_string(),
        messages,
        max_tokens: None,
        response_format,
        reasoning_effort,
        reasoning,
        chat_template_kwargs,
    };

    let response = client
        .post(&url)
        .json(&request_body)
        .send()
        .await
        .map_err(|e| request_error("HTTP request failed", e))?;

    let status = response.status();
    if !status.is_success() {
        #[cfg(target_os = "macos")]
        {
            log_request_cause("http_status", Some(status.as_u16()));
            return Err(format!("API request failed with status {}", status.as_u16()).into());
        }
        #[cfg(not(target_os = "macos"))]
        {
            let error_text = response
                .text()
                .await
                .unwrap_or_else(|_| "Failed to read error response".to_string());
            return Err(format!(
                "API request failed with status {} ({} chars)",
                status,
                error_text.chars().count()
            )
            .into());
        }
    }

    let completion: ChatCompletionResponse = response
        .json()
        .await
        .map_err(|e| request_error("Failed to parse API response", e))?;

    let content = completion
        .choices
        .into_iter()
        .next()
        .and_then(|choice| choice.message.content);
    #[cfg(target_os = "macos")]
    if content
        .as_deref()
        .is_some_and(|text| reflects_key(text, &api_key))
    {
        return Err(LlmRequestError::ProviderResponseContainedKey);
    }
    Ok(content)
}

/// Fetch available models from an OpenAI-compatible API
/// Returns a list of model IDs
pub async fn fetch_models(
    provider: &PostProcessProvider,
    api_key: String,
) -> Result<Vec<String>, LlmRequestError> {
    let base_url = provider.base_url.trim_end_matches('/');
    let url = format!("{}/models", base_url);

    #[cfg(target_os = "macos")]
    debug!("Fetching provider models");
    #[cfg(not(target_os = "macos"))]
    debug!("Fetching models from: {}", url);

    let client = create_client(provider, &api_key)?;

    let response = client
        .get(&url)
        .send()
        .await
        .map_err(|e| request_error("Failed to fetch models", e))?;

    let status = response.status();
    if !status.is_success() {
        #[cfg(target_os = "macos")]
        {
            log_request_cause("http_status", Some(status.as_u16()));
            return Err(format!("Model list request failed ({})", status.as_u16()).into());
        }
        #[cfg(not(target_os = "macos"))]
        {
            let error_text = response
                .text()
                .await
                .unwrap_or_else(|_| "Unknown error".to_string());
            return Err(format!(
                "Model list request failed ({}) ({} chars)",
                status,
                error_text.chars().count()
            )
            .into());
        }
    }

    let parsed: serde_json::Value = response
        .json()
        .await
        .map_err(|e| request_error("Failed to parse response", e))?;

    let mut models = Vec::new();

    // Handle OpenAI format: { data: [ { id: "..." }, ... ] }
    if let Some(data) = parsed.get("data").and_then(|d| d.as_array()) {
        for entry in data {
            if let Some(id) = entry.get("id").and_then(|i| i.as_str()) {
                models.push(id.to_string());
            } else if let Some(name) = entry.get("name").and_then(|n| n.as_str()) {
                models.push(name.to_string());
            }
        }
    }
    // Handle array format: [ "model1", "model2", ... ]
    else if let Some(array) = parsed.as_array() {
        for entry in array {
            if let Some(model) = entry.as_str() {
                models.push(model.to_string());
            }
        }
    }

    #[cfg(target_os = "macos")]
    if models.iter().any(|model| reflects_key(model, &api_key)) {
        return Err(LlmRequestError::ProviderResponseContainedKey);
    }
    Ok(models)
}

fn create_loopback_client(timeout: Duration) -> Result<reqwest::Client, String> {
    reqwest::Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(timeout)
        .connect_timeout(timeout)
        .build()
        .map_err(|e| request_error("Failed to build loopback client", e))
}

pub async fn probe_loopback_models_at(
    server_id: &str,
    label: &str,
    base_url: &str,
    timeout: Duration,
) -> crate::local_server::LocalServerStatus {
    let valid = crate::local_server::validate_loopback_base_url(base_url).ok();
    let final_url = valid.clone().unwrap_or_else(|| base_url.into());
    let mut models = Vec::new();
    let mut reachable = false;
    if let (Some(u), Ok(client)) = (valid, create_loopback_client(timeout)) {
        if let Ok(resp) = client.get(format!("{u}/models")).send().await {
            if resp.status().is_success() {
                if let Ok(parsed) = resp.json::<Value>().await {
                    models = crate::local_server::build_local_models(
                        server_id,
                        label,
                        &u,
                        crate::local_server::parse_models_response(&parsed),
                    );
                    reachable = true;
                    if server_id == crate::local_server::OLLAMA_SERVER_ID
                        && models.iter().any(|m| m.size_bytes.is_none())
                    {
                        if let Some(root) = u.strip_suffix("/v1") {
                            if let Ok(tags_resp) =
                                client.get(format!("{root}/api/tags")).send().await
                            {
                                if tags_resp.status().is_success() {
                                    if let Ok(tags_json) = tags_resp.json::<Value>().await {
                                        let sizes = crate::local_server::parse_ollama_tags_sizes(
                                            &tags_json,
                                        );
                                        for m in &mut models {
                                            if m.size_bytes.is_none() {
                                                m.size_bytes = sizes.get(&m.id).copied();
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    crate::local_server::LocalServerStatus {
        server_id: server_id.into(),
        label: label.into(),
        base_url: final_url,
        reachable,
        models,
    }
}

pub async fn discover_local_servers() -> Vec<crate::local_server::LocalServerStatus> {
    let [(id0, lbl0, p0), (id1, lbl1, p1)] = crate::local_server::KNOWN_LOCAL_SERVERS;
    let (u0, u1) = (
        crate::local_server::loopback_v1_base_url(p0),
        crate::local_server::loopback_v1_base_url(p1),
    );
    let (a, b) = tokio::join!(
        probe_loopback_models_at(id0, lbl0, &u0, LOCAL_PROBE_TIMEOUT),
        probe_loopback_models_at(id1, lbl1, &u1, LOCAL_PROBE_TIMEOUT),
    );
    vec![a, b]
}

pub async fn send_local_chat_completion(
    base_url: &str,
    model: &str,
    system_prompt: Option<&str>,
    user_content: &str,
    disable_thinking: bool,
    max_tokens: Option<u32>,
    timeout: Duration,
) -> Result<String, LlmRequestError> {
    let valid = crate::local_server::validate_loopback_base_url(base_url)?;
    let model = model.trim();
    if model.is_empty() {
        return Err("No local server model selected.".to_string().into());
    }
    let messages: Vec<ChatMessage> = system_prompt
        .map(|s| ChatMessage {
            role: "system".into(),
            content: s.into(),
        })
        .into_iter()
        .chain(std::iter::once(ChatMessage {
            role: "user".into(),
            content: user_content.into(),
        }))
        .collect();
    let body = ChatCompletionRequest {
        model: model.into(),
        messages,
        max_tokens,
        response_format: None,
        reasoning_effort: disable_thinking.then(|| "none".into()),
        reasoning: None,
        chat_template_kwargs: disable_thinking
            .then(|| serde_json::json!({ "enable_thinking": false })),
    };
    let resp = create_loopback_client(timeout)?
        .post(format!("{valid}/chat/completions"))
        .json(&body)
        .send()
        .await
        .map_err(|e| request_error("Local server request failed", e))?;
    if !resp.status().is_success() {
        return Err(format!("Local server request failed ({})", resp.status().as_u16()).into());
    }
    let parsed: ChatCompletionResponse = resp
        .json()
        .await
        .map_err(|e| request_error("Failed to parse local server response", e))?;
    let text = parsed
        .choices
        .into_iter()
        .next()
        .and_then(|c| c.message.content)
        .unwrap_or_default();
    Ok(crate::local_server::strip_think_blocks(&text))
}

#[cfg(feature = "meetings")]
async fn wait_for_cancel(cancel: &Arc<AtomicBool>) {
    while !cancel.load(Ordering::Acquire) {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

#[cfg(feature = "meetings")]
pub struct LocalServerNotes {
    base_url: String,
    model: String,
    disable_thinking: bool,
}

#[cfg(feature = "meetings")]
impl LocalServerNotes {
    pub fn new(base_url: String, model: String) -> Result<Self, String> {
        let disable_thinking = crate::local_server::classify_local_model(&model).2;
        Self::new_with_thinking(base_url, model, disable_thinking)
    }

    pub fn new_with_thinking(
        base_url: String,
        model: String,
        disable_thinking: bool,
    ) -> Result<Self, String> {
        let valid = crate::local_server::validate_loopback_base_url(&base_url)?;
        let model = model.trim().to_string();
        if model.is_empty() {
            return Err("No local server model selected.".into());
        }
        Ok(Self {
            base_url: valid,
            model,
            disable_thinking,
        })
    }

    fn notes_max_tokens() -> u32 {
        crate::meeting_notes_pieces::NOTES_MAX_TOKENS as u32
    }
}

#[cfg(feature = "meetings")]
impl crate::meeting_notes_runner::NotesGenerator for LocalServerNotes {
    fn call_timeout(&self) -> Duration {
        LOCAL_NOTES_TIMEOUT
    }
    fn context_window(&mut self) -> Result<usize, anyhow::Error> {
        Ok(crate::meeting_notes_runner::DEFAULT_LOCAL_NOTES_N_CTX)
    }
    fn generate(&mut self, prompt: &str) -> Result<String, anyhow::Error> {
        tauri::async_runtime::block_on(send_local_chat_completion(
            &self.base_url,
            &self.model,
            Some("You write meeting notes."),
            prompt,
            self.disable_thinking,
            Some(Self::notes_max_tokens()),
            LOCAL_NOTES_TIMEOUT,
        ))
        .map_err(|e| anyhow::anyhow!("{e}"))
    }
    fn generate_with_deadline(
        &mut self,
        prompt: &str,
        call: &crate::meeting_notes_runner::NotesCall,
    ) -> Result<String, anyhow::Error> {
        let remaining = call.remaining();
        if remaining.is_zero() || call.cancel.load(Ordering::Acquire) {
            return Err(crate::meeting_notes_runner::NotesTimedOut.into());
        }
        let timeout = remaining.min(LOCAL_NOTES_TIMEOUT);
        let cancel = Arc::clone(&call.cancel);
        tauri::async_runtime::block_on(async {
            let fut = send_local_chat_completion(
                &self.base_url,
                &self.model,
                Some("You write meeting notes."),
                prompt,
                self.disable_thinking,
                Some(Self::notes_max_tokens()),
                timeout,
            );
            tokio::select! {
                biased;
                _ = wait_for_cancel(&cancel) => Err(crate::meeting_notes_runner::NotesTimedOut.into()),
                res = tokio::time::timeout(timeout, fut) => match res {
                    Ok(Ok(text)) => Ok(text),
                    Ok(Err(e)) => Err(anyhow::anyhow!("{e}")),
                    Err(_) => Err(crate::meeting_notes_runner::NotesTimedOut.into()),
                },
            }
        })
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[cfg(target_os = "macos")]
    #[test]
    fn provider_error_with_the_old_echo_text_is_an_ordinary_error() {
        let message = "provider_response_contained_key";
        let provider_error = LlmRequestError::from(message.to_string());
        assert_eq!(provider_error.to_string(), message);
        assert_eq!(
            LlmRequestError::ProviderResponseContainedKey.to_string(),
            message
        );
        assert!(matches!(provider_error, LlmRequestError::Request(_)));
    }

    #[test]
    fn default_client_timeouts_are_pinned() {
        assert_eq!(LLM_REQUEST_TIMEOUT, Duration::from_secs(30));
        assert_eq!(LLM_CONNECT_TIMEOUT, Duration::from_secs(10));
    }

    #[test]
    fn fetch_models_omits_the_provider_error_body() {
        use serde_json::json;
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

        const CANARY: &str = "fictional-model-list-canary";
        tauri::async_runtime::block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let provider: PostProcessProvider = serde_json::from_value(json!({
                "id": "fixture",
                "label": "Fixture",
                "base_url": format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port()),
            }))
            .unwrap();
            let body = format!("Refusé: {CANARY}");
            let reply = async {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut headers = BufReader::new(&mut socket).lines();
                while let Some(line) = headers.next_line().await.unwrap() {
                    if line.is_empty() {
                        break;
                    }
                }
                let response = format!(
                    "HTTP/1.1 401 Unauthorized\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            };
            let (result, ()) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(fetch_models(&provider, String::new()), reply)
            })
            .await
            .expect("the loopback request must finish");

            let error = result.unwrap_err().to_string();
            assert!(!error.contains(CANARY));
            #[cfg(target_os = "macos")]
            assert_eq!(error, "Model list request failed (401)");
            #[cfg(not(target_os = "macos"))]
            assert_eq!(
                error,
                format!(
                    "Model list request failed ({}) ({} chars)",
                    reqwest::StatusCode::UNAUTHORIZED,
                    body.chars().count()
                )
            );
        });
    }

    #[test]
    fn client_times_out_when_a_loopback_peer_never_responds() {
        tauri::async_runtime::block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let provider = PostProcessProvider {
                id: "fixture".into(),
                label: "Fixture".into(),
                maker: "Fixture".into(),
                country: "unknown".into(),
                base_url: format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port()),
                allow_base_url_edit: false,
                models_endpoint: None,
                supports_structured_output: false,
            };
            let client = create_client_with_timeouts(
                &provider,
                "",
                Duration::from_millis(300),
                LLM_CONNECT_TIMEOUT,
            )
            .unwrap();

            // join! holds the accepted socket open while the request awaits a reply.
            let (response, accepted) = tokio::time::timeout(Duration::from_secs(2), async {
                tokio::join!(client.get(&provider.base_url).send(), listener.accept())
            })
            .await
            .expect("client deadline must fire within two seconds");
            let (_socket, _) = accepted.expect("the request must reach the loopback peer");
            assert!(response
                .expect_err("the peer sends no response")
                .is_timeout());
        });
    }

    pub(crate) fn serve_one(listener: &std::net::TcpListener, reply: &str) -> Value {
        serve_one_status(listener, 200, reply)
    }

    pub(crate) fn serve_one_status(
        listener: &std::net::TcpListener,
        status: u16,
        reply: &str,
    ) -> Value {
        use std::io::{Read, Write};
        let dl = std::time::Instant::now() + Duration::from_secs(3);
        listener.set_nonblocking(true).unwrap();
        let mut s = loop {
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(std::time::Instant::now() < dl, "mock accept timeout");
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(e) => panic!("accept: {e}"),
            }
        };
        let _ = (
            s.set_nonblocking(false),
            s.set_read_timeout(Some(Duration::from_secs(3))),
        );
        let (mut buf, mut tmp, mut end, mut cl) = (Vec::new(), [0u8; 2048], 0, 0);
        while end == 0 || buf.len() < end + cl {
            let n = s.read(&mut tmp).unwrap();
            assert!(n > 0);
            buf.extend_from_slice(&tmp[..n]);
            if end == 0 {
                if let Some(p) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                    end = p + 4;
                    cl = String::from_utf8_lossy(&buf[..p])
                        .lines()
                        .find_map(|l| {
                            let (k, v) = l.split_once(':')?;
                            k.eq_ignore_ascii_case("content-length")
                                .then(|| v.trim().parse().ok())
                                .flatten()
                        })
                        .unwrap_or(0);
                }
            }
        }
        let body = if buf.starts_with(b"GET ") || status != 200 {
            reply.to_string()
        } else {
            serde_json::json!({"choices":[{"message":{"content":reply}}]}).to_string()
        };
        let reason = if status == 200 { "OK" } else { "Error" };
        let resp = format!("HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        s.write_all(resp.as_bytes()).unwrap();
        if buf.starts_with(b"GET ") {
            serde_json::json!({"req": String::from_utf8_lossy(&buf[..end])})
        } else {
            serde_json::from_slice(&buf[end..end + cl]).unwrap()
        }
    }

    #[test]
    fn local_server_probe_and_chat_enforce_loopback_and_thinking_toggle() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = crate::local_server::loopback_v1_base_url(listener.local_addr().unwrap().port());
        let remote = format!("{}://example.invalid/v1", "https");
        let list = r#"{"data":[{"id":"qwen/qwen4-35b-a3b","size_bytes":21474836480},{"id":"muse-glimmer-1.5-30b-assistant"},{"id":"text-embedding-nomic-embed-text-v1.5"}]}"#;
        listener.set_nonblocking(true).unwrap();
        tauri::async_runtime::block_on(async {
            assert!(send_local_chat_completion(
                &base,
                "  ",
                None,
                "hi",
                true,
                Some(512),
                LOCAL_PROBE_TIMEOUT
            )
            .await
            .is_err());
            assert!(send_local_chat_completion(
                &remote,
                "qwen4",
                None,
                "hi",
                true,
                Some(512),
                LOCAL_PROBE_TIMEOUT
            )
            .await
            .is_err());
            assert!(
                !probe_loopback_models_at("bad", "Bad", &remote, Duration::from_millis(300))
                    .await
                    .reachable
            );
            assert!(
                listener.accept().is_err(),
                "no request before selection or to remote"
            );
        });
        let srv = std::thread::spawn(move || {
            let out: Vec<_> = [
                list,
                "prefix <think>x</think>hello world",
                "DECISION: Ship [S1]",
            ]
            .into_iter()
            .map(|r| serve_one(&listener, r))
            .collect();
            drop(listener);
            out
        });
        let (st, r1, r2) = tauri::async_runtime::block_on(async {
            let st = probe_loopback_models_at(
                "lm_studio",
                "LM Studio / Bionic",
                &base,
                LOCAL_PROBE_TIMEOUT,
            )
            .await;
            let r1 = send_local_chat_completion(
                &base,
                "qwen/qwen4-35b-a3b",
                Some("Clean."),
                "hi",
                true,
                Some(512),
                Duration::from_secs(3),
            )
            .await
            .unwrap();
            let r2 = send_local_chat_completion(
                &base,
                "muse-glimmer-1.5-30b-assistant",
                Some("Notes."),
                "tx",
                false,
                Some(1024),
                Duration::from_secs(3),
            )
            .await
            .unwrap();
            (st, r1, r2)
        });
        let seen = srv.join().unwrap();
        assert!(st.reachable);
        assert!(st.models[0].cleanup_eligible);
        assert_eq!(st.models[0].size_bytes, Some(21_474_836_480));
        #[cfg(target_os = "macos")]
        {
            assert_eq!(st.models.len(), 2);
            assert!(st.models[0].notes_eligible);
            assert!(!st.models[1].cleanup_eligible && st.models[1].notes_eligible);
            assert!(st.models[1].size_bytes.is_none());
        }
        #[cfg(not(target_os = "macos"))]
        {
            assert_eq!(st.models.len(), 1);
            assert!(!st.models[0].notes_eligible);
        }
        assert!(seen[0]["req"]
            .as_str()
            .unwrap()
            .starts_with("GET /v1/models "));
        assert_eq!(
            (r1.as_str(), r2.as_str()),
            ("prefix hello world", "DECISION: Ship [S1]")
        );
        assert_eq!(seen[1]["max_tokens"], 512);
        assert_eq!(seen[2]["max_tokens"], 1024);
        assert_eq!(seen[1]["reasoning_effort"], "none");
        assert_eq!(seen[1]["chat_template_kwargs"]["enable_thinking"], false);
        assert!(
            seen[2].get("reasoning_effort").is_none()
                && seen[2].get("chat_template_kwargs").is_none()
        );
        let closed = tauri::async_runtime::block_on(probe_loopback_models_at(
            "lm_studio",
            "LM Studio / Bionic",
            &base,
            Duration::from_millis(300),
        ));
        assert!(!closed.reachable && closed.models.is_empty());
    }

    #[cfg(feature = "meetings")]
    #[test]
    fn local_server_notes_generator_sends_max_tokens_and_honours_cancel() {
        use crate::meeting_notes_runner::{NotesCall, NotesGenerator, NotesTimedOut};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = crate::local_server::loopback_v1_base_url(listener.local_addr().unwrap().port());
        let srv = std::thread::spawn(move || {
            (0..2)
                .map(|_| serve_one(&listener, "SUMMARY: Ok [S1]"))
                .collect::<Vec<_>>()
        });
        let mut qwen = LocalServerNotes::new(base.clone(), "qwen/qwen4-35b-a3b".into()).unwrap();
        let mut muse =
            LocalServerNotes::new(base, "muse-glimmer-1.5-30b-assistant".into()).unwrap();
        assert_eq!(
            (
                qwen.generate("n").unwrap().as_str(),
                muse.generate("n").unwrap().as_str()
            ),
            ("SUMMARY: Ok [S1]", "SUMMARY: Ok [S1]")
        );
        let seen = srv.join().unwrap();
        assert!(seen[0]["reasoning_effort"] == "none" && seen[1].get("reasoning_effort").is_none());
        assert_eq!(
            seen[0]["max_tokens"],
            crate::meeting_notes_pieces::NOTES_MAX_TOKENS as u64
        );
        assert_eq!(
            seen[1]["max_tokens"],
            crate::meeting_notes_pieces::NOTES_MAX_TOKENS as u64
        );

        // L3: stalled loopback peer is aborted promptly when NotesCall deadline/cancel triggers.
        let stalled = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let stalled_base =
            crate::local_server::loopback_v1_base_url(stalled.local_addr().unwrap().port());
        let holder = std::thread::spawn(move || {
            if let Ok((_sock, _)) = stalled.accept() {
                std::thread::sleep(Duration::from_secs(3));
            }
        });
        let mut cancelled_notes =
            LocalServerNotes::new(stalled_base, "qwen/qwen4-35b-a3b".into()).unwrap();
        let started = std::time::Instant::now();
        let err = NotesCall::run(Duration::from_millis(150), |call| {
            cancelled_notes.generate_with_deadline("prompt", call)
        })
        .unwrap_err();
        assert!(
            err.is::<NotesTimedOut>(),
            "expected NotesTimedOut, got {err}"
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "cancel should abort quickly, took {:?}",
            started.elapsed()
        );
        let _ = holder.join();
    }
}

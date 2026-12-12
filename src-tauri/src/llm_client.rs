use std::time::Duration;

use crate::settings::PostProcessProvider;
use log::debug;
use reqwest::header::{HeaderMap, HeaderValue, AUTHORIZATION, CONTENT_TYPE, REFERER, USER_AGENT};
use serde::{Deserialize, Serialize};
use serde_json::Value;

const LLM_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
const LLM_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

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
    response_format: Option<ResponseFormat>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<ReasoningConfig>,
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

    let request_body = ChatCompletionRequest {
        model: model.to_string(),
        messages,
        response_format,
        reasoning_effort,
        reasoning,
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

#[cfg(test)]
mod tests {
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
}

//! Local OpenAI-compatible server registry, strict loopback validation,
//! model-list parsing, and capability classification (no HTTP client here).

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, ToSocketAddrs};

use serde::{Deserialize, Serialize};
use specta::Type;

use crate::settings::AppSettings;

pub const LM_STUDIO_SERVER_ID: &str = "lm_studio";
pub const OLLAMA_SERVER_ID: &str = "ollama";
pub const KNOWN_LOCAL_SERVERS: [(&str, &str, u16); 2] = [
    (LM_STUDIO_SERVER_ID, "LM Studio / Bionic", 1234),
    (OLLAMA_SERVER_ID, "Ollama", 11434),
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct LocalServerModel {
    pub server_id: String,
    pub server_label: String,
    pub base_url: String,
    pub id: String,
    pub cleanup_eligible: bool,
    pub notes_eligible: bool,
    pub supports_thinking_off: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct LocalServerStatus {
    pub server_id: String,
    pub label: String,
    pub base_url: String,
    pub reachable: bool,
    pub models: Vec<LocalServerModel>,
}

pub fn loopback_v1_base_url(port: u16) -> String {
    format!("http://{}:{port}/v1", Ipv4Addr::LOCALHOST)
}

pub fn validate_loopback_base_url(raw: &str) -> Result<String, String> {
    let trimmed = raw.trim().trim_end_matches('/');
    let err = || "Local server URL must be an http loopback address with an explicit port.".into();
    let bad = |b: u8| {
        b.is_ascii_control() || b.is_ascii_whitespace() || matches!(b, b'@' | b'?' | b'#' | b'\\')
    };
    if trimmed.is_empty() || trimmed.bytes().any(bad) {
        return Err(err());
    }
    let rest = trimmed
        .get(..7)
        .filter(|p| p.eq_ignore_ascii_case("http://"))
        .map(|_| &trimmed[7..])
        .ok_or_else(err)?;
    let (authority, path) = rest.find('/').map_or((rest, ""), |i| rest.split_at(i));
    if path.split('/').any(|seg| seg == "..") {
        return Err(err());
    }
    let (host, port_str) = match authority.strip_prefix('[') {
        Some(after) => after.split_once("]:").ok_or_else(err)?,
        None => authority.split_once(':').ok_or_else(err)?,
    };
    if port_str.is_empty() || !port_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(err());
    }
    let port: u16 = port_str.parse().ok().filter(|&p| p > 0).ok_or_else(err)?;
    let (v4, v6) = (
        Ipv4Addr::LOCALHOST.to_string(),
        format!("[{}]", Ipv6Addr::LOCALHOST),
    );
    let canon_host = if host == v4 {
        v4
    } else if host == Ipv6Addr::LOCALHOST.to_string() && authority.starts_with('[') {
        v6
    } else if host.eq_ignore_ascii_case("localhost") && !authority.starts_with('[') {
        let addrs: Vec<_> = (host, port).to_socket_addrs().map_err(|_| err())?.collect();
        let ok_ip = |ip: IpAddr| {
            ip == IpAddr::V4(Ipv4Addr::LOCALHOST) || ip == IpAddr::V6(Ipv6Addr::LOCALHOST)
        };
        if addrs.is_empty() || !addrs.iter().all(|a| ok_ip(a.ip())) {
            return Err(err());
        }
        if addrs.iter().any(|a| a.ip().is_ipv4()) {
            v4
        } else {
            v6
        }
    } else {
        return Err(err());
    };
    Ok(format!("http://{canon_host}:{port}{path}"))
}

pub fn parse_models_response(parsed: &serde_json::Value) -> Vec<String> {
    let raw: Vec<&str> = if let Some(data) = parsed.get("data").and_then(|v| v.as_array()) {
        data.iter()
            .filter_map(|e| e.get("id").or_else(|| e.get("name"))?.as_str())
            .collect()
    } else if let Some(arr) = parsed.as_array() {
        arr.iter().filter_map(|v| v.as_str()).collect()
    } else {
        Vec::new()
    };
    raw.into_iter()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

/// Returns `(cleanup_eligible, notes_eligible, supports_thinking_off)`.
pub fn classify_local_model(id: &str) -> (bool, bool, bool) {
    let lower = id.to_ascii_lowercase();
    if ["embed", "embedding", "rerank", "bge-", "phonon-", "whisper"]
        .iter()
        .any(|k| lower.contains(k))
    {
        return (false, false, false);
    }
    if lower.contains("muse-glimmer") {
        return (false, true, false);
    }
    (true, true, true)
}

pub fn build_local_models(
    server_id: &str,
    server_label: &str,
    base_url: &str,
    raw_ids: Vec<String>,
) -> Vec<LocalServerModel> {
    let mut seen = std::collections::HashSet::new();
    raw_ids
        .into_iter()
        .filter_map(|id| {
            let (cleanup_eligible, notes_eligible, supports_thinking_off) =
                classify_local_model(&id);
            if (!cleanup_eligible && !notes_eligible) || !seen.insert(id.clone()) {
                return None;
            }
            Some(LocalServerModel {
                server_id: server_id.into(),
                server_label: server_label.into(),
                base_url: base_url.into(),
                id,
                cleanup_eligible,
                notes_eligible,
                supports_thinking_off,
            })
        })
        .collect()
}

pub(crate) fn strip_delimited_blocks(text: &str, open_tag: &str, close_tag: &str) -> String {
    if !text.contains(open_tag) && !text.contains(close_tag) {
        return text.to_string();
    }
    let mut rest = text;
    let mut out = String::with_capacity(text.len());
    while let Some(open) = rest.find(open_tag) {
        // A close tag before the next open tag has no matching open.
        if let Some(close) = rest[..open].find(close_tag) {
            out.clear();
            rest = &rest[close + close_tag.len()..];
            continue;
        }
        out.push_str(&rest[..open]);
        match rest[open..].find(close_tag) {
            Some(close) => rest = &rest[open + close + close_tag.len()..],
            None => return out.trim().to_string(),
        }
    }
    if let Some(close) = rest.find(close_tag) {
        out.clear();
        rest = &rest[close + close_tag.len()..];
    }
    out.push_str(rest);
    out.trim().to_string()
}

pub(crate) fn strip_think_blocks(text: &str) -> String {
    strip_delimited_blocks(text, "<think>", "</think>")
}

/// Returns `Some((validated_loopback_base_url, model_id))` when either a
/// dedicated notes local server is chosen or `"custom"` is active on loopback,
/// with a notes-eligible model selected.
pub fn selected_local_notes_server(settings: &AppSettings) -> Option<(String, String)> {
    if let (Some(raw_url), Some(raw_model)) = (
        settings.meeting_notes_local_server_url.as_deref(),
        settings.meeting_notes_local_server_model.as_deref(),
    ) {
        let model = raw_model.trim();
        if !model.is_empty() && classify_local_model(model).1 {
            if let Ok(url) = validate_loopback_base_url(raw_url) {
                return Some((url, model.to_string()));
            }
        }
    }
    if settings.post_process_provider_id != "custom" {
        return None;
    }
    let model = settings.post_process_models.get("custom")?.trim();
    if model.is_empty() || !classify_local_model(model).1 {
        return None;
    }
    let url =
        validate_loopback_base_url(&settings.post_process_provider("custom")?.base_url).ok()?;
    Some((url, model.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn validates_strict_loopback_urls_and_fails_closed() {
        let (v4, v6) = (Ipv4Addr::LOCALHOST, format!("[{}]", Ipv6Addr::LOCALHOST));
        let u = |s: &str, a: &str, p: &str| format!("{s}://{a}{p}");
        assert_eq!(
            validate_loopback_base_url(&format!("{}/", loopback_v1_base_url(1234))).unwrap(),
            loopback_v1_base_url(1234)
        );
        assert_eq!(
            validate_loopback_base_url(&u("http", &format!("{v6}:11434"), "/v1")).unwrap(),
            u("http", &format!("{v6}:11434"), "/v1")
        );
        let lh = validate_loopback_base_url(&u("http", "localhost:11434", "/v1")).unwrap();
        assert!(
            lh == loopback_v1_base_url(11434) || lh == u("http", &format!("{v6}:11434"), "/v1")
        );
        assert!(validate_loopback_base_url("").is_err());
        let cases = "https|api.openai.com|/v1;http|192.168.1.10:1234|/v1;http|0.0.0.0:1234|/v1;http|127.0.0.2:1234|/v1;http|127.0.0.1.evil.test:1234|/v1;http|2130706433:1234|/v1;http|{V4}:1234@evil.test|/v1;http|{V4}:0|/v1;http|{V4}|/v1;http|{V4}:1234|/v1?x=1;http|{V4}:1234|/v1/../admin;https|{V4}:1234|/v1";
        for item in cases.split(';') {
            let parts: Vec<_> = item.split('|').collect();
            let raw = u(
                parts[0],
                &parts[1].replace("{V4}", &v4.to_string()),
                parts[2],
            );
            assert!(validate_loopback_base_url(&raw).is_err(), "refuse: {raw}");
        }
    }

    #[test]
    fn parses_models_and_classifies_capabilities() {
        let parsed = json!({"data":[{"id":"qwen/qwen4-35b-a3b"},{"id":"muse-glimmer-1.5-30b-assistant"},{"id":"text-embedding-nomic-embed-text-v1.5"},{"id":"phonon-40m-multilingual"},{"id":"qwen/qwen4-35b-a3b"},{"id":"  "}]});
        let m = build_local_models(
            LM_STUDIO_SERVER_ID,
            "LM Studio / Bionic",
            &loopback_v1_base_url(1234),
            parse_models_response(&parsed),
        );
        assert!(m.len() == 2 && m[0].cleanup_eligible && m[0].supports_thinking_off);
        assert!(!m[1].cleanup_eligible && m[1].notes_eligible && !m[1].supports_thinking_off);
        assert_eq!(
            parse_models_response(&json!(["llama3.2"])),
            vec!["llama3.2"]
        );
    }

    #[test]
    fn selected_local_notes_server_requires_custom_loopback_and_model() {
        let mut s = crate::settings::get_default_settings();
        s.post_process_provider_id = "custom".into();
        s.post_process_models
            .insert("custom".into(), "qwen/qwen4-35b-a3b".into());
        s.post_process_provider_mut("custom").unwrap().base_url =
            format!("{}/", loopback_v1_base_url(1234));
        assert_eq!(
            selected_local_notes_server(&s),
            Some((loopback_v1_base_url(1234), "qwen/qwen4-35b-a3b".into()))
        );
        s.post_process_models.insert("custom".into(), "  ".into());
        assert_eq!(selected_local_notes_server(&s), None);
        s.post_process_models
            .insert("custom".into(), "muse-glimmer-1.5-30b-assistant".into());
        s.post_process_provider_mut("custom").unwrap().base_url =
            format!("{}://api.openai.com/v1", "https");
        assert_eq!(selected_local_notes_server(&s), None);
        s.post_process_provider_id = crate::settings::LOCAL_LLM_PROVIDER_ID.into();
        s.post_process_provider_mut("custom").unwrap().base_url = loopback_v1_base_url(1234);
        assert_eq!(selected_local_notes_server(&s), None);

        // L1: dedicated notes-only model (Muse Glimmer) works while clean-up stays on local_llm.
        s.meeting_notes_local_server_url = Some(format!("{}/", loopback_v1_base_url(1234)));
        s.meeting_notes_local_server_model = Some("muse-glimmer-1.5-30b-assistant".into());
        assert_eq!(
            selected_local_notes_server(&s),
            Some((
                loopback_v1_base_url(1234),
                "muse-glimmer-1.5-30b-assistant".into()
            ))
        );
        // Embedding model rejected even in dedicated notes fields.
        s.meeting_notes_local_server_model = Some("text-embedding-nomic-embed-text-v1.5".into());
        assert_eq!(selected_local_notes_server(&s), None);
    }

    #[test]
    fn strip_think_blocks_keeps_text_before_think_tag() {
        assert_eq!(
            strip_think_blocks("Lead text <think>hidden reasoning</think> tail"),
            "Lead text  tail"
        );
        assert_eq!(strip_think_blocks("<think>only</think>result"), "result");
        assert_eq!(strip_think_blocks("Keep me <think>unclosed"), "Keep me");
    }
}

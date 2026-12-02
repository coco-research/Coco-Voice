//! Pill queue and opt-in policy for MCP `ask_user` ("Agents can ask you").
//! The stdio JSON-RPC server lives in `mcp.rs`; this module owns the
//! in-memory question queue, pill state formatting, and policy loader.
// ponytail: ceiling = FIFO voice queue + Unix socket bridge; upgrade path = rich structured prompts.

use crate::agent_ask_bridge::{
    effective_agents_can_ask, is_unicode_format_char, sanitize_agent_name,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::VecDeque;
use std::io::{self, BufRead, Write};
use std::path::Path;

pub(crate) const MAX_QUESTION_CHARS: usize = 200;

pub fn sanitize_question(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control() && !is_unicode_format_char(*c))
        .take(MAX_QUESTION_CHARS)
        .collect::<String>()
        .trim()
        .to_string()
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentsCanAskPolicy {
    pub enabled: bool,
    pub shortcut_hint: String,
}

impl AgentsCanAskPolicy {
    /// Re-read `settings_store.json` via `O_NOFOLLOW` regular-file open after
    /// verifying `data_dir` is a real owned directory.
    pub fn load(data_dir: &Path) -> Self {
        let parsed = crate::mcp_store::load_settings_json(data_dir)
            .ok()
            .flatten();
        let settings = parsed
            .as_ref()
            .and_then(|v| v.get("settings"))
            .or(parsed.as_ref());
        let current = settings
            .and_then(|s| s.get("agents_can_ask_enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let legacy = settings
            .and_then(|s| s.get("agent_ask_enabled"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let enabled = effective_agents_can_ask(current, legacy);
        let shortcut_hint = settings
            .and_then(|s| s.pointer("/bindings/transcribe/current_binding"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("fn")
            .to_string();
        Self {
            enabled,
            shortcut_hint,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentQuestion {
    pub id: u64,
    pub agent_name: String,
    pub question: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentAskPillState {
    Hidden,
    Asking {
        agent_name: String,
        question: String,
        waiting_count: usize,
        label: String,
        waiting_badge: Option<String>,
    },
    AnswerSent {
        agent_name: String,
        answer: String,
        waiting_count: usize,
        label: String,
        waiting_badge: Option<String>,
    },
}

#[derive(Debug, Default)]
pub struct AgentAskQueue {
    next_id: u64,
    pub(crate) pending: VecDeque<AgentQuestion>,
    last_sent: Option<(String, String)>,
    pub(crate) shortcut_hint: String,
}

impl AgentAskQueue {
    pub fn new(shortcut_hint: impl Into<String>) -> Self {
        Self {
            next_id: 1,
            pending: VecDeque::new(),
            last_sent: None,
            shortcut_hint: shortcut_hint.into(),
        }
    }

    pub fn enqueue(&mut self, agent_name: &str, question: &str) -> Result<u64, &'static str> {
        let clean_q = sanitize_question(question);
        if clean_q.is_empty() {
            return Err("refused: empty_question");
        }
        let clean_agent = sanitize_agent_name(agent_name);
        let id = self.next_id;
        self.next_id += 1;
        self.pending.push_back(AgentQuestion {
            id,
            agent_name: clean_agent,
            question: clean_q,
        });
        Ok(id)
    }

    pub fn waiting_count(&self) -> usize {
        self.pending.len().saturating_sub(1)
    }

    pub fn waiting_badge(waiting: usize) -> Option<String> {
        match waiting {
            0 => None,
            1 => Some("? 1 more question waiting".to_string()),
            n => Some(format!("? {n} more questions waiting")),
        }
    }

    pub fn pill_state(&self) -> AgentAskPillState {
        let waiting = self.waiting_count();
        let badge = Self::waiting_badge(waiting);
        if let Some(front) = self.pending.front() {
            let key = if self.shortcut_hint.is_empty() {
                "fn"
            } else {
                &self.shortcut_hint
            };
            return AgentAskPillState::Asking {
                agent_name: front.agent_name.clone(),
                question: front.question.clone(),
                waiting_count: waiting,
                label: format!(
                    "? {} says it is asking: \"{}\" · hold {} to answer",
                    front.agent_name, front.question, key
                ),
                waiting_badge: badge,
            };
        }
        if let Some((agent_name, answer)) = &self.last_sent {
            return AgentAskPillState::AnswerSent {
                agent_name: agent_name.clone(),
                answer: answer.clone(),
                waiting_count: 0,
                label: "✓ Answer sent".to_string(),
                waiting_badge: None,
            };
        }
        AgentAskPillState::Hidden
    }

    pub fn answer_current(
        &mut self,
        spoken_answer: &str,
    ) -> Result<(AgentQuestion, AgentAskPillState), &'static str> {
        let clean = spoken_answer.trim();
        if clean.is_empty() {
            return Err("refused: empty_voice_answer");
        }
        let answered = self
            .pending
            .pop_front()
            .ok_or("refused: no_active_question")?;
        let waiting_after = self.pending.len();
        let sent_pill = AgentAskPillState::AnswerSent {
            agent_name: answered.agent_name.clone(),
            answer: clean.to_string(),
            waiting_count: waiting_after,
            label: "✓ Answer sent".to_string(),
            waiting_badge: Self::waiting_badge(waiting_after),
        };
        self.last_sent = Some((answered.agent_name.clone(), clean.to_string()));
        Ok((answered, sent_pill))
    }
}

/// Thin wrapper delegating `--mcp-ask-user` stdio serving to the unified `mcp.rs` loop.
pub fn serve_stdio_production<R: BufRead, W: Write>(r: R, w: &mut W, dir: &Path) -> io::Result<()> {
    crate::mcp::serve_stdio_with_tool_set(r, w, dir, crate::mcp::McpToolSet::AskUserOnly)
}

#[cfg(test)]
pub fn serve_stdio_with_voice<R, W, F>(r: R, w: &mut W, dir: &Path, voice_fn: F) -> io::Result<()>
where
    R: BufRead,
    W: Write,
    F: FnMut(&str, &str) -> Result<String, &'static str>,
{
    crate::mcp::serve_stdio_with_voice(r, w, dir, crate::mcp::McpToolSet::AskUserOnly, voice_fn)
}

#[cfg(test)]
pub fn handle_json_line<F, E>(
    line: &str,
    data_dir: &Path,
    client: &mut String,
    queue: &mut AgentAskQueue,
    voice_fn: &mut F,
) -> Option<String>
where
    E: AsRef<str>,
    F: FnMut(&str, &str) -> Result<String, E>,
{
    crate::mcp::handle_json_line_with_voice(
        line,
        data_dir,
        client,
        queue,
        crate::mcp::McpToolSet::AskUserOnly,
        voice_fn,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::fs;
    use std::io::Cursor;

    #[test]
    fn queue_tracks_active_question_waiting_badge_and_sanitization() {
        let mut queue = AgentAskQueue::new("fn");
        assert_eq!(queue.pill_state(), AgentAskPillState::Hidden);

        queue.enqueue("Local Editor", "Which branch?").unwrap();
        queue.enqueue("Local Editor", "Run tests now?").unwrap();
        assert_eq!(queue.waiting_count(), 1);

        let (answered, sent) = queue.answer_current("feat/voice-ask-user").unwrap();
        assert_eq!(answered.question, "Which branch?");
        assert!(matches!(
            sent,
            AgentAskPillState::AnswerSent {
                waiting_count: 1,
                ..
            }
        ));

        let noisy_q = format!("Line1\n\x07Line2 {}", "x".repeat(250));
        let sanitized = sanitize_question(&noisy_q);
        assert!(sanitized.chars().count() <= MAX_QUESTION_CHARS);
        assert!(!sanitized.contains('\n') && !sanitized.contains('\x07'));
    }

    #[test]
    fn mcp_ask_user_enforces_off_by_default_voice_answer_and_second_question_queue() {
        let (prod, _) = include_str!("agent_ask.rs")
            .split_once("#[cfg(test)]")
            .unwrap();
        assert!(
            !prod.contains("TcpListener")
                && !prod.contains("UdpSocket")
                && !prod.contains("reqwest")
        );
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path();
        let mut client = String::from("Local Agent");
        let mut queue = AgentAskQueue::new("fn");

        let req_off = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "ask_user", "arguments": { "question": "Which branch?" } }
        })
        .to_string();
        let reply_off: Value = serde_json::from_str(
            &handle_json_line(&req_off, p, &mut client, &mut queue, &mut |_, _| {
                Ok::<String, &'static str>("main".into())
            })
            .unwrap(),
        )
        .unwrap();
        assert_eq!(reply_off["result"]["isError"], json!(true));
        assert_eq!(
            reply_off["result"]["content"][0]["text"],
            json!("refused: agents_can_ask_disabled")
        );

        fs::write(
            p.join("settings_store.json"),
            r#"{"settings":{"agents_can_ask_enabled":true}}"#,
        )
        .unwrap();
        let stream = [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"Local Editor"}}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"ask_user","arguments":{"question":"Which branch?","queued_follow_up":"Run tests now?"}}}),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
        let mut out = Vec::new();
        serve_stdio_with_voice(Cursor::new(stream), &mut out, p, |_agent, q| {
            assert_eq!(q, "Which branch?");
            Ok("feat/voice-ask-user".to_string())
        })
        .unwrap();
        let replies: Vec<Value> = String::from_utf8(out)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(replies.len(), 3);
        assert_eq!(replies[1]["result"]["tools"][0]["name"], json!("ask_user"));
        assert_eq!(replies[2]["result"]["isError"], json!(false));
        let body: Value =
            serde_json::from_str(replies[2]["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(body["answer"], json!("feat/voice-ask-user"));
        assert_eq!(
            body["asking_pill"]["Asking"]["label"],
            json!("? Local Editor says it is asking: \"Which branch?\" · hold fn to answer")
        );
        assert_eq!(
            body["asking_pill"]["Asking"]["waiting_badge"],
            json!("? 1 more question waiting")
        );
        assert_eq!(
            body["sent_pill"]["AnswerSent"]["label"],
            json!("✓ Answer sent")
        );
        assert_eq!(
            body["next_pill"]["Asking"]["label"],
            json!("? Local Editor says it is asking: \"Run tests now?\" · hold fn to answer")
        );

        // Production path never reads voice_answers.json from disk and fails closed without a live bridge.
        fs::write(p.join("voice_answers.json"), r#"["yes"]"#).unwrap();
        let mut prod_out = Vec::new();
        let spoof_req = json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": { "name": "ask_user", "arguments": { "question": "May I deploy?" } }
        })
        .to_string();
        serve_stdio_production(Cursor::new(spoof_req), &mut prod_out, p).unwrap();
        let prod_reply: Value =
            serde_json::from_str(String::from_utf8(prod_out).unwrap().trim()).unwrap();
        assert_eq!(prod_reply["result"]["isError"], json!(true));
        #[cfg(unix)]
        assert_eq!(
            prod_reply["result"]["content"][0]["text"],
            json!(crate::agent_ask_bridge::ERR_NOT_RUNNING)
        );
        #[cfg(not(unix))]
        assert_eq!(
            prod_reply["result"]["content"][0]["text"],
            json!(crate::agent_ask_bridge::ERR_WINDOWS_UNSUPPORTED)
        );
    }
}

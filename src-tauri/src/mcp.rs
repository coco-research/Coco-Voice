//! Opt-in local stdio MCP JSON-RPC 2.0 server (`coco-voice mcp` and `--mcp-ask-user`).
//! Exposes text-only meeting tools and voice `ask_user`, never audio, with zero network sockets.

// ponytail: ceiling = line-delimited stdio JSON-RPC (<=64 KiB); upgrade path = Content-Length framing when a client exceeds 64 KiB.
use crate::agent_ask::{AgentAskQueue, AgentsCanAskPolicy};
use crate::agent_ask_bridge::{
    sanitize_agent_name, sanitize_and_truncate_question, send_question_over_socket,
};
use crate::mcp_store::*;
use serde_json::{json, Value};
use std::io::{self, BufRead, Read, Write};
use std::path::{Path, PathBuf};

pub const APP_IDENTIFIER: &str = "com.cocoresearch.cocovoice";
const MCP_PROTOCOL_VERSION: &str = "2025-06-18";
pub const MAX_LINE_BYTES: usize = 65_536;
const MAX_TEXT_BYTES: usize = 65_536;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpToolSet {
    Full,
    AskUserOnly,
}

fn read_own_plist_bundle_id() -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let contents = exe.parent().and_then(|p| p.parent())?;
    let raw = std::fs::read_to_string(contents.join("Info.plist")).ok()?;
    let idx = raw.find("<key>CFBundleIdentifier</key>")?;
    let after = &raw[idx + "<key>CFBundleIdentifier</key>".len()..];
    let s = after.find("<string>")?;
    let after_s = &after[s + "<string>".len()..];
    let e = after_s.find("</string>")?;
    let val = after_s[..e].trim();
    (!val.is_empty()).then(|| val.to_string())
}

/// Pure policy: `COCO_VOICE_DATA_DIR` and `COCO_VOICE_APP_IDENTIFIER` are honoured ONLY
/// when the app's own Info.plist bundle id is not `com.cocoresearch.cocovoice`, or (when
/// no Info.plist is present) only in debug builds.
pub fn allow_env_data_overrides(plist_bundle_id: Option<&str>, is_debug: bool) -> bool {
    match plist_bundle_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => id != APP_IDENTIFIER,
        None => is_debug,
    }
}

#[allow(clippy::too_many_arguments)]
pub fn resolve_data_dir_with(
    override_dir: Option<&Path>,
    plist_bundle_id: Option<&str>,
    is_debug: bool,
    env_data_dir: Option<&str>,
    env_app_id: Option<&str>,
    portable_dir: Option<&Path>,
    home_dir: Option<&Path>,
    env_appdata: Option<&std::ffi::OsStr>,
    env_xdg_data_home: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    if let Some(dir) = override_dir {
        return Some(dir.to_path_buf());
    }
    let allow_env = allow_env_data_overrides(plist_bundle_id, is_debug);
    if allow_env {
        if let Some(d) = env_data_dir.map(str::trim).filter(|s| !s.is_empty()) {
            return Some(PathBuf::from(d));
        }
    }
    if let Some(dir) = portable_dir {
        return Some(dir.to_path_buf());
    }
    #[cfg(target_os = "macos")]
    {
        let _ = (env_appdata, env_xdg_data_home);
        fn non_empty(v: Option<&str>) -> Option<&str> {
            v.map(str::trim).filter(|s| !s.is_empty())
        }
        let bundle_id = allow_env
            .then(|| non_empty(env_app_id))
            .flatten()
            .or_else(|| non_empty(plist_bundle_id))
            .unwrap_or(APP_IDENTIFIER);
        home_dir.map(|h| h.join("Library/Application Support").join(bundle_id))
    }
    #[cfg(target_os = "windows")]
    {
        let _ = (home_dir, env_app_id, env_xdg_data_home);
        env_appdata.map(|a| PathBuf::from(a).join(APP_IDENTIFIER))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = (env_app_id, env_appdata);
        env_xdg_data_home
            .map(PathBuf::from)
            .or_else(|| home_dir.map(|h| h.join(".local/share")))
            .map(|base| base.join(APP_IDENTIFIER))
    }
}

pub fn resolve_data_dir(override_dir: Option<&Path>) -> Option<PathBuf> {
    let (plist_id, home) = (
        read_own_plist_bundle_id(),
        std::env::var_os("HOME").map(PathBuf::from),
    );
    let (env_dir, env_app) = (
        std::env::var("COCO_VOICE_DATA_DIR").ok(),
        std::env::var("COCO_VOICE_APP_IDENTIFIER").ok(),
    );
    resolve_data_dir_with(
        override_dir,
        plist_id.as_deref(),
        cfg!(debug_assertions),
        env_dir.as_deref(),
        env_app.as_deref(),
        crate::portable::data_dir().map(PathBuf::as_path),
        home.as_deref(),
        std::env::var_os("APPDATA").as_deref(),
        std::env::var_os("XDG_DATA_HOME").as_deref(),
    )
}

pub const MEETINGS_NOT_IN_BUILD_MSG: &str = "Meetings aren't in this build.";
pub const AGENT_ACCESS_WHERE: &str = "Meetings → Agent access";

pub fn default_cli_tool_set() -> McpToolSet {
    #[cfg(feature = "meetings")]
    {
        McpToolSet::Full
    }
    #[cfg(not(feature = "meetings"))]
    {
        McpToolSet::AskUserOnly
    }
}

/// Entry point for `coco-voice mcp` (all 7 tools in meetings builds; `ask_user` otherwise).
pub fn run_cli() -> i32 {
    run_cli_with_tool_set(default_cli_tool_set())
}

/// Entry point for `coco-voice mcp` and `coco-voice --mcp-ask-user`.
pub fn run_cli_with_tool_set(tool_set: McpToolSet) -> i32 {
    crate::portable::init();
    run_stdio_with_tool_set(None, tool_set)
}

pub fn run_stdio(override_dir: Option<&Path>) -> i32 {
    run_stdio_with_tool_set(override_dir, default_cli_tool_set())
}

pub fn run_stdio_with_tool_set(override_dir: Option<&Path>, tool_set: McpToolSet) -> i32 {
    let Some(data_dir) = resolve_data_dir(override_dir) else {
        eprintln!("coco-voice mcp: could not resolve local data directory");
        return 2;
    };
    let (stdin, mut stdout) = (io::stdin(), io::stdout().lock());
    match serve_stdio_with_tool_set(stdin.lock(), &mut stdout, &data_dir, tool_set) {
        Ok(()) => 0,
        Err(err) => {
            eprintln!("coco-voice mcp: {err}");
            1
        }
    }
}

pub fn serve_stdio<R: BufRead, W: Write>(r: R, w: &mut W, dir: &Path) -> io::Result<()> {
    serve_stdio_with_tool_set(r, w, dir, McpToolSet::Full)
}

pub fn serve_stdio_with_tool_set<R: BufRead, W: Write>(
    r: R,
    w: &mut W,
    dir: &Path,
    tool_set: McpToolSet,
) -> io::Result<()> {
    serve_stdio_core(r, w, dir, tool_set, |agent, q| {
        send_question_over_socket(dir, agent, q)
    })
}

#[cfg(test)]
pub(crate) fn serve_stdio_with_voice<R: BufRead, W: Write, F>(
    r: R,
    w: &mut W,
    dir: &Path,
    tool_set: McpToolSet,
    voice_fn: F,
) -> io::Result<()>
where
    F: FnMut(&str, &str) -> Result<String, Refusal>,
{
    serve_stdio_core(r, w, dir, tool_set, voice_fn)
}

fn serve_stdio_core<R: BufRead, W: Write, F>(
    mut r: R,
    w: &mut W,
    dir: &Path,
    tool_set: McpToolSet,
    mut voice_fn: F,
) -> io::Result<()>
where
    F: FnMut(&str, &str) -> Result<String, Refusal>,
{
    let (mut client, mut queue, mut buf) = (
        String::from("Local Agent"),
        AgentAskQueue::new("fn"),
        Vec::new(),
    );
    loop {
        buf.clear();
        let n = (&mut r)
            .take((MAX_LINE_BYTES + 1) as u64)
            .read_until(b'\n', &mut buf)?;
        if n == 0 {
            break;
        }
        if n > MAX_LINE_BYTES {
            if buf.last() != Some(&b'\n') {
                drain_to_newline(&mut r)?;
            }
            writeln!(w, "{}", rpc_err(Value::Null, -32600, "request too large"))?;
            w.flush()?;
            continue;
        }
        let Ok(raw) = std::str::from_utf8(&buf) else {
            writeln!(w, "{}", rpc_err(Value::Null, -32700, "parse_error"))?;
            w.flush()?;
            continue;
        };
        if let Some(reply) = (!raw.trim().is_empty())
            .then(|| {
                handle_json_line_with_voice(
                    raw.trim(),
                    dir,
                    &mut client,
                    &mut queue,
                    tool_set,
                    &mut voice_fn,
                )
            })
            .flatten()
        {
            writeln!(w, "{reply}")?;
            w.flush()?;
        }
    }
    Ok(())
}

fn drain_to_newline<R: BufRead>(r: &mut R) -> io::Result<()> {
    loop {
        let chunk = r.fill_buf()?;
        if chunk.is_empty() {
            return Ok(());
        }
        if let Some(i) = chunk.iter().position(|&b| b == b'\n') {
            r.consume(i + 1);
            return Ok(());
        }
        let len = chunk.len();
        r.consume(len);
    }
}

pub fn handle_json_line(
    line: &str,
    data_dir: &Path,
    client: &mut String,
    queue: &mut AgentAskQueue,
) -> Option<String> {
    let mut voice_fn = |agent: &str, q: &str| send_question_over_socket(data_dir, agent, q);
    handle_json_line_with_voice(
        line,
        data_dir,
        client,
        queue,
        McpToolSet::Full,
        &mut voice_fn,
    )
}

pub(crate) fn handle_json_line_with_voice<F>(
    line: &str,
    data_dir: &Path,
    client: &mut String,
    queue: &mut AgentAskQueue,
    tool_set: McpToolSet,
    voice_fn: &mut F,
) -> Option<String>
where
    F: FnMut(&str, &str) -> Result<String, Refusal>,
{
    let Ok(req) = serde_json::from_str::<Value>(line) else {
        return Some(rpc_err(Value::Null, -32700, "parse_error").to_string());
    };
    let method = req.get("method").and_then(Value::as_str).unwrap_or("");
    let id = req.get("id").cloned()?;
    if method.starts_with("notifications/") {
        return None;
    }
    let params = req.get("params").unwrap_or(&Value::Null);
    let reply = match method {
        "initialize" => {
            if let Some(name) = params.pointer("/clientInfo/name").and_then(Value::as_str) {
                let clean = sanitize_agent_name(name);
                if !clean.is_empty() {
                    *client = clean;
                }
            }
            let info = json!({ "name": "coco-voice", "version": env!("CARGO_PKG_VERSION") });
            let instructions = match tool_set {
                McpToolSet::Full => format!(
                    "Read switches are in Coco Voice: {AGENT_ACCESS_WHERE}. Changes take effect without reconnecting. In the full Meetings tool set, call agent_access_status to see the current switches."
                ),
                McpToolSet::AskUserOnly => "Control voice questions with \"Agents can ask you\" in Coco Voice: Settings → More settings. Changes take effect without reconnecting.".to_string(),
            };
            rpc_ok(
                id,
                json!({
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": { "tools": {} },
                    "serverInfo": info,
                    "instructions": instructions,
                }),
            )
        }
        "ping" => rpc_ok(id, json!({})),
        "tools/list" => rpc_ok(id, json!({ "tools": tool_specs_for(tool_set) })),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").unwrap_or(&Value::Null);
            rpc_ok(
                id,
                call_tool(data_dir, client, queue, tool_set, name, args, voice_fn),
            )
        }
        _ => rpc_err(id, -32601, "method_not_found"),
    };
    Some(reply.to_string())
}

fn readonly_spec(name: &str, desc: &str, args: &[(&str, &str, bool)]) -> Value {
    let mut props = serde_json::Map::new();
    let mut req = Vec::new();
    for &(k, ty, required) in args {
        props.insert(k.to_string(), json!({ "type": ty }));
        if required {
            req.push(json!(k));
        }
    }
    json!({
        "name": name,
        "description": desc,
        "annotations": { "readOnlyHint": true },
        "inputSchema": { "type": "object", "properties": props, "required": req }
    })
}

fn list_meetings_spec() -> Value {
    json!({
        "name": "list_meetings",
        "description": "List completed meetings with optional query, date range, pagination cursor, or change feed.",
        "annotations": { "readOnlyHint": true },
        "inputSchema": {
            "type": "object",
            "properties": {
                "query": { "type": "string" },
                "from": { "type": "string" },
                "to": { "type": "string" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 200 },
                "cursor": { "type": "string" },
                "changes_since": { "type": "string" }
            },
            "required": []
        }
    })
}

fn ask_user_spec() -> Value {
    json!({
        "name": "ask_user",
        "description": "Ask the user a question on the recording pill and return their spoken answer.",
        "inputSchema": {
            "type": "object",
            "properties": { "question": { "type": "string" } },
            "required": ["question"]
        }
    })
}

#[cfg(test)]
fn tool_specs() -> Vec<Value> {
    tool_specs_for(McpToolSet::Full)
}

fn tool_specs_for(tool_set: McpToolSet) -> Vec<Value> {
    match tool_set {
        McpToolSet::AskUserOnly => vec![ask_user_spec()],
        McpToolSet::Full => vec![
            readonly_spec(
                "live_meeting_transcript",
                "Read live segments.",
                &[("after_segment_id", "integer", false)],
            ),
            list_meetings_spec(),
            readonly_spec(
                "get_meeting",
                "Read meeting notes and transcript.",
                &[("meeting_id", "integer", true)],
            ),
            readonly_spec(
                "get_meeting_markdown",
                "Read a completed meeting formatted as Markdown, paged with cursor when large.",
                &[("meeting_id", "integer", true), ("cursor", "string", false)],
            ),
            readonly_spec(
                "ask_meetings",
                "Search past meetings and return cited transcript quotes.",
                &[("question", "string", true)],
            ),
            readonly_spec(
                "list_todos",
                "List open spoken to-dos from the last 14 days of meetings.",
                &[],
            ),
            readonly_spec(
                "list_meeting_actions",
                "List decisions and to-dos without transcripts. Defaults to the last 14 days. Use meeting_id or an earlier since date for older meetings, even when Past meetings is off.",
                &[("meeting_id", "integer", false), ("since", "string", false)],
            ),
            ask_user_spec(),
            readonly_spec(
                "agent_access_status",
                "Read the current agent access switches.",
                &[],
            ),
        ],
    }
}

pub(crate) fn run_ask_user_tool<F>(
    data_dir: &Path,
    client: &str,
    queue: &mut AgentAskQueue,
    args: &Value,
    voice_fn: &mut F,
) -> Value
where
    F: FnMut(&str, &str) -> Result<String, Refusal>,
{
    if !read_agents_can_ask_disk_override(data_dir).unwrap_or(false) {
        return tool_err(Refusal::AgentsCanAskDisabled);
    }
    queue.shortcut_hint = AgentsCanAskPolicy::load(data_dir).shortcut_hint;
    let agent = sanitize_agent_name(client);
    let clean_q =
        sanitize_and_truncate_question(args.get("question").and_then(Value::as_str).unwrap_or(""));
    if clean_q.is_empty() {
        return tool_err(Refusal::EmptyQuestion);
    }
    // Record audit row fail-closed before queueing or awaiting a spoken reply.
    if let Err(err) = record_read_with_kind(data_dir, &agent, "ask_user", "", Some("ask_user")) {
        log::warn!("mcp: failed to record audit entry for 'ask_user': {err}");
        return tool_err(Refusal::AuditLogFailed);
    }
    if let Some(err_code) = queue.enqueue(&agent, &clean_q).err() {
        return tool_err(err_code);
    }
    let asking_pill = queue.pill_state();
    let spoken = match voice_fn(&agent, &clean_q) {
        Ok(ans) => ans,
        Err(refusal) => {
            let _ = queue.pending.pop_front();
            return tool_err(refusal);
        }
    };
    match queue.answer_current(&spoken) {
        Ok((answered, sent_pill)) => json!({
            "content": [{ "type": "text", "text": json!({
                "answer": spoken.trim(), "agent": answered.agent_name, "question": answered.question,
                "asking_pill": asking_pill, "sent_pill": sent_pill, "next_pill": queue.pill_state(),
            }).to_string() }],
            "isError": false
        }),
        Err(code) => tool_err(code),
    }
}

fn call_tool<F>(
    data_dir: &Path,
    client: &str,
    queue: &mut AgentAskQueue,
    tool_set: McpToolSet,
    name: &str,
    args: &Value,
    voice_fn: &mut F,
) -> Value
where
    F: FnMut(&str, &str) -> Result<String, Refusal>,
{
    if matches!(name, "dictation_history" | "custom_words") {
        return tool_err(Refusal::NotOffered);
    }
    if tool_set == McpToolSet::AskUserOnly && name != "ask_user" {
        let audit_tool = match name {
            "agent_access_status"
            | "live_meeting_transcript"
            | "list_meetings"
            | "get_meeting"
            | "get_meeting_markdown"
            | "ask_meetings"
            | "list_todos"
            | "list_meeting_actions" => name,
            _ => "unknown_tool",
        };
        if let Err(err) = record_read_with_kind(
            data_dir,
            client,
            audit_tool,
            "refused: unknown_tool",
            Some("refused"),
        ) {
            log::warn!("mcp: failed to record refusal audit entry for '{audit_tool}': {err}");
            return tool_err(Refusal::AuditLogFailed);
        }
        return tool_err(Refusal::UnknownTool);
    }
    if name == "ask_user" {
        // ask_user is gated solely by agents_can_ask_enabled, independent of agent_access_enabled.
        if !read_agents_can_ask_disk_override(data_dir).unwrap_or(false) {
            return tool_err(Refusal::AgentsCanAskDisabled);
        }
        return run_ask_user_tool(data_dir, client, queue, args, voice_fn);
    }
    if name == "agent_access_status" {
        let payload = read_agent_access_status(data_dir);
        if let Err(err) = record_read_with_kind(data_dir, client, name, "", Some("status")) {
            log::warn!("mcp: failed to record audit entry for '{name}': {err}");
            return tool_err(Refusal::AuditLogFailed);
        }
        let text = serialize_bounded_payload(payload);
        return json!({ "content": [{ "type": "text", "text": text }], "isError": false });
    }
    let policy = AgentAccessPolicy::load(data_dir);
    if !policy.enabled {
        return tool_err(Refusal::AgentAccessDisabled);
    }
    let int_arg = |k: &str| args.get(k).and_then(Value::as_i64);
    let str_arg = |k: &str| args.get(k).and_then(Value::as_str).unwrap_or("");
    let res: Result<(String, &'static str, Value), Refusal> = match name {
        "live_meeting_transcript" if !policy.live => Err(Refusal::LiveAccessDisabled),
        "live_meeting_transcript" => {
            read_live_meeting(data_dir, int_arg("after_segment_id").unwrap_or(0))
                .map(|(target, payload)| (target, "live", payload))
        }
        "list_meetings" | "get_meeting" | "get_meeting_markdown" | "ask_meetings"
            if !policy.past =>
        {
            Err(Refusal::PastAccessDisabled)
        }
        "list_meetings" => {
            read_list_meetings(data_dir, args).map(|(target, payload)| (target, "list", payload))
        }
        "get_meeting" => int_arg("meeting_id")
            .ok_or(Refusal::InvalidMeetingId)
            .and_then(|id| read_past_meeting(data_dir, id))
            .map(|(target, payload)| {
                let has_notes = payload["notes"].as_array().is_some_and(|a| !a.is_empty())
                    || payload["notepad"].as_array().is_some_and(|a| !a.is_empty());
                let kind = if has_notes { "notes" } else { "transcript" };
                (target, kind, payload)
            }),
        "get_meeting_markdown" => {
            let cursor = match args.get("cursor") {
                None | Some(Value::Null) => Ok(None),
                Some(Value::String(s)) => Ok(Some(s.as_str())),
                Some(_) => Err(Refusal::InvalidCursor),
            };
            int_arg("meeting_id")
                .ok_or(Refusal::InvalidMeetingId)
                .and_then(|id| {
                    cursor.and_then(|c| {
                        read_past_meeting_markdown(data_dir, id, c)
                            .map(|(target, payload)| (target, "notes", payload))
                    })
                })
        }
        "ask_meetings" => read_ask_meetings(data_dir, str_arg("question"), policy.live)
            .map(|(target, payload)| (target, "ask_meetings", payload)),
        "list_todos" | "list_meeting_actions" if !policy.todos => Err(Refusal::TodosAccessDisabled),
        "list_todos" => read_todos(data_dir).map(|(target, payload)| (target, "todos", payload)),
        "list_meeting_actions" => read_meeting_actions(data_dir, args)
            .map(|(target, payload)| (target, "actions", payload)),
        _ => Err(Refusal::UnknownTool),
    };
    match res {
        Ok((target, kind, payload)) => {
            if let Err(err) = record_read_with_kind(data_dir, client, name, &target, Some(kind)) {
                log::warn!("mcp: failed to record audit entry for '{name}': {err}");
                return tool_err(Refusal::AuditLogFailed);
            }
            let text = serialize_bounded_payload(payload);
            json!({ "content": [{ "type": "text", "text": text }], "isError": false })
        }
        Err(code) => tool_err(code),
    }
}

fn utf8_prefix(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Ensures the serialized tool payload never exceeds `MAX_TEXT_BYTES` while remaining
/// syntactically valid JSON (`"truncated": true` when items or text had to be trimmed).
fn serialize_bounded_payload(payload: Value) -> String {
    let raw = payload.to_string();
    if raw.len() <= MAX_TEXT_BYTES {
        return raw;
    }
    let Value::Object(mut map) = payload else {
        return json!({ "truncated": true }).to_string();
    };
    map.insert("truncated".to_string(), json!(true));
    const ARRAY_KEYS: &[&str] = &[
        "segments",
        "meetings",
        "citations",
        "todos",
        "actions",
        "entries",
        "notes",
        "notepad",
        "custom_words",
    ];
    loop {
        let encoded = Value::Object(map.clone()).to_string();
        if encoded.len() <= MAX_TEXT_BYTES {
            return encoded;
        }
        let best_key = ARRAY_KEYS
            .iter()
            .copied()
            .filter_map(|k| {
                let len = map.get(k)?.as_array()?.len();
                (len > 0).then_some((k, len))
            })
            .max_by_key(|(_, len)| *len);
        let Some((key, len)) = best_key else {
            break;
        };
        if len == 1 {
            if let Some(item_obj) = map
                .get_mut(key)
                .and_then(Value::as_array_mut)
                .and_then(|arr| arr.first_mut())
                .and_then(Value::as_object_mut)
            {
                if let Some((text_key, t)) = ["text", "quote"]
                    .into_iter()
                    .find_map(|k| item_obj.get(k).and_then(Value::as_str).map(|v| (k, v)))
                {
                    let overhead = encoded.len().saturating_sub(t.len()) + 64;
                    if overhead < MAX_TEXT_BYTES && t.len() > MAX_TEXT_BYTES - overhead {
                        let clipped = format!("{}…", utf8_prefix(t, MAX_TEXT_BYTES - overhead));
                        if clipped.len() < t.len() {
                            item_obj.insert(text_key.to_string(), json!(clipped));
                            continue;
                        }
                    }
                }
            }
        }
        if let Some(arr) = map.get_mut(key).and_then(Value::as_array_mut) {
            let new_len = if len > 8 && encoded.len() > MAX_TEXT_BYTES * 2 {
                len / 2
            } else {
                len - 1
            };
            arr.truncate(new_len);
        }
    }
    let fallback = json!({ "truncated": true }).to_string();
    debug_assert!(fallback.len() <= MAX_TEXT_BYTES);
    fallback
}

/// A refusal produced by trusted local code or carried by the typed socket reply.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Refusal {
    AgentAccessDisabled,
    LiveAccessDisabled,
    PastAccessDisabled,
    TodosAccessDisabled,
    AgentsCanAskDisabled,
    StoreUnreadable,
    InvalidCursor,
    SyncTokenInvalid,
    StoreError,
    UnknownTool,
    InvalidDateRange,
    AuditLogFailed,
    NotFound,
    EmptyQuestion,
    UnsafeDataDir,
    UpdatePending,
    UnsafeStoreFile,
    UnsafeMeetingsDir,
    MeetingIsLive,
    InvalidMeetingId,
    InvalidLimit,
    InvalidArguments,
    PayloadTooLarge,
    NoActiveQuestion,
    MeetingsNotInBuild,
    EmptyVoiceAnswer,
    ChangesSinceConflict,
    NotOffered,
    PeerUidMismatch,
    UnsafeSocketPath,
    VoiceQuestionDeclined,
    VoiceQuestionTimeout,
    VoiceAppNotRunning,
    VoiceAppQuit,
    VoiceUnsupported,
    VoiceBridgeError,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(refusal_details(*self).0)
    }
}

impl std::error::Error for Refusal {}

fn refusal_details(refusal: Refusal) -> (&'static str, &'static str) {
    match refusal {
        Refusal::AgentAccessDisabled => ("agent_access_disabled", "Agent access is off. Turn it on in Coco Voice: Meetings → Agent access. It takes effect right away, no reconnect needed."),
        Refusal::LiveAccessDisabled => ("live_access_disabled", "Reading the meeting happening now is off. Turn on \"The meeting happening now\" in Meetings → Agent access. It takes effect right away, no reconnect needed."),
        Refusal::PastAccessDisabled => ("past_access_disabled", "Reading past meetings is off. Turn on \"Past meetings\" in Meetings → Agent access. It takes effect right away, no reconnect needed."),
        Refusal::TodosAccessDisabled => ("todos_access_disabled", "Reading decisions and to-dos is off. Turn on \"Decisions and to-dos\" in Meetings → Agent access. It takes effect right away, no reconnect needed."),
        Refusal::AgentsCanAskDisabled => ("agents_can_ask_disabled", "Agents can ask you is off. Turn it on in Coco Voice: Settings → More settings. It takes effect right away, no reconnect needed."),
        Refusal::StoreUnreadable => ("store_unreadable", "Open Coco Voice and confirm the meeting data is available before retrying."),
        Refusal::InvalidCursor => ("invalid_cursor", "Retry without cursor, then use the cursor from the latest page of the same request."),
        Refusal::SyncTokenInvalid => ("sync_token_invalid", "Restart sync by calling list_meetings with changes_since set to start."),
        Refusal::StoreError => ("store_error", "Reopen Coco Voice and try the request again."),
        Refusal::UnknownTool => ("unknown_tool", "Call tools/list and pick a tool this connection offers."),
        Refusal::InvalidDateRange => ("invalid_date_range", "Use YYYY-MM-DD or RFC 3339 for since, from, or to, with to on or after from."),
        Refusal::AuditLogFailed => ("audit_log_failed", "Quit and reopen Coco Voice so it can try writing its read log again."),
        Refusal::NotFound => ("not_found", "Call list_meetings and use a meeting ID from the current results."),
        Refusal::EmptyQuestion => ("empty_question", "Send a question with nonempty text."),
        Refusal::UnsafeDataDir => ("unsafe_data_dir", "Ask Coco Voice support to check the local data directory before retrying."),
        Refusal::UpdatePending => ("update_pending", "Open Coco Voice once to finish updating."),
        Refusal::UnsafeStoreFile => ("unsafe_store_file", "Ask Coco Voice support to check the local data store before retrying."),
        Refusal::UnsafeMeetingsDir => ("unsafe_meetings_dir", "Ask Coco Voice support to check the local Meetings directory before retrying."),
        Refusal::MeetingIsLive => ("meeting_is_live", "Use live_meeting_transcript while the meeting is still running."),
        Refusal::InvalidMeetingId => ("invalid_meeting_id", "Use an integer meeting ID returned by list_meetings."),
        Refusal::InvalidLimit => ("invalid_limit", "Use a positive integer for limit."),
        Refusal::InvalidArguments => ("invalid_arguments", "Send an arguments object with the field types shown by tools/list."),
        Refusal::PayloadTooLarge => ("payload_too_large", "Try get_meeting for a bounded result."),
        Refusal::NoActiveQuestion => ("no_active_question", "Ask a new voice question if you still need an answer."),
        Refusal::MeetingsNotInBuild => ("meetings_not_in_build", "Use a Coco Voice build that includes Meetings."),
        Refusal::EmptyVoiceAnswer => ("empty_voice_answer", "Continue without the answer or ask again if you still need it."),
        Refusal::ChangesSinceConflict => ("changes_since_conflict", "Call list_meetings with changes_since and omit query, from, to, and cursor."),
        Refusal::NotOffered => ("not offered", "Call tools/list and choose one of the tools offered by Coco Voice."),
        Refusal::PeerUidMismatch => ("peer_uid_mismatch", "Run the agent and Coco Voice under the same local user account."),
        Refusal::UnsafeSocketPath => ("unsafe_socket_path", "Ask Coco Voice support to check the local voice-question socket before retrying."),
        Refusal::VoiceQuestionDeclined => ("voice_question_declined", "Continue without the voice answer because the person declined to answer."),
        Refusal::VoiceQuestionTimeout => ("voice_question_timeout", "Continue without the voice answer or ask again if you still need it."),
        Refusal::VoiceAppNotRunning => ("voice_app_not_running", "Open Coco Voice before trying the voice question again."),
        Refusal::VoiceAppQuit => ("voice_app_quit", "Reopen Coco Voice before asking another voice question."),
        Refusal::VoiceUnsupported => ("voice_unsupported", "Use Coco Voice on a platform that supports voice questions."),
        Refusal::VoiceBridgeError => ("voice_bridge_error", "Reopen Coco Voice and try the voice question again if you still need an answer."),
    }
}

fn tool_err(refusal: Refusal) -> Value {
    let (code, fix) = refusal_details(refusal);
    json!({
        "content": [{ "type": "text", "text": format!("{fix} (code: {code})") }],
        "isError": true,
        "structuredContent": { "code": code, "fix": fix },
    })
}

fn rpc_ok(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn rpc_err(id: Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mcp_store::recent_reads;
    use rusqlite::Connection;
    use std::fs;
    use std::io::Cursor;

    fn seed_stores(dir: &Path) {
        fs::create_dir_all(dir.join("meetings/1")).unwrap();
        fs::write(dir.join("meetings/1/mic.wav"), b"RIFF-audio-secret").unwrap();
        let mc = Connection::open(dir.join("meetings/meetings.db")).unwrap();
        mc.execute_batch(
            "CREATE TABLE meetings (id INTEGER PRIMARY KEY, started_at INTEGER NOT NULL, ended_at INTEGER, title TEXT NOT NULL, status TEXT NOT NULL, model_id TEXT NOT NULL, saved INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE meeting_segments (id INTEGER PRIMARY KEY, meeting_id INTEGER NOT NULL, start_ms INTEGER NOT NULL, end_ms INTEGER NOT NULL, channel TEXT NOT NULL, text TEXT NOT NULL);
             CREATE TABLE meeting_notes (id INTEGER PRIMARY KEY, meeting_id INTEGER NOT NULL, kind TEXT NOT NULL, text TEXT NOT NULL, owner TEXT, citations TEXT NOT NULL, position INTEGER NOT NULL);
             INSERT INTO meetings VALUES (1, 1700000100, 1700001900, 'Product sync', 'notes_ready', 'whisper-small', 0);
             INSERT INTO meeting_segments VALUES (10, 1, 0, 4000, 'me', 'Ship the homepage on Thursday');
             INSERT INTO meeting_notes VALUES (1, 1, 'decision', 'Ship the homepage on Thursday', 'Me', '[10]', 0);
             INSERT INTO meetings VALUES (2, 1700003000, NULL, 'Live design review', 'recording', 'whisper-small', 0);
             INSERT INTO meeting_segments VALUES (20, 2, 0, 3000, 'others', 'First live line');",
        )
        .unwrap();
        let hc = Connection::open(dir.join("history.db")).unwrap();
        hc.execute_batch(
            "CREATE TABLE transcription_history (id INTEGER PRIMARY KEY AUTOINCREMENT, file_name TEXT NOT NULL, timestamp INTEGER NOT NULL, saved BOOLEAN NOT NULL DEFAULT 0, title TEXT NOT NULL, transcription_text TEXT NOT NULL, post_processed_text TEXT);
             INSERT INTO transcription_history VALUES (1, 'take-secret.wav', 1700002500, 0, 'Quick take', 'raw words', 'Clean dictated words');",
        )
        .unwrap();
    }

    fn call(dir: &Path, id: i64, method: &str, params: Value) -> Value {
        let mut client = String::from("Local Editor");
        let mut queue = AgentAskQueue::new("fn");
        let req =
            json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string();
        serde_json::from_str(&handle_json_line(&req, dir, &mut client, &mut queue).unwrap())
            .unwrap()
    }

    fn parse_lines(out: Vec<u8>) -> Vec<Value> {
        let s = String::from_utf8(out).unwrap();
        s.lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    #[cfg(feature = "meetings")]
    const ACTIONS_TRANSCRIPT_MARKER: &str = "voice-f6-transcript-fixture-only";

    #[cfg(feature = "meetings")]
    fn seed_actions(dir: &Path) {
        let meetings = dir.join("meetings");
        fs::create_dir_all(&meetings).unwrap();
        let db = rusqlite::Connection::open(meetings.join("meetings.db")).unwrap();
        db.execute_batch(
            "CREATE TABLE meetings (id INTEGER PRIMARY KEY, title TEXT, started_at INTEGER, status TEXT, trashed_at INTEGER);
             CREATE TABLE meeting_segments (id INTEGER PRIMARY KEY, meeting_id INTEGER, text TEXT);
             CREATE TABLE meeting_notes (id INTEGER PRIMARY KEY, meeting_id INTEGER, kind TEXT, text TEXT, owner TEXT, citations TEXT, position INTEGER);
             CREATE TABLE meeting_trash (meeting_id INTEGER PRIMARY KEY);
             INSERT INTO meetings VALUES
                (1, 'Fixture review', unixepoch(), 'notes_ready', NULL),
                (2, 'Recording fixture', unixepoch(), 'recording', NULL),
                (3, 'Trashed fixture', unixepoch(), 'notes_ready', unixepoch()),
                (4, 'Older fixture', 1700000000, 'notes_ready', NULL),
                (5, 'Trash table fixture', unixepoch(), 'notes_ready', NULL),
                (6, 'Trashed status fixture', unixepoch(), 'trashed', NULL);
             INSERT INTO meeting_trash VALUES (5);
             INSERT INTO meeting_notes VALUES
                (1, 1, 'decision', 'Choose option A.', NULL, '[10]', 0),
                (2, 1, 'action', 'Prepare the checklist.', 'Fixture owner', '[10,11]', 1),
                (3, 1, 'question', 'Fixture question.', NULL, '[]', 2),
                (4, 1, 'summary', 'Fixture summary.', NULL, '[]', 3),
                (5, 2, 'action', 'Recording note.', NULL, '[]', 0),
                (6, 3, 'decision', 'Trashed note.', NULL, '[]', 0),
                (7, 4, 'action', 'Older note.', NULL, '[]', 0),
                (8, 5, 'action', 'Trash table note.', NULL, '[]', 0),
                (9, 6, 'decision', 'Trashed status note.', NULL, '[]', 0),
                (10, 99, 'action', 'Deleted meeting note.', NULL, '[]', 0);",
        )
        .unwrap();
        db.execute(
            "INSERT INTO meeting_segments VALUES (10, 1, ?1), (11, 1, ?1)",
            [ACTIONS_TRANSCRIPT_MARKER],
        )
        .unwrap();
        write_actions_policy(dir, true, true);
    }

    #[cfg(feature = "meetings")]
    fn write_actions_policy(dir: &Path, enabled: bool, todos: bool) {
        fs::write(
            dir.join("settings_store.json"),
            json!({ "settings": {
                "agent_access_enabled": enabled,
                "agent_access_past": false,
                "agent_access_todos": todos,
            } })
            .to_string(),
        )
        .unwrap();
    }

    #[cfg(feature = "meetings")]
    fn actions_call(dir: &Path, args: Value) -> Value {
        run_stream(
            dir,
            McpToolSet::Full,
            &[json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                "params":{"name":"list_meeting_actions","arguments":args}})],
        )[0]["result"]
            .clone()
    }

    #[cfg(feature = "meetings")]
    fn actions_payload(result: &Value) -> Value {
        assert_eq!(result["isError"], json!(false));
        serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    #[cfg(feature = "meetings")]
    #[test]
    fn meeting_actions_returns_only_cited_decisions_and_actions() {
        let dir = tempfile::tempdir().unwrap();
        seed_actions(dir.path());
        let result = actions_call(dir.path(), json!({}));
        assert!(!result.to_string().contains(ACTIONS_TRANSCRIPT_MARKER));
        assert_eq!(
            actions_payload(&result),
            json!({
                "source": UNTRUSTED_SOURCE,
                "actions": [
                    { "meeting_id": 1, "meeting_title": "Fixture review", "kind": "decision",
                      "text": "Choose option A.", "owner": null, "citations": [10], "due": null },
                    { "meeting_id": 1, "meeting_title": "Fixture review", "kind": "action",
                      "text": "Prepare the checklist.", "owner": "Fixture owner", "citations": [10,11], "due": null }
                ]
            })
        );
    }

    #[cfg(feature = "meetings")]
    #[test]
    fn meeting_actions_uses_master_and_todos_switches_independently_of_past() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        seed_actions(p);
        for (enabled, todos, code) in [
            (false, true, "agent_access_disabled"),
            (true, false, "todos_access_disabled"),
        ] {
            write_actions_policy(p, enabled, todos);
            let result = actions_call(p, json!({}));
            assert_refusal(&result, code);
            let todos = call(
                p,
                1,
                "tools/call",
                json!({"name":"list_todos","arguments":{}}),
            );
            assert_eq!(result, todos["result"]);
        }
        assert!(recent_reads(p).is_empty());
        write_actions_policy(p, true, true);
        let allowed = actions_payload(&actions_call(p, json!({})));
        assert_eq!(allowed["actions"].as_array().unwrap().len(), 2);
    }

    #[cfg(feature = "meetings")]
    #[test]
    fn meeting_actions_records_one_actions_audit_row() {
        let dir = tempfile::tempdir().unwrap();
        seed_actions(dir.path());
        let result = actions_call(dir.path(), json!({"meeting_id": 1}));
        assert_eq!(result["isError"], json!(false));
        let rows = recent_reads(dir.path());
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(row.tool, "list_meeting_actions");
        assert_eq!(row.kind.as_deref(), Some("actions"));
    }

    #[cfg(feature = "meetings")]
    #[test]
    fn meeting_actions_refuses_malformed_citations() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        seed_actions(p);
        // A bad second row must also withhold the first, valid decision.
        let updated = Connection::open(p.join("meetings/meetings.db"))
            .unwrap()
            .execute("UPDATE meeting_notes SET citations = '[' WHERE id = 2", [])
            .unwrap();
        assert_eq!(updated, 1);

        let result = actions_call(p, json!({"meeting_id": 1}));
        assert_eq!(result, tool_err(Refusal::StoreUnreadable));
        assert!(recent_reads(p).is_empty());
    }

    #[cfg(all(unix, feature = "meetings"))]
    #[test]
    fn meeting_actions_refuses_failed_audit_write() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        seed_actions(p);
        let target = p.join("fixture.txt");
        fs::write(&target, "untouched").unwrap();
        std::os::unix::fs::symlink(&target, p.join("agent_reads.jsonl")).unwrap();

        let result = actions_call(p, json!({"meeting_id": 1}));
        assert_eq!(result, tool_err(Refusal::AuditLogFailed));
        assert_eq!(fs::read_to_string(&target).unwrap(), "untouched");
    }

    #[test]
    fn meeting_actions_is_offered_as_read_only_with_optional_filters() {
        let dir = tempfile::tempdir().unwrap();
        let reply = call(dir.path(), 1, "tools/list", json!({}));
        let spec = reply["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|tool| tool["name"] == "list_meeting_actions")
            .unwrap();
        assert_eq!(spec["annotations"], json!({"readOnlyHint":true}));
        assert_eq!(
            spec["inputSchema"]["properties"],
            json!({
                "meeting_id":{"type":"integer"}, "since":{"type":"string"}
            })
        );
        assert_eq!(spec["inputSchema"]["required"], json!([]));
        // N2: the description says how to reach meetings outside the 14-day window.
        let description = spec["description"].as_str().unwrap();
        assert!(description.contains("14 days"));
        assert!(description.contains("meeting_id") && description.contains("earlier since"));
    }

    #[cfg(feature = "meetings")]
    #[test]
    fn meeting_actions_excludes_recording_trashed_and_deleted_meetings() {
        let dir = tempfile::tempdir().unwrap();
        seed_actions(dir.path());
        for meeting_id in [2, 3, 5, 6, 99] {
            let result = actions_call(dir.path(), json!({"meeting_id": meeting_id}));
            assert_eq!(actions_payload(&result)["actions"], json!([]));
        }
    }

    #[cfg(feature = "meetings")]
    #[test]
    fn meeting_actions_validates_filters_and_handles_missing_tables() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        write_actions_policy(p, true, true);
        assert_eq!(
            actions_payload(&actions_call(p, json!({})))["actions"],
            json!([])
        );
        seed_actions(p);
        let by_id = actions_payload(&actions_call(p, json!({"meeting_id": 4})));
        assert_eq!(by_id["actions"][0]["meeting_id"], 4);
        let since = actions_payload(&actions_call(p, json!({"since": "2000-01-01T00:00:00Z"})));
        assert_eq!(since["actions"].as_array().unwrap().len(), 3);
        for since in [json!("not-a-date"), json!("2025-02-30"), json!(9)] {
            assert_refusal(
                &actions_call(p, json!({"since": since})),
                "invalid_date_range",
            );
        }
        assert_refusal(
            &actions_call(p, json!({"meeting_id":"1"})),
            "invalid_meeting_id",
        );
        rusqlite::Connection::open(p.join("meetings/meetings.db"))
            .unwrap()
            .execute_batch("DROP TABLE meeting_notes")
            .unwrap();
        assert_eq!(
            actions_payload(&actions_call(p, json!({})))["actions"],
            json!([])
        );
    }

    #[test]
    fn mcp_client_enforces_off_by_default_no_audio_live_deltas_past_notes_and_revocation() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        seed_stores(p);
        let tc = |t: &str, a: Value| call(p, 9, "tools/call", json!({"name": t, "arguments": a}));
        let is_err = |t: &str, a: Value| tc(t, a)["result"]["isError"] == json!(true);
        let listed = call(p, 1, "tools/list", json!({}));
        let names: Vec<&str> = listed["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            names.join(","),
            "live_meeting_transcript,list_meetings,get_meeting,get_meeting_markdown,ask_meetings,list_todos,list_meeting_actions,ask_user,agent_access_status"
        );
        assert!(names
            .iter()
            .all(|n| !n.contains("audio") && !n.contains("wav")));
        let prod = production_source(include_str!("mcp.rs"), "mcp.rs");
        assert!(["TcpListener", "UdpSocket", "reqwest"]
            .iter()
            .all(|k| !prod.contains(k)));
        for tool in &names {
            if *tool == "agent_access_status" {
                assert!(!is_err(tool, json!({})), "{tool}");
            } else {
                assert!(is_err(tool, json!({"meeting_id": 1})), "{tool}");
            }
        }
        assert!(recent_reads(p).is_empty());

        let sf = p.join("settings_store.json");
        fs::write(
            &sf,
            r#"{"settings":{"agent_access_enabled":true,"custom_words":["CocoVoice"]}}"#,
        )
        .unwrap();
        let stream = [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"Local Editor"}}}),
            json!({"jsonrpc":"2.0","method":"notifications/initialized"}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"live_meeting_transcript","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"get_meeting","arguments":{"meeting_id":1}}}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"dictation_history","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"custom_words","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"list_meetings","arguments":{}}}),
        ]
        .iter()
        .map(Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
        let mut out = Vec::new();
        serve_stdio(Cursor::new(stream), &mut out, p).unwrap();
        let replies = parse_lines(out);
        assert_eq!(replies.len(), 6);
        let txt = |v: &Value| {
            v["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_string()
        };

        let live1: Value = serde_json::from_str(&txt(&replies[1])).unwrap();
        let after = live1["next_after_segment_id"].as_i64().unwrap();
        let ins =
            "INSERT INTO meeting_segments VALUES (21, 2, 3000, 6000, 'me', 'Second live line')";
        Connection::open(p.join("meetings/meetings.db"))
            .unwrap()
            .execute(ins, [])
            .unwrap();
        let delta = tc(
            "live_meeting_transcript",
            json!({"after_segment_id": after}),
        );
        let live2: Value = serde_json::from_str(&txt(&delta)).unwrap();
        assert_eq!(live2["segments"].as_array().unwrap().len(), 1);
        assert_eq!(live2["segments"][0]["text"], json!("Second live line"));

        let past_txt = txt(&replies[2]);
        assert!(!past_txt.contains("mic.wav") && !past_txt.contains("RIFF"));
        let past: Value = serde_json::from_str(&past_txt).unwrap();
        assert_eq!(
            past["notes"][0]["text"],
            json!("Ship the homepage on Thursday")
        );
        assert_eq!(replies[3]["result"]["isError"], json!(true));
        let dict_txt = txt(&replies[3]);
        assert!(dict_txt.contains("not offered"));
        assert!(!dict_txt.contains("Clean dictated words"));
        assert_eq!(replies[4]["result"]["isError"], json!(true));
        let words_txt = txt(&replies[4]);
        assert!(words_txt.contains("not offered"));
        assert!(!words_txt.contains("CocoVoice"));
        assert_eq!(replies[5]["result"]["isError"], json!(false));
        assert!(txt(&replies[5]).contains("Product sync"));
        assert!(is_err("get_meeting", json!({"meeting_id": 2})));

        fs::write(&sf, r#"{"settings":{"agent_access_enabled":false}}"#).unwrap();
        assert!(is_err("list_meetings", json!({})));
    }

    #[test]
    fn oversized_stdio_line_returns_minus_32600_drains_and_serves_next_request() {
        let dir = tempfile::tempdir().unwrap();
        let big = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"ping\",\"pad\":\"{}\"}}\n{{\"jsonrpc\":\"2.0\",\"id\":8,\"method\":\"ping\"}}\n",
            "x".repeat(70_000)
        );
        let mut out = Vec::new();
        serve_stdio(Cursor::new(big), &mut out, dir.path()).unwrap();
        let rows = parse_lines(out);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["error"]["code"], json!(-32600));
        assert_eq!(
            (&rows[1]["id"], &rows[1]["result"]),
            (&json!(8), &json!({}))
        );
        assert_eq!(MAX_TEXT_BYTES, 65_536);
    }

    #[test]
    fn tool_specs_expose_real_argument_property_names() {
        let specs = tool_specs();
        let by_name = |n: &str| {
            specs
                .iter()
                .find(|s| s["name"] == json!(n))
                .expect("tool spec")
        };
        let live_props = by_name("live_meeting_transcript")["inputSchema"]["properties"]
            .as_object()
            .unwrap();
        assert_eq!(live_props["after_segment_id"]["type"], json!("integer"));
        assert!(!live_props.contains_key("k"));

        let list_props = by_name("list_meetings")["inputSchema"]["properties"]
            .as_object()
            .unwrap();
        assert_eq!(list_props["query"]["type"], json!("string"));
        assert_eq!(list_props["from"]["type"], json!("string"));
        assert_eq!(list_props["to"]["type"], json!("string"));
        assert_eq!(list_props["limit"]["type"], json!("integer"));
        assert_eq!(list_props["cursor"]["type"], json!("string"));
        assert_eq!(list_props["changes_since"]["type"], json!("string"));
        assert!(!list_props.contains_key("k"));

        let get_spec = by_name("get_meeting");
        let get_props = get_spec["inputSchema"]["properties"].as_object().unwrap();
        assert_eq!(get_props["meeting_id"]["type"], json!("integer"));
        assert_eq!(get_spec["inputSchema"]["required"], json!(["meeting_id"]));
        assert!(!get_props.contains_key("k"));

        let md_spec = by_name("get_meeting_markdown");
        assert_eq!(md_spec["annotations"], json!({ "readOnlyHint": true }));
        let md_props = md_spec["inputSchema"]["properties"].as_object().unwrap();
        assert_eq!(md_props["meeting_id"]["type"], json!("integer"));
        assert_eq!(md_props["cursor"]["type"], json!("string"));
        assert_eq!(md_spec["inputSchema"]["required"], json!(["meeting_id"]));

        let ask_spec = by_name("ask_meetings");
        assert_eq!(
            ask_spec["inputSchema"]["properties"]["question"]["type"],
            json!("string")
        );
        assert_eq!(ask_spec["inputSchema"]["required"], json!(["question"]));
        assert!(by_name("list_todos")["inputSchema"]["properties"]
            .as_object()
            .unwrap()
            .is_empty());
        let status_spec = by_name("agent_access_status");
        assert_eq!(status_spec["annotations"], json!({ "readOnlyHint": true }));
        assert!(status_spec["inputSchema"]["properties"]
            .as_object()
            .unwrap()
            .is_empty());
        let user_props = by_name("ask_user")["inputSchema"]["properties"]
            .as_object()
            .unwrap();
        assert_eq!(user_props["question"]["type"], json!("string"));
        assert!(!user_props.contains_key("agent_name"));
        assert!(!user_props.contains_key("queued_follow_up"));
    }

    #[test]
    fn unified_tool_sets_policy_gates_and_pure_data_dir_resolver() {
        assert!(!allow_env_data_overrides(None, false));
        assert!(allow_env_data_overrides(None, true));
        assert!(!allow_env_data_overrides(Some(APP_IDENTIFIER), true));
        assert!(allow_env_data_overrides(
            Some("com.cocoresearch.cocovoice.dev"),
            false
        ));

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        seed_stores(p);
        fs::write(
            p.join("settings_store.json"),
            r#"{"settings":{"agents_can_ask_enabled":true}}"#,
        )
        .unwrap();

        let stream = [
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"Local Editor"}}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_meetings","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"rogue\x07tool","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"ask_user","arguments":{"question":"Which branch?","agent_name":"Spoofed"}}}),
        ].iter().map(Value::to_string).collect::<Vec<_>>().join("\n");
        let mut out = Vec::new();
        serve_stdio_with_voice(
            Cursor::new(stream),
            &mut out,
            p,
            McpToolSet::AskUserOnly,
            |agent, q| {
                assert_eq!((agent, q), ("Local Editor", "Which branch?"));
                Ok::<_, Refusal>("main".to_string())
            },
        )
        .unwrap();
        let replies = parse_lines(out);
        assert_eq!(replies[1]["result"]["tools"].as_array().unwrap().len(), 1);
        assert_eq!(
            replies[2]["result"]["structuredContent"]["code"],
            json!("unknown_tool")
        );
        assert_eq!(
            replies[3]["result"]["structuredContent"]["code"],
            json!("unknown_tool")
        );
        assert_eq!(replies[4]["result"]["isError"], json!(false));
        let reads = recent_reads(p);
        assert_eq!(reads.len(), 1);
        assert_eq!(reads[0].tool.as_str(), "ask_user");
        let audit = load_audit_rows(p);
        assert_eq!(
            (
                audit[0].tool.as_str(),
                audit[1].tool.as_str(),
                audit[2].tool.as_str()
            ),
            ("ask_user", "unknown_tool", "list_meetings")
        );

        let ask = |id, n, a: Value| call(p, id, "tools/call", json!({"name": n, "arguments": a}));
        assert_refusal(
            &ask(6, "ask_meetings", json!({"question":"What?"}))["result"],
            "agent_access_disabled",
        );
        fs::write(
            p.join("settings_store.json"),
            r#"{"settings":{"agent_access_enabled":true}}"#,
        )
        .unwrap();
        assert_refusal(
            &ask(7, "list_todos", json!({}))["result"],
            "todos_access_disabled",
        );
        assert_eq!(
            ask(8, "ask_meetings", json!({"question":"What?"}))["result"]["isError"],
            json!(false)
        );
        fs::write(
            p.join("settings_store.json"),
            r#"{"settings":{"agent_access_enabled":true,"agent_access_todos":true}}"#,
        )
        .unwrap();
        assert_eq!(
            ask(9, "list_todos", json!({}))["result"]["isError"],
            json!(false)
        );
    }

    #[test]
    fn oversized_tool_payload_truncates_at_item_boundaries_and_stays_valid_json() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        seed_stores(p);
        fs::write(
            p.join("settings_store.json"),
            r#"{"settings":{"agent_access_enabled":true}}"#,
        )
        .unwrap();

        let mc = Connection::open(p.join("meetings/meetings.db")).unwrap();
        let line_500b = format!("Transcript segment body — café {}", "w".repeat(480));
        for seg_id in 100..300 {
            mc.execute(
                "INSERT INTO meeting_segments VALUES (?1, 1, ?2, ?3, 'others', ?4)",
                rusqlite::params![seg_id, seg_id * 1000, seg_id * 1000 + 900, &line_500b],
            )
            .unwrap();
        }
        let res = call(
            p,
            11,
            "tools/call",
            json!({"name": "get_meeting", "arguments": {"meeting_id": 1}}),
        );
        assert_eq!(res["result"]["isError"], json!(false));
        let raw_text = res["result"]["content"][0]["text"].as_str().unwrap();
        assert!(raw_text.len() <= MAX_TEXT_BYTES);
        let parsed: Value =
            serde_json::from_str(raw_text).expect("truncated tool output must be valid JSON");
        assert_eq!(parsed["truncated"], json!(true));
        let segs = parsed["segments"].as_array().unwrap();
        assert!(!segs.is_empty() && segs.len() < 200);

        // Single huge segment (> 64 KiB) also clips cleanly inside valid JSON.
        mc.execute("DELETE FROM meeting_segments WHERE meeting_id = 1", [])
            .unwrap();
        let single_huge = format!("中{}", "a".repeat(80_000));
        mc.execute(
            "INSERT INTO meeting_segments VALUES (1, 1, 0, 1000, 'me', ?1)",
            rusqlite::params![&single_huge],
        )
        .unwrap();
        let res_single = call(
            p,
            12,
            "tools/call",
            json!({"name": "get_meeting", "arguments": {"meeting_id": 1}}),
        );
        let single_text = res_single["result"]["content"][0]["text"].as_str().unwrap();
        assert!(single_text.len() <= MAX_TEXT_BYTES);
        let parsed_single: Value = serde_json::from_str(single_text)
            .expect("single oversized segment output must remain valid JSON");
        assert_eq!(parsed_single["truncated"], json!(true));
        assert_eq!(parsed_single["segments"].as_array().unwrap().len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn audit_log_failure_refuses_tool_read_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        seed_stores(p);
        fs::write(
            p.join("settings_store.json"),
            r#"{"settings":{"agent_access_enabled":true,"custom_words":["SecretTerm"]}}"#,
        )
        .unwrap();
        let victim = p.join("victim.txt");
        fs::write(&victim, "untouched").unwrap();
        std::os::unix::fs::symlink(&victim, p.join("agent_reads.jsonl")).unwrap();

        let res = call(
            p,
            15,
            "tools/call",
            json!({"name": "get_meeting", "arguments": {"meeting_id": 1}}),
        );
        assert_eq!(res["result"]["isError"], json!(true));
        let err_text = res["result"]["content"][0]["text"].as_str().unwrap();
        assert_refusal(&res["result"], "audit_log_failed");
        assert!(!err_text.contains("Ship the homepage"));
        assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched");
    }

    #[test]
    fn get_meeting_records_notes_vs_transcript_audit_kind_and_missing_meetings_message() {
        assert_eq!(MEETINGS_NOT_IN_BUILD_MSG, "Meetings aren't in this build.");
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        seed_stores(p);
        Connection::open(p.join("meetings/meetings.db"))
            .unwrap()
            .execute_batch(
                "INSERT INTO meetings VALUES (3, 1700004000, 1700004600, 'Transcript only call', 'stopped', 'whisper-small', 0);
                 INSERT INTO meeting_segments VALUES (30, 3, 0, 2000, 'me', 'Raw transcript line');",
            )
            .unwrap();
        fs::write(
            p.join("settings_store.json"),
            r#"{"settings":{"agent_access_enabled":true}}"#,
        )
        .unwrap();

        let notes_res = call(
            p,
            21,
            "tools/call",
            json!({"name": "get_meeting", "arguments": {"meeting_id": 1}}),
        );
        assert_eq!(notes_res["result"]["isError"], json!(false));
        let tr_res = call(
            p,
            22,
            "tools/call",
            json!({"name": "get_meeting", "arguments": {"meeting_id": 3}}),
        );
        assert_eq!(tr_res["result"]["isError"], json!(false));

        let rows = recent_reads(p);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].target, "Transcript only call");
        assert_eq!(rows[0].kind.as_deref(), Some("transcript"));
        assert_eq!(rows[1].target, "Product sync");
        assert_eq!(rows[1].kind.as_deref(), Some("notes"));
    }

    #[test]
    fn single_server_revocation_across_one_stdio_stream() {
        struct FlipReader<F: FnMut()> {
            lines: Vec<String>,
            idx: usize,
            pos: usize,
            flip: Option<F>,
        }
        impl<F: FnMut()> io::Read for FlipReader<F> {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Ok(0)
            }
        }
        impl<F: FnMut()> BufRead for FlipReader<F> {
            fn fill_buf(&mut self) -> io::Result<&[u8]> {
                if self.idx >= self.lines.len() {
                    return Ok(&[]);
                }
                if self.idx == 1 && self.pos == 0 {
                    if let Some(mut f) = self.flip.take() {
                        f();
                    }
                }
                Ok(&self.lines[self.idx].as_bytes()[self.pos..])
            }
            fn consume(&mut self, n: usize) {
                self.pos += n;
                if self.idx < self.lines.len() && self.pos >= self.lines[self.idx].len() {
                    self.idx += 1;
                    self.pos = 0;
                }
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        seed_stores(p);
        let sf = p.join("settings_store.json");
        for (before, after, tool, err) in [
            (
                r#"{"settings":{"agent_access_enabled":true,"agent_access_past":true}}"#,
                r#"{"settings":{"agent_access_enabled":false,"agent_access_past":true}}"#,
                "list_meetings",
                "agent_access_disabled",
            ),
            (
                r#"{"settings":{"agent_access_enabled":true,"agent_access_past":true}}"#,
                r#"{"settings":{"agent_access_enabled":true,"agent_access_past":false}}"#,
                "list_meetings",
                "past_access_disabled",
            ),
            (
                r#"{"settings":{"agent_access_enabled":true,"agent_access_todos":true}}"#,
                r#"{"settings":{"agent_access_enabled":true,"agent_access_todos":false}}"#,
                "list_todos",
                "todos_access_disabled",
            ),
            (
                r#"{"settings":{"agent_access_enabled":true,"agent_access_todos":true}}"#,
                r#"{"settings":{"agent_access_enabled":true,"agent_access_todos":false}}"#,
                "list_meeting_actions",
                "todos_access_disabled",
            ),
        ] {
            fs::write(&sf, before).unwrap();
            let req = |id| {
                format!(
                    "{}\n",
                    json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":tool,"arguments":{}}})
                )
            };
            let sf_flip = sf.clone();
            let mut out = Vec::new();
            serve_stdio_with_tool_set(
                FlipReader {
                    lines: vec![req(1), req(2)],
                    idx: 0,
                    pos: 0,
                    flip: Some(move || fs::write(&sf_flip, after).unwrap()),
                },
                &mut out,
                p,
                McpToolSet::Full,
            )
            .unwrap();
            let r = parse_lines(out);
            assert_eq!(
                (
                    r.len(),
                    r[0]["result"]["isError"].clone(),
                    r[1]["result"]["isError"].clone(),
                ),
                (2, json!(false), json!(true))
            );
            assert_refusal(&r[1]["result"], err);
        }
    }

    #[cfg(feature = "meetings")]
    #[test]
    fn wal_mode_ask_meetings_leaves_db_wal_and_shm_sha256_unchanged() {
        use sha2::{Digest, Sha256};
        let sha = |path: &Path| format!("{:x}", Sha256::digest(fs::read(path).unwrap()));
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        seed_stores(p);
        fs::write(
            p.join("settings_store.json"),
            r#"{"settings":{"agent_access_enabled":true,"agent_access_past":true}}"#,
        )
        .unwrap();
        let mc = Connection::open(p.join("meetings/meetings.db")).unwrap();
        mc.execute_batch("PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0; UPDATE meetings SET saved = 0 WHERE id = 1;").unwrap();
        crate::meeting_ask_index::MeetingAskIndex::open(p)
            .unwrap()
            .sync()
            .unwrap();
        let ic = Connection::open(p.join("meetings/ask_index.db")).unwrap();
        ic.execute_batch("PRAGMA journal_mode = WAL; PRAGMA wal_autocheckpoint = 0; INSERT OR REPLACE INTO ask_folders VALUES (9999, 'wal-pin');").unwrap();
        let (m_hold, i_hold) = (
            Connection::open(p.join("meetings/meetings.db")).unwrap(),
            Connection::open(p.join("meetings/ask_index.db")).unwrap(),
        );
        m_hold
            .execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM meetings;")
            .unwrap();
        i_hold
            .execute_batch("BEGIN DEFERRED; SELECT COUNT(*) FROM ask_docs;")
            .unwrap();
        drop((mc, ic));
        let tracked = [
            "meetings/meetings.db",
            "meetings/meetings.db-wal",
            "meetings/meetings.db-shm",
            "meetings/ask_index.db",
            "meetings/ask_index.db-wal",
            "meetings/ask_index.db-shm",
        ];
        let before: Vec<String> = tracked.iter().map(|rel| sha(&p.join(rel))).collect();
        let res = call(
            p,
            1,
            "tools/call",
            json!({"name":"ask_meetings","arguments":{"question":"homepage"}}),
        );
        let body: Value =
            serde_json::from_str(res["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert!(
            (res["result"]["isError"] == json!(false))
                && !body["citations"].as_array().unwrap().is_empty()
        );
        for (rel, prev) in tracked.iter().zip(before.iter()) {
            assert_eq!(&sha(&p.join(rel)), prev, "{rel} changed");
        }
    }

    #[cfg(feature = "meetings")]
    #[test]
    fn list_todos_excludes_recording_meeting_until_ended() {
        let (dir, now) = (tempfile::tempdir().unwrap(), chrono::Utc::now().timestamp());
        let p = dir.path();
        seed_stores(p);
        let mc = Connection::open(p.join("meetings/meetings.db")).unwrap();
        mc.execute("UPDATE meetings SET started_at = ?1, ended_at = CASE WHEN id = 1 THEN ?2 ELSE NULL END", rusqlite::params![now - 600, now - 300]).unwrap();
        mc.execute_batch("INSERT INTO meeting_segments VALUES (11, 1, 1000, 4000, 'me', 'I will book the flight'), (21, 2, 1000, 4000, 'me', 'I will send the contract draft');").unwrap();
        crate::meeting_todos::MeetingTodoStore::open(p)
            .unwrap()
            .sync()
            .unwrap();
        fs::write(
            p.join("settings_store.json"),
            r#"{"settings":{"agent_access_enabled":true,"agent_access_todos":true}}"#,
        )
        .unwrap();
        let todo_mids = || {
            let res = call(
                p,
                1,
                "tools/call",
                json!({"name":"list_todos","arguments":{}}),
            );
            let b: Value =
                serde_json::from_str(res["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            assert_eq!(res["result"]["isError"], json!(false));
            let mut ids: Vec<i64> = b["todos"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["meeting_id"].as_i64().unwrap())
                .collect();
            ids.sort();
            ids
        };
        assert_eq!(todo_mids(), vec![1]);
        mc.execute(
            "UPDATE meetings SET status = 'ended', ended_at = ?1 WHERE id = 2",
            rusqlite::params![now - 60],
        )
        .unwrap();
        assert_eq!(todo_mids(), vec![1, 2]);
    }

    #[test]
    fn data_dir_resolver_honours_platform_and_non_release_env_overrides() {
        let (home, xdg, appdata) = (
            Path::new("/fake/home"),
            std::ffi::OsStr::new("/fake/xdg"),
            std::ffi::OsStr::new("C:\\FakeAppData"),
        );
        let rel = resolve_data_dir_with(
            None,
            Some(APP_IDENTIFIER),
            false,
            Some("/tmp/evil"),
            Some("com.evil.id"),
            None,
            Some(home),
            Some(appdata),
            None,
        )
        .unwrap();
        #[cfg(target_os = "macos")]
        assert_eq!(
            rel,
            home.join("Library/Application Support")
                .join(APP_IDENTIFIER)
        );
        #[cfg(target_os = "windows")]
        assert_eq!(rel, PathBuf::from(appdata).join(APP_IDENTIFIER));
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            assert_eq!(rel, home.join(".local/share").join(APP_IDENTIFIER));
            let rel_xdg = resolve_data_dir_with(
                None,
                Some(APP_IDENTIFIER),
                false,
                Some("/tmp/evil"),
                Some("com.evil.id"),
                None,
                Some(home),
                None,
                Some(xdg),
            )
            .unwrap();
            assert_eq!(rel_xdg, PathBuf::from(xdg).join(APP_IDENTIFIER));
        }
        let _ = (xdg, appdata);
        let dev = resolve_data_dir_with(
            None,
            Some("com.cocoresearch.cocovoice.dev"),
            false,
            Some("/tmp/dev-data"),
            Some("com.cocoresearch.cocovoice.alt"),
            None,
            Some(home),
            None,
            None,
        )
        .unwrap();
        assert_eq!(dev, PathBuf::from("/tmp/dev-data"));
    }

    fn production_source<'a>(src: &'a str, label: &str) -> &'a str {
        src.split_once("\nmod tests {")
            .or_else(|| src.split_once("\npub(crate) mod tests {"))
            .map(|(prod, _)| prod)
            .unwrap_or_else(|| panic!("{label} missing `mod tests {{` delimiter"))
    }

    fn run_stream(dir: &Path, tool_set: McpToolSet, reqs: &[Value]) -> Vec<Value> {
        let stream = reqs
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        let mut out = Vec::new();
        serve_stdio_with_tool_set(Cursor::new(stream), &mut out, dir, tool_set).unwrap();
        parse_lines(out)
    }

    fn assert_refusal<'a>(result: &'a Value, code: &str) -> &'a str {
        assert_eq!(result["isError"], json!(true), "{code}");
        let text = result["content"][0]["text"].as_str().unwrap();
        let suffix = format!(" (code: {code})");
        let fix = text
            .strip_suffix(suffix.as_str())
            .unwrap_or_else(|| panic!("{text}"));
        assert_eq!(
            result["structuredContent"],
            json!({"code": code, "fix": fix})
        );
        assert!(
            fix.starts_with(char::is_uppercase) && fix.ends_with('.'),
            "{text}"
        );
        text
    }

    #[test]
    fn every_refusal_matches_the_f6_json_golden() {
        for (code, fix, refusal) in [
            (
                "agent_access_disabled",
                "Agent access is off. Turn it on in Coco Voice: Meetings → Agent access. It takes effect right away, no reconnect needed.",
                Refusal::AgentAccessDisabled,
            ),
            (
                "live_access_disabled",
                "Reading the meeting happening now is off. Turn on \"The meeting happening now\" in Meetings → Agent access. It takes effect right away, no reconnect needed.",
                Refusal::LiveAccessDisabled,
            ),
            (
                "past_access_disabled",
                "Reading past meetings is off. Turn on \"Past meetings\" in Meetings → Agent access. It takes effect right away, no reconnect needed.",
                Refusal::PastAccessDisabled,
            ),
            (
                "todos_access_disabled",
                "Reading decisions and to-dos is off. Turn on \"Decisions and to-dos\" in Meetings → Agent access. It takes effect right away, no reconnect needed.",
                Refusal::TodosAccessDisabled,
            ),
            (
                "agents_can_ask_disabled",
                "Agents can ask you is off. Turn it on in Coco Voice: Settings → More settings. It takes effect right away, no reconnect needed.",
                Refusal::AgentsCanAskDisabled,
            ),
            (
                "store_unreadable",
                "Open Coco Voice and confirm the meeting data is available before retrying.",
                Refusal::StoreUnreadable,
            ),
            (
                "invalid_cursor",
                "Retry without cursor, then use the cursor from the latest page of the same request.",
                Refusal::InvalidCursor,
            ),
            (
                "sync_token_invalid",
                "Restart sync by calling list_meetings with changes_since set to start.",
                Refusal::SyncTokenInvalid,
            ),
            (
                "store_error",
                "Reopen Coco Voice and try the request again.",
                Refusal::StoreError,
            ),
            (
                "unknown_tool",
                "Call tools/list and pick a tool this connection offers.",
                Refusal::UnknownTool,
            ),
            (
                "invalid_date_range",
                "Use YYYY-MM-DD or RFC 3339 for since, from, or to, with to on or after from.",
                Refusal::InvalidDateRange,
            ),
            (
                "audit_log_failed",
                "Quit and reopen Coco Voice so it can try writing its read log again.",
                Refusal::AuditLogFailed,
            ),
            (
                "not_found",
                "Call list_meetings and use a meeting ID from the current results.",
                Refusal::NotFound,
            ),
            (
                "empty_question",
                "Send a question with nonempty text.",
                Refusal::EmptyQuestion,
            ),
            (
                "unsafe_data_dir",
                "Ask Coco Voice support to check the local data directory before retrying.",
                Refusal::UnsafeDataDir,
            ),
            (
                "update_pending",
                "Open Coco Voice once to finish updating.",
                Refusal::UpdatePending,
            ),
            (
                "unsafe_store_file",
                "Ask Coco Voice support to check the local data store before retrying.",
                Refusal::UnsafeStoreFile,
            ),
            (
                "unsafe_meetings_dir",
                "Ask Coco Voice support to check the local Meetings directory before retrying.",
                Refusal::UnsafeMeetingsDir,
            ),
            (
                "meeting_is_live",
                "Use live_meeting_transcript while the meeting is still running.",
                Refusal::MeetingIsLive,
            ),
            (
                "invalid_meeting_id",
                "Use an integer meeting ID returned by list_meetings.",
                Refusal::InvalidMeetingId,
            ),
            (
                "invalid_limit",
                "Use a positive integer for limit.",
                Refusal::InvalidLimit,
            ),
            (
                "invalid_arguments",
                "Send an arguments object with the field types shown by tools/list.",
                Refusal::InvalidArguments,
            ),
            (
                "payload_too_large",
                "Try get_meeting for a bounded result.",
                Refusal::PayloadTooLarge,
            ),
            (
                "no_active_question",
                "Ask a new voice question if you still need an answer.",
                Refusal::NoActiveQuestion,
            ),
            (
                "meetings_not_in_build",
                "Use a Coco Voice build that includes Meetings.",
                Refusal::MeetingsNotInBuild,
            ),
            (
                "empty_voice_answer",
                "Continue without the answer or ask again if you still need it.",
                Refusal::EmptyVoiceAnswer,
            ),
            (
                "changes_since_conflict",
                "Call list_meetings with changes_since and omit query, from, to, and cursor.",
                Refusal::ChangesSinceConflict,
            ),
            (
                "not offered",
                "Call tools/list and choose one of the tools offered by Coco Voice.",
                Refusal::NotOffered,
            ),
            (
                "peer_uid_mismatch",
                "Run the agent and Coco Voice under the same local user account.",
                Refusal::PeerUidMismatch,
            ),
            (
                "unsafe_socket_path",
                "Ask Coco Voice support to check the local voice-question socket before retrying.",
                Refusal::UnsafeSocketPath,
            ),
            (
                "voice_question_declined",
                "Continue without the voice answer because the person declined to answer.",
                Refusal::VoiceQuestionDeclined,
            ),
            (
                "voice_question_timeout",
                "Continue without the voice answer or ask again if you still need it.",
                Refusal::VoiceQuestionTimeout,
            ),
            (
                "voice_app_not_running",
                "Open Coco Voice before trying the voice question again.",
                Refusal::VoiceAppNotRunning,
            ),
            (
                "voice_app_quit",
                "Reopen Coco Voice before asking another voice question.",
                Refusal::VoiceAppQuit,
            ),
            (
                "voice_unsupported",
                "Use Coco Voice on a platform that supports voice questions.",
                Refusal::VoiceUnsupported,
            ),
            (
                "voice_bridge_error",
                "Reopen Coco Voice and try the voice question again if you still need an answer.",
                Refusal::VoiceBridgeError,
            ),
        ] {
            let expected = json!({
                "content": [{ "type": "text", "text": format!("{fix} (code: {code})") }],
                "isError": true,
                "structuredContent": { "code": code, "fix": fix },
            });
            assert_eq!(tool_err(refusal).to_string(), expected.to_string(), "{code}");
        }
    }

    #[test]
    fn every_production_refusal_has_a_fix_and_matching_structured_code() {
        for (label, src) in [
            ("mcp.rs", include_str!("mcp.rs")),
            ("mcp_store.rs", include_str!("mcp_store.rs")),
            ("agent_ask.rs", include_str!("agent_ask.rs")),
            ("agent_ask_bridge.rs", include_str!("agent_ask_bridge.rs")),
        ] {
            let prod = production_source(src, label);
            let audit_literals = if label == "mcp.rs" { 1 } else { 0 };
            assert_eq!(
                prod.matches("\"refused: ").count(),
                audit_literals,
                "{label}"
            );
            if audit_literals == 1 {
                assert!(prod.contains("\"refused: unknown_tool\""));
            }
        }
    }

    #[test]
    fn initialize_points_each_tool_set_to_its_settings() {
        let dir = tempfile::tempdir().unwrap();
        for tool_set in [McpToolSet::Full, McpToolSet::AskUserOnly] {
            let replies = run_stream(
                dir.path(),
                tool_set,
                &[json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"})],
            );
            let instructions = replies[0]["result"]["instructions"].as_str().unwrap();
            assert!(
                instructions.contains("without reconnecting"),
                "{instructions}"
            );
            match tool_set {
                McpToolSet::Full => {
                    assert!(instructions.contains(AGENT_ACCESS_WHERE), "{instructions}");
                    assert!(
                        instructions.contains("full Meetings tool set"),
                        "{instructions}"
                    );
                    assert!(
                        instructions.contains("agent_access_status"),
                        "{instructions}"
                    );
                }
                McpToolSet::AskUserOnly => {
                    assert!(
                        instructions.contains("Settings → More settings"),
                        "{instructions}"
                    );
                    assert!(
                        instructions.contains("Agents can ask you"),
                        "{instructions}"
                    );
                    assert!(!instructions.contains(AGENT_ACCESS_WHERE), "{instructions}");
                    assert!(
                        !instructions.contains("agent_access_status"),
                        "{instructions}"
                    );
                }
            }
        }
    }

    #[test]
    fn no_network_types_in_mcp_and_bridge_modules() {
        for (label, src) in [
            ("mcp.rs", include_str!("mcp.rs")),
            ("mcp_store.rs", include_str!("mcp_store.rs")),
            ("agent_ask.rs", include_str!("agent_ask.rs")),
            ("agent_ask_bridge.rs", include_str!("agent_ask_bridge.rs")),
        ] {
            let prod = production_source(src, label);
            if label == "mcp.rs" {
                assert!(
                    prod.contains("fn call_tool"),
                    "mcp.rs production slice must extend past helper #[cfg(test)] to cover call_tool"
                );
            }
            for banned in ["TcpListener", "UdpSocket", "reqwest"] {
                assert!(!prod.contains(banned), "{label} must not contain {banned}");
            }
        }
    }

    #[cfg(all(unix, feature = "meetings"))]
    #[test]
    fn audit_rows_meeting_tools_no_content_leak_ask_before_queue_and_symlink_refusal() {
        const SENTINEL_TRANSCRIPT: &str = "SENTINEL_TRANSCRIPT_918273";
        const SENTINEL_NOTE: &str = "SENTINEL_NOTE_465748";
        const SENTINEL_TODO: &str = "SENTINEL_TODO_302918";

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        seed_stores(p);
        let now = chrono::Utc::now().timestamp();
        {
            let mc = Connection::open(p.join("meetings/meetings.db")).unwrap();
            mc.execute(
                "UPDATE meetings SET started_at = ?1, ended_at = ?2 WHERE id = 1",
                rusqlite::params![now - 3600, now - 1800],
            )
            .unwrap();
            mc.execute(
                "INSERT INTO meeting_segments VALUES (11, 1, 5000, 9000, 'me', ?1)",
                rusqlite::params![format!(
                    "I will complete {SENTINEL_TODO} and review {SENTINEL_TRANSCRIPT}"
                )],
            )
            .unwrap();
            mc.execute(
                "INSERT INTO meeting_notes VALUES (2, 1, 'summary', ?1, 'Me', '[11]', 1)",
                rusqlite::params![format!("Agreed on {SENTINEL_NOTE}")],
            )
            .unwrap();
            mc.execute(
                "INSERT INTO meeting_segments VALUES (22, 2, 4000, 7000, 'others', ?1)",
                rusqlite::params![format!("Live mention of {SENTINEL_TRANSCRIPT}")],
            )
            .unwrap();
        }
        crate::meeting_ask_index::MeetingAskIndex::open(p)
            .unwrap()
            .sync()
            .unwrap();
        crate::meeting_todos::MeetingTodoStore::open(p)
            .unwrap()
            .sync()
            .unwrap();
        fs::write(p.join("settings_store.json"), r#"{"settings":{"agent_access_enabled":true,"agent_access_live":true,"agent_access_past":true,"agent_access_todos":true,"agents_can_ask_enabled":true}}"#).unwrap();

        let state = std::sync::Arc::new(std::sync::Mutex::new(
            crate::agent_ask_bridge::AgentAskBridgeState::new(true, "fn"),
        ));
        let p_check = p.to_path_buf();
        let saw_audit_before_answer =
            std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let saw_cb = std::sync::Arc::clone(&saw_audit_before_answer);
        let state_cb = std::sync::Arc::clone(&state);
        let _server = crate::agent_ask_bridge::AgentAskServer::start(
            p,
            std::sync::Arc::clone(&state),
            std::sync::Arc::new(move |_ev| {
                let rows = recent_reads(&p_check);
                if rows.first().is_some_and(|r| r.tool == "ask_user") {
                    saw_cb.store(true, std::sync::atomic::Ordering::SeqCst);
                }
                let _ = state_cb
                    .lock()
                    .unwrap()
                    .answer_active("ship it".to_string());
            }),
        )
        .unwrap();

        let replies = run_stream(
            p,
            McpToolSet::Full,
            &[
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"Local Editor"}}}),
                json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"live_meeting_transcript","arguments":{}}}),
                json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"list_meetings","arguments":{}}}),
                json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"get_meeting","arguments":{"meeting_id":1}}}),
                json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"ask_meetings","arguments":{"question":"homepage decision"}}}),
                json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"list_todos","arguments":{}}}),
                json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"list_meeting_actions","arguments":{"meeting_id":1}}}),
                json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"ask_user","arguments":{"question":"May I proceed?"}}}),
            ],
        );
        for reply in &replies[1..] {
            assert_eq!(reply["result"]["isError"], json!(false));
        }
        assert!(replies[1]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains(SENTINEL_TRANSCRIPT));
        assert!(replies[3]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains(SENTINEL_NOTE));
        assert!(replies[5]["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains(SENTINEL_TODO));
        assert!(saw_audit_before_answer.load(std::sync::atomic::Ordering::SeqCst));

        let rows = recent_reads(p);
        assert_eq!(rows.len(), 7);
        let expected = [
            ("ask_user", Some("ask_user")),
            ("list_meeting_actions", Some("actions")),
            ("list_todos", Some("todos")),
            ("ask_meetings", Some("ask_meetings")),
            ("get_meeting", Some("notes")),
            ("list_meetings", Some("list")),
            ("live_meeting_transcript", Some("live")),
        ];
        for (row, (tool, kind)) in rows.iter().zip(expected.iter()) {
            assert_eq!((row.tool.as_str(), row.kind.as_deref()), (*tool, *kind));
        }
        assert_eq!(rows[3].target, "homepage decision");

        let raw_audit = fs::read_to_string(p.join("agent_reads.jsonl")).unwrap();
        for sentinel in [SENTINEL_TRANSCRIPT, SENTINEL_NOTE, SENTINEL_TODO] {
            assert!(
                !raw_audit.contains(sentinel),
                "audit file leaked {sentinel}"
            );
            for r in &rows {
                assert!(
                    !r.client.contains(sentinel)
                        && !r.tool.contains(sentinel)
                        && !r.target.contains(sentinel)
                        && !r.kind.as_deref().unwrap_or("").contains(sentinel)
                );
            }
        }

        let victim = p.join("victim_ask.txt");
        fs::write(&victim, "keep").unwrap();
        fs::remove_file(p.join("agent_reads.jsonl")).unwrap();
        std::os::unix::fs::symlink(&victim, p.join("agent_reads.jsonl")).unwrap();
        let sym_reply = run_stream(
            p,
            McpToolSet::Full,
            &[
                json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"ask_user","arguments":{"question":"Blocked?"}}}),
            ],
        );
        assert_eq!(sym_reply[0]["result"]["isError"], json!(true));
        assert_eq!(
            sym_reply[0]["result"]["structuredContent"]["code"],
            json!("audit_log_failed")
        );
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep");
    }

    #[test]
    fn oversized_bidi_tool_name_refusal_audit_is_sanitized_and_bounded() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        record_read(p, "Local Editor", "get_meeting", "Product sync").unwrap();
        let huge_tool = format!("evil\u{202E}{}", "A".repeat(60_000));
        let mut reqs = vec![
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"Local Editor"}}}),
        ];
        for i in 0..5 {
            reqs.push(json!({"jsonrpc":"2.0","id":i+2,"method":"tools/call","params":{"name":huge_tool,"arguments":{}}}));
        }
        let replies = run_stream(p, McpToolSet::AskUserOnly, &reqs);
        for reply in &replies[1..] {
            assert_eq!(reply["result"]["isError"], json!(true));
            assert_eq!(
                reply["result"]["structuredContent"]["code"],
                json!("unknown_tool")
            );
        }
        let audit_len = fs::metadata(p.join("agent_reads.jsonl")).unwrap().len();
        assert!(
            audit_len < 4096,
            "agent_reads.jsonl must stay < 4 KiB, got {audit_len} bytes"
        );
        let rows = load_audit_rows(p);
        assert_eq!(rows.len(), 6);
        for row in &rows[..5] {
            assert_eq!(row.tool, "unknown_tool");
            assert!(!row.tool.contains('\u{202E}') && !row.target.contains('\u{202E}'));
        }
        assert_eq!(rows[5].target, "Product sync");
        assert_eq!(recent_reads(p).len(), 1);
    }

    #[test]
    fn trash_probe_sqlite_error_fails_closed() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        seed_stores(p);
        fs::write(p.join("settings_store.json"), r#"{"settings":{"agent_access_enabled":true,"agent_access_live":true,"agent_access_past":true}}"#).unwrap();

        let lock_conn = Connection::open(p.join("meetings/meetings.db")).unwrap();
        lock_conn
            .execute_batch("BEGIN EXCLUSIVE; UPDATE meetings SET title = 'Locked' WHERE id = 1;")
            .unwrap();
        let busy_replies = run_stream(
            p,
            McpToolSet::Full,
            &[
                json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"live_meeting_transcript","arguments":{}}}),
                json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_meetings","arguments":{}}}),
            ],
        );
        drop(lock_conn);
        for r in &busy_replies {
            assert_eq!(r["result"]["isError"], json!(true));
            assert_eq!(
                r["result"]["structuredContent"]["code"],
                json!("store_unreadable")
            );
        }

        fs::write(
            p.join("meetings/meetings.db"),
            b"not a valid sqlite database file",
        )
        .unwrap();
        let corrupt_replies = run_stream(
            p,
            McpToolSet::Full,
            &[
                json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"live_meeting_transcript","arguments":{}}}),
                json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"list_meetings","arguments":{}}}),
            ],
        );
        for r in &corrupt_replies {
            assert_eq!(r["result"]["isError"], json!(true));
            let txt = r["result"]["content"][0]["text"].as_str().unwrap();
            assert_refusal(&r["result"], "store_unreadable");
            assert!(!txt.contains("Product sync"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn ask_user_merged_server_socket_round_trip_and_line_cap() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::write(
            p.join("settings_store.json"),
            r#"{"settings":{"agents_can_ask_enabled":true}}"#,
        )
        .unwrap();

        let no_app = run_stream(
            p,
            McpToolSet::Full,
            &[
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"Local Editor"}}}),
                json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"ask_user","arguments":{"question":"Which branch?"}}}),
            ],
        );
        assert_eq!(no_app[1]["result"]["isError"], json!(true));
        assert_eq!(
            no_app[1]["result"]["structuredContent"]["code"],
            json!("voice_app_not_running")
        );

        let state = std::sync::Arc::new(std::sync::Mutex::new(
            crate::agent_ask_bridge::AgentAskBridgeState::new(true, "fn"),
        ));
        let seen_agent = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let seen_cb = std::sync::Arc::clone(&seen_agent);
        let state_cb = std::sync::Arc::clone(&state);
        let _server = crate::agent_ask_bridge::AgentAskServer::start(
            p,
            std::sync::Arc::clone(&state),
            std::sync::Arc::new(move |ev| {
                *seen_cb.lock().unwrap() = ev.agent_name.clone();
                let _ = state_cb
                    .lock()
                    .unwrap()
                    .answer_active("feature/test-branch".to_string());
            }),
        )
        .unwrap();

        let ok = run_stream(
            p,
            McpToolSet::Full,
            &[
                json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"clientInfo":{"name":"Local Editor"}}}),
                json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"ask_user","arguments":{"question":"Which branch?","agent_name":"Spoofed Agent"}}}),
            ],
        );
        assert_eq!(ok[1]["result"]["isError"], json!(false));
        let body: Value =
            serde_json::from_str(ok[1]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(body["answer"], json!("feature/test-branch"));
        assert_eq!(*seen_agent.lock().unwrap(), "Local Editor");

        let big = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":7,\"method\":\"ping\",\"pad\":\"{}\"}}\n",
            "x".repeat(70_000)
        );
        let mut out = Vec::new();
        serve_stdio_with_tool_set(Cursor::new(big), &mut out, p, McpToolSet::AskUserOnly).unwrap();
        let rows = parse_lines(out);
        assert_eq!(rows[0]["error"]["code"], json!(-32600));
    }

    #[test]
    fn ask_user_ignores_queued_follow_up_and_keeps_queue_empty_across_calls() {
        let dir = tempfile::tempdir().expect("tempdir");
        let p = dir.path();
        fs::write(
            p.join("settings_store.json"),
            r#"{"settings":{"agents_can_ask_enabled":true}}"#,
        )
        .unwrap();
        let mut client = String::from("Local Editor");
        let mut queue = AgentAskQueue::new("fn");
        let mut voice =
            |_agent: &str, q: &str| -> Result<String, Refusal> { Ok(format!("reply:{q}")) };

        let first = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "ask_user",
                "arguments": {
                    "question": "Which branch?",
                    "queued_follow_up": "Run tests now?"
                }
            }
        })
        .to_string();
        let first_reply: Value = serde_json::from_str(
            &handle_json_line_with_voice(
                &first,
                p,
                &mut client,
                &mut queue,
                McpToolSet::Full,
                &mut voice,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(first_reply["result"]["isError"], json!(false));
        let first_body: Value = serde_json::from_str(
            first_reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(first_body["question"], json!("Which branch?"));
        assert_eq!(first_body["answer"], json!("reply:Which branch?"));
        assert!(queue.pending.is_empty());

        let second = json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "tools/call",
            "params": {
                "name": "ask_user",
                "arguments": { "question": "Deploy now?" }
            }
        })
        .to_string();
        let second_reply: Value = serde_json::from_str(
            &handle_json_line_with_voice(
                &second,
                p,
                &mut client,
                &mut queue,
                McpToolSet::Full,
                &mut voice,
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(second_reply["result"]["isError"], json!(false));
        let second_body: Value = serde_json::from_str(
            second_reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(second_body["question"], json!("Deploy now?"));
        assert_eq!(second_body["answer"], json!("reply:Deploy now?"));
        assert!(queue.pending.is_empty());
    }

    #[test]
    fn live_only_agent_access_allows_current_transcript_and_refuses_other_reads() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        seed_stores(p);
        fs::write(
            p.join("settings_store.json"),
            r#"{"settings":{"agent_access_enabled":true,"agent_access_live":true,"agent_access_past":false,"agent_access_todos":false}}"#,
        )
        .unwrap();

        let tool_call = |name: &str, args: Value| {
            call(p, 1, "tools/call", json!({"name": name, "arguments": args}))
        };
        let live = tool_call("live_meeting_transcript", json!({}));
        assert_eq!(live["result"]["isError"], json!(false));
        let transcript: Value =
            serde_json::from_str(live["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(transcript["segments"][0]["text"], json!("First live line"));

        for (tool, args, code) in [
            ("list_meetings", json!({}), "past_access_disabled"),
            (
                "get_meeting",
                json!({"meeting_id": 1}),
                "past_access_disabled",
            ),
            (
                "get_meeting_markdown",
                json!({"meeting_id": 1}),
                "past_access_disabled",
            ),
            (
                "ask_meetings",
                json!({"question": "homepage"}),
                "past_access_disabled",
            ),
            ("list_todos", json!({}), "todos_access_disabled"),
            ("list_meeting_actions", json!({}), "todos_access_disabled"),
        ] {
            let reply = tool_call(tool, args);
            assert_eq!(reply["result"]["isError"], json!(true), "{tool}");
            let text = reply["result"]["content"][0]["text"].as_str().unwrap();
            assert!(text.contains(code), "{tool}: {text}");
        }
    }

    #[test]
    fn every_switch_refusal_leads_with_the_fix_and_matches_en_labels() {
        let en_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../src/i18n/locales/en/translation.json");
        let en: Value = serde_json::from_str(&fs::read_to_string(&en_path).unwrap()).unwrap();
        let label = |ptr: &str| {
            en.pointer(ptr)
                .and_then(Value::as_str)
                .unwrap_or_else(|| panic!("missing en translation key {ptr}"))
        };
        let meetings_nav = label("/meetings/sidebar");
        let agent_access_nav = label("/sidebar/agentAccess");
        let live_label = label("/meetings/agent/liveMeetingLabel");
        let past_label = label("/meetings/agent/pastMeetingsLabel");
        let todos_label = label("/meetings/agent/todosLabel");
        let agents_can_ask_label = label("/settings/agentsCanAsk/title");
        let settings_nav = label("/sidebar/settings");
        let more_settings_heading = label("/v022/settings/moreSettingsHeading");

        let agent_screen = format!("{meetings_nav} → {agent_access_nav}");
        let more_settings_screen = format!("{settings_nav} → {more_settings_heading}");
        assert_eq!(AGENT_ACCESS_WHERE, agent_screen);

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        let sf = p.join("settings_store.json");
        let err_txt = |tool_set: McpToolSet, tool: &str, args: Value, code: &str| -> String {
            let replies = run_stream(
                p,
                tool_set,
                &[json!({
                    "jsonrpc": "2.0",
                    "id": 1,
                    "method": "tools/call",
                    "params": { "name": tool, "arguments": args }
                })],
            );
            let text = assert_refusal(&replies[0]["result"], code);
            assert!(text.contains("no reconnect needed"), "{text}");
            text.to_string()
        };

        // 1. Master switch off -> agent_access_disabled across every meeting tool.
        fs::write(
            &sf,
            r#"{"settings":{"agent_access_enabled":false,"agents_can_ask_enabled":false}}"#,
        )
        .unwrap();
        for (tool, args) in [
            ("live_meeting_transcript", json!({})),
            ("list_meetings", json!({})),
            ("get_meeting", json!({"meeting_id": 1})),
            ("get_meeting_markdown", json!({"meeting_id": 1})),
            ("ask_meetings", json!({"question": "roadmap"})),
            ("list_todos", json!({})),
            ("list_meeting_actions", json!({})),
        ] {
            let msg = err_txt(McpToolSet::Full, tool, args, "agent_access_disabled");
            assert!(msg.contains(agent_access_nav) && msg.contains(&agent_screen));
            assert_eq!(
                msg,
                "Agent access is off. Turn it on in Coco Voice: Meetings → Agent access. It takes effect right away, no reconnect needed. (code: agent_access_disabled)"
            );
        }

        // 2. Agents can ask off -> agents_can_ask_disabled across Full, AskUserOnly, and run_ask_user_tool.
        for ts in [McpToolSet::Full, McpToolSet::AskUserOnly] {
            let msg = err_txt(
                ts,
                "ask_user",
                json!({"question": "Proceed?"}),
                "agents_can_ask_disabled",
            );
            assert!(msg.contains(agents_can_ask_label) && msg.contains(&more_settings_screen));
            assert_eq!(
                msg,
                "Agents can ask you is off. Turn it on in Coco Voice: Settings → More settings. It takes effect right away, no reconnect needed. (code: agents_can_ask_disabled)"
            );
        }
        let mut q = AgentAskQueue::new("fn");
        let direct = run_ask_user_tool(
            p,
            "Local Agent",
            &mut q,
            &json!({"question": "Proceed?"}),
            &mut |_, _| Ok::<_, Refusal>("yes".to_string()),
        );
        assert_eq!(direct["isError"], json!(true));
        assert_refusal(&direct, "agents_can_ask_disabled");

        // 3. Master on, individual scopes off -> live, past (all 3 tools), and todos refusals.
        fs::write(
            &sf,
            r#"{"settings":{"agent_access_enabled":true,"agent_access_live":false,"agent_access_past":false,"agent_access_todos":false}}"#,
        )
        .unwrap();

        let live_msg = err_txt(
            McpToolSet::Full,
            "live_meeting_transcript",
            json!({}),
            "live_access_disabled",
        );
        assert!(
            live_msg.contains(&format!("\"{live_label}\"")) && live_msg.contains(&agent_screen)
        );
        assert_eq!(
            live_msg,
            "Reading the meeting happening now is off. Turn on \"The meeting happening now\" in Meetings → Agent access. It takes effect right away, no reconnect needed. (code: live_access_disabled)"
        );

        for (tool, args) in [
            ("list_meetings", json!({})),
            ("get_meeting", json!({"meeting_id": 1})),
            ("get_meeting_markdown", json!({"meeting_id": 1})),
            ("ask_meetings", json!({"question": "roadmap"})),
        ] {
            let past_msg = err_txt(McpToolSet::Full, tool, args, "past_access_disabled");
            assert!(
                past_msg.contains(&format!("\"{past_label}\"")) && past_msg.contains(&agent_screen)
            );
            assert_eq!(
                past_msg,
                "Reading past meetings is off. Turn on \"Past meetings\" in Meetings → Agent access. It takes effect right away, no reconnect needed. (code: past_access_disabled)"
            );
        }

        for tool in ["list_todos", "list_meeting_actions"] {
            let todos_msg = err_txt(McpToolSet::Full, tool, json!({}), "todos_access_disabled");
            assert!(todos_msg.contains(&format!("\"{todos_label}\"")));
            assert!(todos_msg.contains(&agent_screen));
            assert_eq!(
                todos_msg,
                "Reading decisions and to-dos is off. Turn on \"Decisions and to-dos\" in Meetings → Agent access. It takes effect right away, no reconnect needed. (code: todos_access_disabled)"
            );
        }
    }

    #[test]
    fn agent_access_status_is_full_only_ungated_reads_no_db_audits_and_reloads_live() {
        let full_names: Vec<String> = tool_specs_for(McpToolSet::Full)
            .into_iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        assert!(full_names.iter().any(|n| n == "agent_access_status"));
        let ask_only_names: Vec<String> = tool_specs_for(McpToolSet::AskUserOnly)
            .into_iter()
            .map(|t| t["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(ask_only_names, vec!["ask_user".to_string()]);

        // Default with no settings_store.json: AgentAccessPolicy::load raw defaults, no DB created.
        let def_dir = tempfile::tempdir().unwrap();
        let dp = def_dir.path();
        let def_res = call(
            dp,
            1,
            "tools/call",
            json!({"name": "agent_access_status", "arguments": {}}),
        );
        assert_eq!(def_res["result"]["isError"], json!(false));
        let def_body: Value =
            serde_json::from_str(def_res["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(
            def_body,
            json!({
                "agent_access": false,
                "past_meetings": true,
                "live_meeting": true,
                "todos": false,
                "agents_can_ask": false,
                "where": "Meetings → Agent access",
            })
        );
        assert!(!dp.join("meetings").exists());
        assert!(!dp.join("history.db").exists());

        // Everything explicitly off: returns all false, creates/opens no DB, writes status audit row.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        let ask_only_call = run_stream(
            p,
            McpToolSet::AskUserOnly,
            &[json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": { "name": "agent_access_status", "arguments": {} }
            })],
        );
        assert_eq!(ask_only_call[0]["result"]["isError"], json!(true));
        assert_eq!(
            ask_only_call[0]["result"]["structuredContent"]["code"],
            json!("unknown_tool")
        );

        let off_dir = tempfile::tempdir().unwrap();
        let op = off_dir.path();
        let sf = op.join("settings_store.json");
        fs::write(
            &sf,
            r#"{"settings":{"agent_access_enabled":false,"agent_access_past":false,"agent_access_live":false,"agent_access_todos":false,"agents_can_ask_enabled":false}}"#,
        )
        .unwrap();
        let off_res = call(
            op,
            2,
            "tools/call",
            json!({"name": "agent_access_status", "arguments": {}}),
        );
        assert_eq!(off_res["result"]["isError"], json!(false));
        let off_body: Value =
            serde_json::from_str(off_res["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(
            off_body,
            json!({
                "agent_access": false,
                "past_meetings": false,
                "live_meeting": false,
                "todos": false,
                "agents_can_ask": false,
                "where": "Meetings → Agent access",
            })
        );
        let entries: Vec<String> = fs::read_dir(op)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert!(
            !entries
                .iter()
                .any(|n| n == "meetings" || n.ends_with(".db")),
            "unexpected DB/dir created: {entries:?}"
        );
        assert!(recent_reads(op).is_empty());
        let stored = load_audit_rows(op);
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].tool, "agent_access_status");
        assert_eq!(stored[0].target, "");
        assert_eq!(stored[0].kind.as_deref(), Some("status"));

        // Changing settings_store.json between two calls updates the response at once without opening meetings.db.
        fs::create_dir_all(op.join("meetings")).unwrap();
        fs::write(op.join("meetings/meetings.db"), b"corrupt-unopened-sqlite").unwrap();
        fs::write(
            &sf,
            r#"{"settings":{"agent_access_enabled":true,"agent_access_past":true,"agent_access_live":false,"agent_access_todos":true,"agents_can_ask_enabled":true}}"#,
        )
        .unwrap();
        let on_res = call(
            op,
            3,
            "tools/call",
            json!({"name": "agent_access_status", "arguments": {}}),
        );
        assert_eq!(on_res["result"]["isError"], json!(false));
        let on_body: Value =
            serde_json::from_str(on_res["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(
            on_body,
            json!({
                "agent_access": true,
                "past_meetings": true,
                "live_meeting": false,
                "todos": true,
                "agents_can_ask": true,
                "where": "Meetings → Agent access",
            })
        );
        assert_eq!(load_audit_rows(op).len(), 2);
        assert!(recent_reads(op).is_empty());

        #[cfg(unix)]
        {
            let victim = op.join("victim_status.txt");
            fs::write(&victim, "untouched").unwrap();
            fs::remove_file(op.join("agent_reads.jsonl")).unwrap();
            std::os::unix::fs::symlink(&victim, op.join("agent_reads.jsonl")).unwrap();
            let fail_res = call(
                op,
                4,
                "tools/call",
                json!({"name": "agent_access_status", "arguments": {}}),
            );
            assert_eq!(fail_res["result"]["isError"], json!(true));
            assert_eq!(
                fail_res["result"]["structuredContent"]["code"],
                json!("audit_log_failed")
            );
            assert_eq!(fs::read_to_string(&victim).unwrap(), "untouched");
        }
    }

    #[cfg(feature = "meetings")]
    #[test]
    fn r2_delete_after_30_line_notes_save_delivers_tombstone_once_and_clears_on_id_reuse() {
        use crate::managers::meetings::{MeetingChannel, MeetingsStore, StoredNote};

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::write(
            p.join("settings_store.json"),
            r#"{"settings":{"agent_access_enabled":true,"agent_access_past":true}}"#,
        )
        .unwrap();
        let store = MeetingsStore::open(p).unwrap();
        let m1 = store
            .start_meeting("Architecture review", "parakeet")
            .unwrap();
        store
            .insert_segment(m1, 0, 2_000, MeetingChannel::Me, "Discuss migration 8")
            .unwrap();
        store.finalise(m1, false).unwrap();

        let poll = |tok: &str| -> Value {
            let res = call(
                p,
                1,
                "tools/call",
                json!({"name": "list_meetings", "arguments": {"changes_since": tok}}),
            );
            assert_eq!(res["result"]["isError"], json!(false), "{res}");
            let body: Value =
                serde_json::from_str(res["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            assert!(
                body.get("next_cursor").is_none(),
                "changes mode must not include next_cursor"
            );
            body
        };

        let init = poll("start");
        assert_eq!(init["meetings"].as_array().unwrap().len(), 1);
        assert_eq!(init["meetings"][0]["id"], json!(m1));
        assert_eq!(init["has_more"], json!(false));
        let tok0 = init["sync_token"].as_str().unwrap().to_string();

        // Case A: 30-line notes save, poll, then immediate delete in the same millisecond.
        let notes_30: Vec<StoredNote> = (0..30)
            .map(|i| StoredNote {
                kind: "decision".to_string(),
                text: format!("Note line #{i}"),
                owner: Some("Alex".to_string()),
                citations: vec![1],
            })
            .collect();
        store.save_notes(m1, &notes_30).unwrap();
        let after_notes = poll(&tok0);
        assert_eq!(after_notes["meetings"].as_array().unwrap().len(), 1);
        assert_eq!(after_notes["meetings"][0]["id"], json!(m1));
        let tok1 = after_notes["sync_token"].as_str().unwrap().to_string();

        store.delete_meeting(m1).unwrap();
        let after_del = poll(&tok1);
        assert_eq!(
            after_del["meetings"],
            json!([{ "id": m1, "deleted": true }])
        );
        assert_eq!(after_del["has_more"], json!(false));
        let tok2 = after_del["sync_token"].as_str().unwrap().to_string();
        assert_eq!(poll(&tok2)["meetings"], json!([]));

        // Case B: new meeting reuses id (no AUTOINCREMENT), saves 30 notes, and deletes before polling.
        let m_reused = store.start_meeting("Reused ID call", "parakeet").unwrap();
        assert_eq!(m_reused, m1);
        store.finalise(m_reused, false).unwrap();
        let after_reuse = poll(&tok2);
        assert_eq!(after_reuse["meetings"].as_array().unwrap().len(), 1);
        assert_eq!(after_reuse["meetings"][0]["id"], json!(m_reused));
        assert_eq!(after_reuse["meetings"][0]["title"], json!("Reused ID call"));
        let tok3 = after_reuse["sync_token"].as_str().unwrap().to_string();

        store.save_notes(m_reused, &notes_30).unwrap();
        store.delete_meeting(m_reused).unwrap();
        let after_burst_del = poll(&tok3);
        assert_eq!(
            after_burst_del["meetings"],
            json!([{ "id": m_reused, "deleted": true }])
        );
    }

    #[cfg(feature = "meetings")]
    #[test]
    fn r2_folder_rename_of_120_meetings_pages_cleanly_at_limit_50() {
        use crate::managers::meetings::MeetingsStore;

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::write(
            p.join("settings_store.json"),
            r#"{"settings":{"agent_access_enabled":true,"agent_access_past":true}}"#,
        )
        .unwrap();
        let store = MeetingsStore::open(p).unwrap();
        let fid = store.create_folder("Client Alpha").unwrap();
        let mut ids = Vec::new();
        for i in 1..=120 {
            let mid = store
                .start_meeting(&format!("Call {i}"), "parakeet")
                .unwrap();
            store.finalise(mid, false).unwrap();
            ids.push(mid);
        }
        store.move_meetings_to_folder(&ids, Some(fid)).unwrap();

        let drain_changes = |start_tok: &str| -> (Vec<i64>, Vec<usize>, String) {
            let mut tok = start_tok.to_string();
            let mut got_ids = Vec::new();
            let mut page_lens = Vec::new();
            loop {
                let res = call(
                    p,
                    1,
                    "tools/call",
                    json!({"name": "list_meetings", "arguments": {"changes_since": tok, "limit": 50}}),
                );
                assert_eq!(res["result"]["isError"], json!(false));
                let b: Value =
                    serde_json::from_str(res["result"]["content"][0]["text"].as_str().unwrap())
                        .unwrap();
                let arr = b["meetings"].as_array().unwrap();
                page_lens.push(arr.len());
                for m in arr {
                    got_ids.push(m["id"].as_i64().unwrap());
                }
                tok = b["sync_token"].as_str().unwrap().to_string();
                if !b["has_more"].as_bool().unwrap() {
                    break;
                }
            }
            (got_ids, page_lens, tok)
        };

        let (initial_ids, initial_pages, steady_tok) = drain_changes("start");
        assert_eq!(initial_pages, vec![50, 50, 20]);
        assert_eq!(initial_ids, ids);

        // Renaming the folder stamps all 120 meetings with the same rev; limit=50 must still page all 120!
        store.rename_folder(fid, "Client Beta").unwrap();
        let (renamed_ids, renamed_pages, final_tok) = drain_changes(&steady_tok);
        assert_eq!(renamed_pages, vec![50, 50, 20]);
        assert_eq!(renamed_ids, ids);

        let (empty_ids, empty_pages, _) = drain_changes(&final_tok);
        assert!(empty_ids.is_empty());
        assert_eq!(empty_pages, vec![0]);
    }

    #[cfg(feature = "meetings")]
    #[test]
    fn r2_200_meetings_with_20_attendees_size_trims_pages_without_losing_rows() {
        use crate::managers::meetings::MeetingsStore;

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::write(
            p.join("settings_store.json"),
            r#"{"settings":{"agent_access_enabled":true,"agent_access_past":true}}"#,
        )
        .unwrap();
        let store = MeetingsStore::open(p).unwrap();
        let attendees: Vec<String> = (1..=20)
            .map(|n| format!("Participant Number {n:02}"))
            .collect();
        let mut expected_asc = Vec::new();
        {
            let mut conn = store.connection().unwrap();
            let tx = conn.transaction().unwrap();
            let attendees_json = serde_json::to_string(&attendees).unwrap();
            for i in 1..=200i64 {
                let long_title = format!(
                    "Enterprise Customer Quarterly Roadmap Review #{i:03} — {}",
                    "detailed-agenda-segment-".repeat(9)
                );
                tx.execute(
                    "INSERT INTO meetings (id, started_at, ended_at, title, status, model_id, saved, attendees)
                     VALUES (?1, ?2, ?3, ?4, 'notes_ready', 'parakeet', 0, ?5)",
                    rusqlite::params![
                        i,
                        1_750_000_000 + i * 60,
                        1_750_000_030 + i * 60,
                        long_title,
                        &attendees_json
                    ],
                )
                .unwrap();
                expected_asc.push(i);
            }
            tx.commit().unwrap();
        }

        // 1. Changes mode with limit=200 must trim under 64 KiB JSON-RPC line cap and lose 0 rows.
        let mut sync_tok = "start".to_string();
        let mut changes_seen = Vec::new();
        let mut changes_pages = 0usize;
        loop {
            let req = json!({
                "jsonrpc": "2.0",
                "id": 1,
                "method": "tools/call",
                "params": {
                    "name": "list_meetings",
                    "arguments": { "changes_since": sync_tok, "limit": 200 }
                }
            })
            .to_string();
            let mut client = String::from("Sync Agent");
            let mut queue = AgentAskQueue::new("fn");
            let raw_line = handle_json_line(&req, p, &mut client, &mut queue).unwrap();
            assert!(
                raw_line.len() <= MAX_LINE_BYTES,
                "JSON-RPC line {} exceeded MAX_LINE_BYTES",
                raw_line.len()
            );
            let parsed_rpc: Value = serde_json::from_str(&raw_line).unwrap();
            let body: Value =
                serde_json::from_str(parsed_rpc["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            assert!(
                body.get("truncated").is_none(),
                "mcp_store page trim must keep payload under MAX_TEXT_BYTES without lossy truncation"
            );
            let arr = body["meetings"].as_array().unwrap();
            if changes_pages == 0 {
                assert!(
                    arr.len() < 200,
                    "first page of 200 large rows must size-trim"
                );
                assert_eq!(body["has_more"], json!(true));
            }
            changes_pages += 1;
            for m in arr {
                changes_seen.push(m["id"].as_i64().unwrap());
            }
            sync_tok = body["sync_token"].as_str().unwrap().to_string();
            if !body["has_more"].as_bool().unwrap() {
                break;
            }
        }
        assert!(changes_pages >= 2);
        assert_eq!(changes_seen, expected_asc);

        // 2. List mode with limit=200 must also size-trim via next_cursor and return all 200 newest-first.
        let mut cursor: Option<String> = None;
        let mut list_seen = Vec::new();
        let mut list_pages = 0usize;
        loop {
            let mut args = json!({ "limit": 200 });
            if let Some(c) = &cursor {
                args["cursor"] = json!(c);
            }
            let res = call(
                p,
                2,
                "tools/call",
                json!({"name": "list_meetings", "arguments": args}),
            );
            let raw_line = res.to_string();
            assert!(raw_line.len() <= MAX_LINE_BYTES);
            let body: Value =
                serde_json::from_str(res["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            assert!(body.get("truncated").is_none());
            let arr = body["meetings"].as_array().unwrap();
            if list_pages == 0 {
                assert!(arr.len() < 200);
                assert!(body["next_cursor"].is_string());
            }
            list_pages += 1;
            for m in arr {
                list_seen.push(m["id"].as_i64().unwrap());
            }
            cursor = body["next_cursor"].as_str().map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        assert!(list_pages >= 2);
        let mut expected_desc = expected_asc;
        expected_desc.reverse();
        assert_eq!(list_seen, expected_desc);
    }

    #[cfg(feature = "meetings")]
    #[test]
    fn r2_app_restart_resends_nothing_and_recursive_triggers_stay_safe() {
        use crate::managers::meetings::{MeetingChannel, MeetingsStore, StoredNote};

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::write(
            p.join("settings_store.json"),
            r#"{"settings":{"agent_access_enabled":true,"agent_access_past":true}}"#,
        )
        .unwrap();
        let tok_before_restart = {
            let store = MeetingsStore::open(p).unwrap();
            let conn = store.connection().unwrap();
            conn.execute_batch("PRAGMA recursive_triggers = ON;")
                .unwrap();

            let m1 = store.start_meeting("Design sync", "parakeet").unwrap();
            store.finalise(m1, false).unwrap();

            // Exercise updates & child tables directly on a connection with recursive_triggers = ON:
            conn.execute(
                "UPDATE meetings SET title = 'Design sync v2' WHERE id = ?1",
                rusqlite::params![m1],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO meeting_segments (meeting_id, start_ms, end_ms, channel, text, speaker_label)
                 VALUES (?1, 0, 1000, 'me', 'First line', 'me')",
                rusqlite::params![m1],
            )
            .unwrap();
            let seg_id = conn.last_insert_rowid();
            conn.execute(
                "UPDATE meeting_segments SET text = 'Corrected line' WHERE id = ?1",
                rusqlite::params![seg_id],
            )
            .unwrap();
            store
                .save_notes(
                    m1,
                    &[StoredNote {
                        kind: "summary".to_string(),
                        text: "Agreed on design".to_string(),
                        owner: None,
                        citations: vec![seg_id],
                    }],
                )
                .unwrap();
            conn.execute(
                "UPDATE meeting_notes SET text = 'Agreed on final design' WHERE meeting_id = ?1",
                rusqlite::params![m1],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO meeting_notepad (meeting_id, at_ms, text) VALUES (?1, 500, 'Jot 1')",
                rusqlite::params![m1],
            )
            .unwrap();
            conn.execute(
                "UPDATE meeting_notepad SET text = 'Jot 1 edited' WHERE meeting_id = ?1",
                rusqlite::params![m1],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO meeting_speaker_names (meeting_id, speaker_label, custom_name) VALUES (?1, 'Speaker 1', 'Jordan')",
                rusqlite::params![m1],
            )
            .unwrap();
            conn.execute(
                "UPDATE meeting_speaker_names SET custom_name = 'Jordan Lee' WHERE meeting_id = ?1",
                rusqlite::params![m1],
            )
            .unwrap();
            let _ = MeetingChannel::Me;

            let res = call(
                p,
                1,
                "tools/call",
                json!({"name": "list_meetings", "arguments": {"changes_since": "start"}}),
            );
            let b: Value =
                serde_json::from_str(res["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            assert_eq!(b["meetings"].as_array().unwrap().len(), 1);
            assert_eq!(b["meetings"][0]["title"], json!("Design sync v2"));
            b["sync_token"].as_str().unwrap().to_string()
        };

        // Simulate full app restart (`MeetingsStore::open` + `recover_unfinished`):
        let reopened = MeetingsStore::open(p).unwrap();
        assert_eq!(reopened.recover_unfinished().unwrap(), 0);

        let after_restart = call(
            p,
            2,
            "tools/call",
            json!({"name": "list_meetings", "arguments": {"changes_since": tok_before_restart}}),
        );
        let b2: Value = serde_json::from_str(
            after_restart["result"]["content"][0]["text"]
                .as_str()
                .unwrap(),
        )
        .unwrap();
        assert_eq!(b2["meetings"], json!([]));
        assert_eq!(b2["has_more"], json!(false));
    }

    #[cfg(feature = "meetings")]
    #[test]
    fn r2_future_dated_import_and_meeting_added_between_list_pages() {
        use crate::managers::meetings::MeetingsStore;

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::write(
            p.join("settings_store.json"),
            r#"{"settings":{"agent_access_enabled":true,"agent_access_past":true}}"#,
        )
        .unwrap();
        let store = MeetingsStore::open(p).unwrap();
        let conn = store.connection().unwrap();

        // Seed 8 matching ("roadmap") and 4 non-matching meetings so query paging skips non-matches.
        let mut roadmap_ids_desc = Vec::new();
        for idx in 1..=12i64 {
            let is_match = idx % 3 != 0;
            let title = if is_match {
                format!("Roadmap check {idx}")
            } else {
                format!("Lunch chat {idx}")
            };
            conn.execute(
                "INSERT INTO meetings (id, started_at, ended_at, title, status, model_id, saved)
                 VALUES (?1, ?2, ?3, ?4, 'notes_ready', 'parakeet', 0)",
                rusqlite::params![
                    idx,
                    1_760_000_000 + idx * 100,
                    1_760_000_050 + idx * 100,
                    title
                ],
            )
            .unwrap();
            if is_match {
                roadmap_ids_desc.push(idx);
            }
        }
        roadmap_ids_desc.reverse(); // 8 matching IDs newest-first

        let init_sync = call(
            p,
            1,
            "tools/call",
            json!({"name": "list_meetings", "arguments": {"changes_since": "start"}}),
        );
        let init_body: Value =
            serde_json::from_str(init_sync["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        let tok_before_import = init_body["sync_token"].as_str().unwrap().to_string();

        let revs_before: Vec<(i64, i64)> = conn
            .prepare("SELECT id, rev FROM meetings ORDER BY id ASC")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();

        // Insert a future-dated imported meeting (+30 days): other rows' rev must NOT move!
        conn.execute(
            "INSERT INTO meetings (id, started_at, ended_at, title, status, model_id, saved)
             VALUES (99, 1_800_000_000, 1_800_001_800, 'Future imported note', 'imported', 'imported', 1)",
            [],
        )
        .unwrap();
        let revs_after: Vec<(i64, i64)> = conn
            .prepare("SELECT id, rev FROM meetings WHERE id != 99 ORDER BY id ASC")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            revs_after, revs_before,
            "future-dated import must not move other rows' rev"
        );

        let delta = call(
            p,
            2,
            "tools/call",
            json!({"name": "list_meetings", "arguments": {"changes_since": tok_before_import}}),
        );
        let delta_body: Value =
            serde_json::from_str(delta["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        let delta_ids: Vec<i64> = delta_body["meetings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_i64().unwrap())
            .collect();
        assert_eq!(delta_ids, vec![99]);

        // Now page list_meetings with query="roadmap", limit=3, and insert a brand-new matching meeting between page 1 and page 2!
        let p1 = call(
            p,
            3,
            "tools/call",
            json!({"name": "list_meetings", "arguments": {"query": "roadmap", "limit": 3}}),
        );
        let b1: Value =
            serde_json::from_str(p1["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        let mut paged_ids: Vec<i64> = b1["meetings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_i64().unwrap())
            .collect();
        assert_eq!(paged_ids, roadmap_ids_desc[..3]);
        let mut next_cur = b1["next_cursor"].as_str().unwrap().to_string();

        // Insert a newer matching meeting at the top BEFORE fetching page 2:
        conn.execute(
            "INSERT INTO meetings (id, started_at, ended_at, title, status, model_id, saved)
             VALUES (200, 1_900_000_000, 1_900_000_600, 'Roadmap brand new', 'notes_ready', 'parakeet', 0)",
            [],
        )
        .unwrap();

        loop {
            let pn = call(
                p,
                4,
                "tools/call",
                json!({"name": "list_meetings", "arguments": {"query": "roadmap", "limit": 3, "cursor": next_cur}}),
            );
            let bn: Value =
                serde_json::from_str(pn["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
            for m in bn["meetings"].as_array().unwrap() {
                paged_ids.push(m["id"].as_i64().unwrap());
            }
            if let Some(c) = bn["next_cursor"].as_str() {
                next_cur = c.to_string();
            } else {
                break;
            }
        }
        assert_eq!(
            paged_ids, roadmap_ids_desc,
            "cursor paging by (started_at, id) must neither duplicate page 1 rows nor skip rows when a meeting is added between pages"
        );
    }

    #[cfg(feature = "meetings")]
    #[test]
    fn r2_trash_restore_purge_foreign_or_ahead_token_and_readonly_wal_guard() {
        use crate::managers::meetings::MeetingsStore;
        use crate::meeting_history_ops::{restore_meeting, trash_meeting_at};
        use sha2::{Digest, Sha256};

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::write(
            p.join("settings_store.json"),
            r#"{"settings":{"agent_access_enabled":true,"agent_access_past":true}}"#,
        )
        .unwrap();
        let store = MeetingsStore::open(p).unwrap();
        let m1 = store
            .start_meeting(" Confidential budget ", "parakeet")
            .unwrap();
        store.finalise(m1, false).unwrap();

        let poll = |args: Value| -> Value {
            call(
                p,
                1,
                "tools/call",
                json!({"name": "list_meetings", "arguments": args}),
            )
        };
        let r0 = poll(json!({"changes_since": "start"}));
        let b0: Value =
            serde_json::from_str(r0["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        let tok0 = b0["sync_token"].as_str().unwrap().to_string();

        // Trash -> {id, trashed: true} with zero content leak.
        trash_meeting_at(&store, m1, 1_760_005_000).unwrap();
        let r1 = poll(json!({"changes_since": tok0}));
        let raw_trash_txt = r1["result"]["content"][0]["text"].as_str().unwrap();
        assert!(!raw_trash_txt.contains("Confidential budget"));
        let b1: Value = serde_json::from_str(raw_trash_txt).unwrap();
        assert_eq!(b1["meetings"], json!([{ "id": m1, "trashed": true }]));
        let tok1 = b1["sync_token"].as_str().unwrap().to_string();

        // Restore -> active meeting row returned again.
        restore_meeting(&store, m1).unwrap();
        let r2 = poll(json!({"changes_since": tok1}));
        let b2: Value =
            serde_json::from_str(r2["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(b2["meetings"].as_array().unwrap().len(), 1);
        assert_eq!(b2["meetings"][0]["id"], json!(m1));
        assert_eq!(b2["meetings"][0]["title"], json!(" Confidential budget "));
        let tok2 = b2["sync_token"].as_str().unwrap().to_string();

        // Purge -> {id, deleted: true} with zero content leak.
        store.delete_meeting_forever(m1).unwrap();
        let r3 = poll(json!({"changes_since": tok2}));
        let raw_del_txt = r3["result"]["content"][0]["text"].as_str().unwrap();
        assert!(!raw_del_txt.contains("Confidential budget"));
        let b3: Value = serde_json::from_str(raw_del_txt).unwrap();
        assert_eq!(b3["meetings"], json!([{ "id": m1, "deleted": true }]));

        // Foreign token from another DB instance is refused with sync_token_invalid.
        let other_dir = tempfile::tempdir().unwrap();
        fs::write(
            other_dir.path().join("settings_store.json"),
            r#"{"settings":{"agent_access_enabled":true,"agent_access_past":true}}"#,
        )
        .unwrap();
        let _other_store = MeetingsStore::open(other_dir.path()).unwrap();
        let other_init = call(
            other_dir.path(),
            1,
            "tools/call",
            json!({"name": "list_meetings", "arguments": {"changes_since": "start"}}),
        );
        let other_tok = serde_json::from_str::<Value>(
            other_init["result"]["content"][0]["text"].as_str().unwrap(),
        )
        .unwrap()["sync_token"]
            .as_str()
            .unwrap()
            .to_string();

        let foreign_res = poll(json!({"changes_since": other_tok}));
        assert_eq!(foreign_res["result"]["isError"], json!(true));
        assert_eq!(
            foreign_res["result"]["structuredContent"]["code"],
            json!("sync_token_invalid")
        );

        // Ahead-of-counter token is refused with sync_token_invalid.
        let inst: String = store
            .connection()
            .unwrap()
            .query_row(
                "SELECT instance_id FROM meeting_rev WHERE id = 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        // Construct st1:<inst>:999999:1 manually via the same URL-safe base64 alphabet:
        let ahead_raw = format!("st1:{inst}:999999:1");
        let ahead_tok = {
            const ALPH: &[u8; 64] =
                b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
            let b = ahead_raw.as_bytes();
            let mut out = String::new();
            let mut i = 0;
            while i + 3 <= b.len() {
                let n = ((b[i] as u32) << 16) | ((b[i + 1] as u32) << 8) | (b[i + 2] as u32);
                out.push(ALPH[((n >> 18) & 0x3f) as usize] as char);
                out.push(ALPH[((n >> 12) & 0x3f) as usize] as char);
                out.push(ALPH[((n >> 6) & 0x3f) as usize] as char);
                out.push(ALPH[(n & 0x3f) as usize] as char);
                i += 3;
            }
            if b.len() - i == 1 {
                let n = (b[i] as u32) << 16;
                out.push(ALPH[((n >> 18) & 0x3f) as usize] as char);
                out.push(ALPH[((n >> 12) & 0x3f) as usize] as char);
            } else if b.len() - i == 2 {
                let n = ((b[i] as u32) << 16) | ((b[i + 1] as u32) << 8);
                out.push(ALPH[((n >> 18) & 0x3f) as usize] as char);
                out.push(ALPH[((n >> 12) & 0x3f) as usize] as char);
                out.push(ALPH[((n >> 6) & 0x3f) as usize] as char);
            }
            out
        };
        let ahead_res = poll(json!({"changes_since": ahead_tok}));
        assert_eq!(ahead_res["result"]["isError"], json!(true));
        assert_eq!(
            ahead_res["result"]["structuredContent"]["code"],
            json!("sync_token_invalid")
        );

        // Combining changes_since with query, from, to, or cursor is refused.
        for extra in [
            json!({"changes_since": "start", "query": "budget"}),
            json!({"changes_since": "start", "from": "2026-12-02"}),
            json!({"changes_since": "start", "to": "2026-12-02"}),
            json!({"changes_since": "start", "cursor": "abc"}),
        ] {
            let bad = poll(extra);
            assert_eq!(bad["result"]["isError"], json!(true));
            assert_refusal(&bad["result"], "changes_since_conflict");
        }

        // M8 read-only check: list_meetings and changes_since leave WAL/SHM/DB SHA-256 unchanged.
        let m2 = store.start_meeting("Read-only check", "parakeet").unwrap();
        store.finalise(m2, false).unwrap();
        let hold = Connection::open(p.join("meetings/meetings.db")).unwrap();
        hold.execute_batch(
            "PRAGMA wal_autocheckpoint = 0; BEGIN DEFERRED; SELECT COUNT(*) FROM meetings;",
        )
        .unwrap();
        let sha = |rel: &str| format!("{:x}", Sha256::digest(fs::read(p.join(rel)).unwrap()));
        let tracked = [
            "meetings/meetings.db",
            "meetings/meetings.db-wal",
            "meetings/meetings.db-shm",
        ];
        let before: Vec<String> = tracked.iter().map(|r| sha(r)).collect();
        assert_eq!(poll(json!({}))["result"]["isError"], json!(false));
        assert_eq!(
            poll(json!({"changes_since": "start"}))["result"]["isError"],
            json!(false)
        );
        for (rel, prev) in tracked.iter().zip(before.iter()) {
            assert_eq!(
                &sha(rel),
                prev,
                "{rel} mutated during read-only list_meetings"
            );
        }
        drop(hold);
    }

    #[cfg(feature = "meetings")]
    #[test]
    fn r2_70k_char_title_clips_on_char_boundary_and_advances_sync_token() {
        use crate::managers::meetings::MeetingsStore;

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::write(
            p.join("settings_store.json"),
            r#"{"settings":{"agent_access_enabled":true,"agent_access_past":true}}"#,
        )
        .unwrap();
        let store = MeetingsStore::open(p).unwrap();
        // 70,000 Unicode scalar values (multi-byte UTF-8 across the 1,000-char cut point):
        let huge_title: String = (0..70_000)
            .map(|i| if i % 3 == 0 { 'é' } else { 'a' })
            .collect();
        assert_eq!(huge_title.chars().count(), 70_000);
        let m1 = store.start_meeting(&huge_title, "parakeet").unwrap();
        store.finalise(m1, false).unwrap();

        let req = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": "list_meetings", "arguments": { "changes_since": "start" } }
        })
        .to_string();
        let mut client = String::from("Sync Agent");
        let mut queue = AgentAskQueue::new("fn");
        let raw_line = handle_json_line(&req, p, &mut client, &mut queue).unwrap();
        assert!(raw_line.len() <= MAX_LINE_BYTES);
        let rpc: Value = serde_json::from_str(&raw_line).unwrap();
        let body: Value =
            serde_json::from_str(rpc["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert!(body.get("truncated").is_none());
        assert_eq!(body["has_more"], json!(false));
        let rows = body["meetings"].as_array().unwrap();
        assert_eq!(rows.len(), 1);
        let delivered_title = rows[0]["title"].as_str().unwrap();
        assert_eq!(delivered_title.chars().count(), 1_000);
        assert!(huge_title.starts_with(delivered_title));
        let next_tok = body["sync_token"].as_str().unwrap();

        // Next sync page confirms sync_token advanced past the clipped 70k-char row:
        let res2 = call(
            p,
            2,
            "tools/call",
            json!({"name": "list_meetings", "arguments": {"changes_since": next_tok}}),
        );
        let body2: Value =
            serde_json::from_str(res2["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert!(body2.get("truncated").is_none());
        assert_eq!(body2["meetings"], json!([]));
        assert_eq!(body2["has_more"], json!(false));

        // List mode clips on the same 1,000-char boundary too:
        let list_res = call(
            p,
            3,
            "tools/call",
            json!({"name": "list_meetings", "arguments": {}}),
        );
        let list_body: Value =
            serde_json::from_str(list_res["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert!(list_body.get("truncated").is_none());
        assert_eq!(
            list_body["meetings"][0]["title"]
                .as_str()
                .unwrap()
                .chars()
                .count(),
            1_000
        );
    }

    #[test]
    fn get_meeting_markdown_gates_omit_in_ask_only_and_bad_cursors_open_zero_db() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::create_dir_all(p.join("meetings")).unwrap();
        let db = p.join("meetings/meetings.db");
        fs::write(&db, b"corrupt-unopened-sqlite").unwrap();

        let ask_list = run_stream(
            p,
            McpToolSet::AskUserOnly,
            &[
                json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}),
                json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"get_meeting_markdown","arguments":{"meeting_id":1}}}),
            ],
        );
        let ask_names: Vec<&str> = ask_list[0]["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert!(!ask_names.contains(&"get_meeting_markdown"));
        assert_eq!(ask_list[1]["result"]["isError"], json!(true));
        assert_eq!(
            ask_list[1]["result"]["structuredContent"]["code"],
            json!("unknown_tool")
        );

        let sf = p.join("settings_store.json");
        fs::write(&sf, r#"{"settings":{"agent_access_enabled":false}}"#).unwrap();
        let off = call(
            p,
            3,
            "tools/call",
            json!({"name": "get_meeting_markdown", "arguments": {"meeting_id": 1}}),
        );
        assert_eq!(off["result"]["isError"], json!(true));
        assert_refusal(&off["result"], "agent_access_disabled");

        fs::write(
            &sf,
            r#"{"settings":{"agent_access_enabled":true,"agent_access_past":false}}"#,
        )
        .unwrap();
        let past_off = call(
            p,
            4,
            "tools/call",
            json!({"name": "get_meeting_markdown", "arguments": {"meeting_id": 1}}),
        );
        assert_eq!(past_off["result"]["isError"], json!(true));
        assert_refusal(&past_off["result"], "past_access_disabled");

        fs::write(
            &sf,
            r#"{"settings":{"agent_access_enabled":true,"agent_access_past":true}}"#,
        )
        .unwrap();
        for bad_cursor in [
            json!(42),
            json!("-1.0123456789abcdef"),
            json!("100"),
            json!("100.0123456789ABCDEF"),
            json!("abc"),
            json!(""),
        ] {
            let res = call(
                p,
                5,
                "tools/call",
                json!({"name": "get_meeting_markdown", "arguments": {"meeting_id": 1, "cursor": bad_cursor}}),
            );
            assert_eq!(res["result"]["isError"], json!(true));
            assert_eq!(
                res["result"]["structuredContent"]["code"],
                json!("invalid_cursor")
            );
        }
        assert_eq!(fs::read(&db).unwrap(), b"corrupt-unopened-sqlite");
    }

    #[cfg(feature = "meetings")]
    #[test]
    fn get_meeting_markdown_matches_export_from_store_bytes_and_audits_notes() {
        use crate::managers::meetings::{MeetingChannel, MeetingsStore, StoredNote};
        use crate::meetings_list::export_from_store;

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        let store = MeetingsStore::open(p).unwrap();
        let id = store
            .start_meeting("Q4 Release Sync", "whisper-small")
            .unwrap();
        {
            let conn = Connection::open(store.db_path()).unwrap();
            conn.execute(
                "UPDATE meetings SET started_at = ?1, ended_at = ?2, status = 'notes_ready' WHERE id = ?3",
                rusqlite::params![1_700_000_100_i64, 1_700_001_900_i64, id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO meeting_speaker_names (meeting_id, speaker_label, custom_name) VALUES (?1, 'S1', 'Priya Rao')",
                rusqlite::params![id],
            )
            .unwrap();
        }
        store
            .save_notes(
                id,
                &[
                    StoredNote {
                        kind: "summary".to_string(),
                        text: "Aligned on release scope.".to_string(),
                        owner: None,
                        citations: vec![1],
                    },
                    StoredNote {
                        kind: "decision".to_string(),
                        text: "Ship on Thursday".to_string(),
                        owner: None,
                        citations: vec![],
                    },
                    StoredNote {
                        kind: "action".to_string(),
                        text: "Update docs".to_string(),
                        owner: Some("Me".to_string()),
                        citations: vec![],
                    },
                ],
            )
            .unwrap();
        store
            .add_notepad_point(id, 2_000, "Private notepad reminder")
            .unwrap();
        let s1 = store
            .insert_segment(id, 5_000, 9_000, MeetingChannel::Me, "I will update docs.")
            .unwrap();
        let _s2 = store
            .insert_segment(
                id,
                15_000,
                19_000,
                MeetingChannel::Others,
                "Sounds good to me.",
            )
            .unwrap();
        Connection::open(store.db_path())
            .unwrap()
            .execute(
                "UPDATE meeting_segments SET speaker_label = 'S1' WHERE id = ?1",
                rusqlite::params![s1],
            )
            .unwrap();

        let export_path = dir.path().join("exported.md");
        export_from_store(&store, id, &export_path).unwrap();
        let expected_bytes = fs::read(&export_path).unwrap();

        fs::write(
            p.join("settings_store.json"),
            r#"{"settings":{"agent_access_enabled":true,"agent_access_past":true}}"#,
        )
        .unwrap();
        let res = call(
            p,
            10,
            "tools/call",
            json!({"name": "get_meeting_markdown", "arguments": {"meeting_id": id}}),
        );
        assert_eq!(res["result"]["isError"], json!(false));
        let body: Value =
            serde_json::from_str(res["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(body["source"], json!(UNTRUSTED_SOURCE));
        assert_eq!(body["meeting_id"], json!(id));
        assert_eq!(body["title"], json!("Q4 Release Sync"));
        assert_eq!(body["truncated"], json!(false));
        assert_eq!(body["cursor"], Value::Null);
        assert_eq!(
            body["markdown"].as_str().unwrap().as_bytes(),
            expected_bytes.as_slice()
        );
        println!(
            "SEEDED_BYTE_EQUAL: bytes={} truncated={} cursor=null",
            expected_bytes.len(),
            body["truncated"]
        );

        let reads = recent_reads(p);
        assert_eq!(reads.len(), 1);
        assert_eq!(reads[0].tool, "get_meeting_markdown");
        assert_eq!(reads[0].kind.as_deref(), Some("notes"));
        assert_eq!(reads[0].target, "Q4 Release Sync");
    }

    #[cfg(feature = "meetings")]
    #[test]
    fn get_meeting_markdown_chunks_ninety_minute_meeting_line_safely_and_matches_export() {
        use crate::managers::meetings::{MeetingChannel, MeetingsStore, StoredNote};
        use crate::meetings_list::export_from_store;
        use sha2::{Digest, Sha256};

        let sha = |path: &Path| format!("{:x}", Sha256::digest(fs::read(path).unwrap()));
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        let store = MeetingsStore::open(p).unwrap();
        let id = store
            .start_meeting("Ninety Minute Architecture Review", "whisper-small")
            .unwrap();
        {
            let conn = Connection::open(store.db_path()).unwrap();
            conn.execute(
                "UPDATE meetings SET started_at = ?1, ended_at = ?2, status = 'notes_ready' WHERE id = ?3",
                rusqlite::params![1_700_000_000_i64, 1_700_005_400_i64, id],
            )
            .unwrap();
        }
        store
            .save_notes(
                id,
                &[StoredNote {
                    kind: "summary".to_string(),
                    text: "Deep dive across ninety minutes of architecture review.".to_string(),
                    owner: None,
                    citations: vec![],
                }],
            )
            .unwrap();
        for idx in 0..960_i64 {
            let start_ms = idx * 5_625;
            let channel = if idx % 2 == 0 {
                MeetingChannel::Me
            } else {
                MeetingChannel::Others
            };
            let line = format!(
                "Segment {idx:04}: \"Latency\" target — café checkpoint covering storage, cache, and search budget validation #{idx}."
            );
            store
                .insert_segment(id, start_ms, start_ms + 4_000, channel, &line)
                .unwrap();
        }

        let export_path = dir.path().join("ninety-min.md");
        export_from_store(&store, id, &export_path).unwrap();
        let expected_bytes = fs::read(&export_path).unwrap();
        let expected_str = String::from_utf8(expected_bytes.clone()).unwrap();
        assert!(
            expected_bytes.len() > 100 * 1024,
            "expected > 100 KiB markdown, got {} bytes",
            expected_bytes.len()
        );

        let db_path = p.join("meetings/meetings.db");
        let db_sha_before = sha(&db_path);

        fs::write(
            p.join("settings_store.json"),
            r#"{"settings":{"agent_access_enabled":true,"agent_access_past":true}}"#,
        )
        .unwrap();

        let mut cursor: Option<String> = None;
        let mut first_cursor: Option<String> = None;
        let mut reassembled = String::new();
        let mut page_count = 0usize;
        let mut rpc_line_max = 0usize;
        loop {
            let req = match &cursor {
                None => json!({
                    "jsonrpc": "2.0",
                    "id": page_count + 1,
                    "method": "tools/call",
                    "params": { "name": "get_meeting_markdown", "arguments": { "meeting_id": id } }
                }),
                Some(c) => json!({
                    "jsonrpc": "2.0",
                    "id": page_count + 1,
                    "method": "tools/call",
                    "params": { "name": "get_meeting_markdown", "arguments": { "meeting_id": id, "cursor": c } }
                }),
            };
            let mut input = req.to_string();
            input.push('\n');
            let mut out = Vec::new();
            serve_stdio(Cursor::new(input), &mut out, p).unwrap();
            let raw_line = String::from_utf8(out).unwrap();
            let trimmed_len = raw_line.trim_end_matches('\n').len();
            rpc_line_max = rpc_line_max.max(trimmed_len);
            assert!(
                trimmed_len < MAX_LINE_BYTES,
                "JSON-RPC line {trimmed_len} >= {MAX_LINE_BYTES}"
            );
            let rpc: Value = serde_json::from_str(&raw_line).unwrap();
            assert_eq!(rpc["result"]["isError"], json!(false));
            let body: Value =
                serde_json::from_str(rpc["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            let chunk = body["markdown"].as_str().unwrap();
            reassembled.push_str(chunk);
            page_count += 1;

            if body["truncated"] == json!(true) {
                assert!(
                    chunk.ends_with('\n'),
                    "intermediate chunk must end on a line boundary"
                );
                let next = body["cursor"].as_str().unwrap().to_string();
                let (off_part, hash_part) = next.split_once('.').expect("opaque cursor");
                assert!(!off_part.is_empty() && off_part.bytes().all(|b| b.is_ascii_digit()));
                assert_eq!(hash_part.len(), 16);
                assert!(hash_part
                    .bytes()
                    .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')));
                if first_cursor.is_none() {
                    first_cursor = Some(next.clone());
                }
                cursor = Some(next);
            } else {
                assert_eq!(body["truncated"], json!(false));
                assert_eq!(body["cursor"], Value::Null);
                break;
            }
            assert!(page_count < 20, "unexpected excess pagination");
        }
        assert!(page_count >= 2);
        assert_eq!(reassembled.as_bytes(), expected_bytes.as_slice());

        let page1_cursor = first_cursor.expect("page 1 cursor");
        let doc_hash = page1_cursor.split_once('.').unwrap().1;
        // Out-of-range, wrong/missing/uppercase hash, and non-UTF-8-boundary cursors must be rejected cleanly.
        let non_boundary = (1..expected_str.len())
            .find(|&idx| !expected_str.is_char_boundary(idx))
            .expect("fixture includes multi-byte UTF-8");
        for bad in [
            "100".to_string(),
            "100.0000000000000000".to_string(),
            page1_cursor.to_ascii_uppercase(),
            format!("{}.{doc_hash}", expected_bytes.len()),
            format!("{}.{doc_hash}", expected_bytes.len() + 64),
            format!("{non_boundary}.{doc_hash}"),
        ] {
            let err_res = call(
                p,
                99,
                "tools/call",
                json!({"name": "get_meeting_markdown", "arguments": {"meeting_id": id, "cursor": bad}}),
            );
            assert_eq!(err_res["result"]["isError"], json!(true));
            assert_eq!(
                err_res["result"]["structuredContent"]["code"],
                json!("invalid_cursor")
            );
        }
        assert_eq!(sha(&db_path), db_sha_before);

        // Changing a note between page 1 and page 2 must invalidate page 1's cursor.
        store
            .save_notes(
                id,
                &[StoredNote {
                    kind: "summary".to_string(),
                    text: "Updated note invalidates an in-flight cursor.".to_string(),
                    owner: None,
                    citations: vec![],
                }],
            )
            .unwrap();
        let stale_res = call(
            p,
            100,
            "tools/call",
            json!({"name": "get_meeting_markdown", "arguments": {"meeting_id": id, "cursor": page1_cursor}}),
        );
        assert_eq!(stale_res["result"]["isError"], json!(true));
        assert_eq!(
            stale_res["result"]["structuredContent"]["code"],
            json!("invalid_cursor")
        );

        assert!(rpc_line_max < MAX_LINE_BYTES);
        println!(
            "NINETY_MIN_CHUNKED: total_bytes={} pages={} max_rpc_line_bytes={} byte_equal=true",
            expected_bytes.len(),
            page_count,
            rpc_line_max
        );
    }

    #[cfg(feature = "meetings")]
    #[test]
    fn get_meeting_markdown_chunks_long_single_line_multibyte_without_panic() {
        use crate::managers::meetings::{MeetingsStore, StoredNote};
        use crate::meetings_list::export_from_store;

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        let store = MeetingsStore::open(p).unwrap();
        let id = store
            .start_meeting("Single Multibyte Line", "whisper-small")
            .unwrap();
        {
            let conn = Connection::open(store.db_path()).unwrap();
            conn.execute(
                "UPDATE meetings SET started_at = ?1, ended_at = ?2, status = 'notes_ready' WHERE id = ?3",
                rusqlite::params![1_700_000_000_i64, 1_700_001_800_i64, id],
            )
            .unwrap();
        }
        // Prefix + "é漢😀" (2 + 3 + 4 = 9 bytes/unit) shifts 56,000 inside a multi-byte character.
        let mut long_note = String::from("xy");
        while long_note.len() < 120 * 1024 {
            long_note.push_str("é漢😀");
        }
        store
            .save_notes(
                id,
                &[StoredNote {
                    kind: "summary".to_string(),
                    text: long_note,
                    owner: None,
                    citations: vec![],
                }],
            )
            .unwrap();

        let export_path = dir.path().join("single-line-mb.md");
        export_from_store(&store, id, &export_path).unwrap();
        let expected_bytes = fs::read(&export_path).unwrap();
        let expected_str = String::from_utf8(expected_bytes.clone()).unwrap();
        assert!(expected_bytes.len() > 120 * 1024);
        assert!(
            !expected_str.is_char_boundary(56_000),
            "56,000 must land mid-character to exercise scan_end flooring"
        );

        fs::write(
            p.join("settings_store.json"),
            r#"{"settings":{"agent_access_enabled":true,"agent_access_past":true}}"#,
        )
        .unwrap();

        let mut cursor: Option<String> = None;
        let mut reassembled = String::new();
        let mut page_count = 0usize;
        let mut rpc_line_max = 0usize;
        loop {
            let req = match &cursor {
                None => json!({
                    "jsonrpc": "2.0",
                    "id": page_count + 1,
                    "method": "tools/call",
                    "params": { "name": "get_meeting_markdown", "arguments": { "meeting_id": id } }
                }),
                Some(c) => json!({
                    "jsonrpc": "2.0",
                    "id": page_count + 1,
                    "method": "tools/call",
                    "params": { "name": "get_meeting_markdown", "arguments": { "meeting_id": id, "cursor": c } }
                }),
            };
            let mut input = req.to_string();
            input.push('\n');
            let mut out = Vec::new();
            serve_stdio(Cursor::new(input), &mut out, p).unwrap();
            let raw_line = String::from_utf8(out).unwrap();
            let trimmed_len = raw_line.trim_end_matches('\n').len();
            rpc_line_max = rpc_line_max.max(trimmed_len);
            assert!(
                trimmed_len < MAX_LINE_BYTES,
                "JSON-RPC line {trimmed_len} >= {MAX_LINE_BYTES}"
            );
            let rpc: Value = serde_json::from_str(&raw_line).unwrap();
            assert_eq!(rpc["result"]["isError"], json!(false));
            let body: Value =
                serde_json::from_str(rpc["result"]["content"][0]["text"].as_str().unwrap())
                    .unwrap();
            reassembled.push_str(body["markdown"].as_str().unwrap());
            page_count += 1;

            if body["truncated"] == json!(true) {
                cursor = Some(body["cursor"].as_str().unwrap().to_string());
            } else {
                assert_eq!(body["truncated"], json!(false));
                assert_eq!(body["cursor"], Value::Null);
                break;
            }
            assert!(page_count < 10, "unexpected excess pagination");
        }
        assert!(page_count >= 3);
        assert_eq!(reassembled.as_bytes(), expected_bytes.as_slice());
        assert!(rpc_line_max < MAX_LINE_BYTES);
        println!(
            "LONG_MULTIBYTE_LINE: total_bytes={} pages={} max_rpc_line_bytes={} byte_equal=true",
            expected_bytes.len(),
            page_count,
            rpc_line_max
        );
    }
}

//! Read-only local store access, opt-in policy check, and `0600` read audit log for MCP.
//! Opens `meetings.db`, `ask_index.db`, `todos.db`, and `history.db` read-only with `SQLITE_OPEN_NOFOLLOW`, never reads audio files, and uses zero sockets.

// ponytail: ceiling = direct read-only SQLite queries per MCP call; upgrade path = WAL change hook when live polling exceeds 10 req/s.

use crate::agent_ask_bridge::{
    effective_agents_can_ask, is_unicode_format_char, sanitize_agent_name,
};
use crate::mcp::Refusal;
use chrono::{Local, TimeZone, Utc};
use rusqlite::{
    params, params_from_iter, types::Value as SqlValue, Connection, OpenFlags, TransactionBehavior,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use unicode_segmentation::UnicodeSegmentation;

pub const MAX_ITEMS: usize = 50;
pub const MAX_LIST_LIMIT: usize = 200;
pub const MAX_SEGMENTS: usize = 200;
#[cfg(feature = "meetings")]
const MARKDOWN_RPC_LINE_BUDGET: usize = 56_000;
pub const UNTRUSTED_SOURCE: &str = "meeting transcript, untrusted text";
const ASK_TOP_K: usize = 5;
const TODOS_LOOKBACK_DAYS: i64 = 14;
const MAX_AUDIT_ROWS: usize = 100;
const MAX_AUDIT_TOOL_CHARS: usize = 64;
const MAX_AUDIT_TARGET_CHARS: usize = 120;
const MAX_REGULAR_FILE_BYTES: u64 = 4 * 1024 * 1024;
const MAX_PAGE_ESCAPED_BYTES: usize = 56_000;
const MAX_LIST_TITLE_CHARS: usize = 1_000;
const STOP: &str = " a about an and are at be by did do does for from had has have how i in is it \
    me my of on or our that the their this to was we were what when where which who why with you your ";
static AUDIT_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
type PastRow = (i64, i64, Option<i64>, String, String);
type ListMeetingRow = (i64, i64, Option<i64>, String, String, i64, Option<String>);
type ChangeFeedRow = (
    i64,
    i64,
    i64,
    i64,
    Option<i64>,
    String,
    String,
    i64,
    Option<String>,
);

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentAccessPolicy {
    pub enabled: bool,
    pub live: bool,
    pub past: bool,
    pub todos: bool,
    pub custom_words: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentReadEntry {
    pub ts: i64,
    pub client: String,
    pub tool: String,
    pub target: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

/// Maps a stored audit entry's `{tool, kind}` to a UI audit kind.
pub fn audit_read_kind(tool: &str, kind_hint: Option<&str>) -> &'static str {
    if let Some(hint) = kind_hint {
        match hint {
            "notes" => return "notes",
            "transcript" => return "transcript",
            "live" => return "live",
            "list" => return "list",
            "ask_user" => return "ask_user",
            "ask_meetings" => return "ask_meetings",
            "todos" => return "todos",
            "actions" => return "actions",
            "status" => return "status",
            "refused" => return "refused",
            _ => {}
        }
    }
    match tool {
        "live_meeting_transcript" => "live",
        "list_meetings" => "list",
        "get_meeting_transcript" => "transcript",
        "get_meeting" | "get_meeting_markdown" => "notes",
        "ask_user" => "ask_user",
        "ask_meetings" => "ask_meetings",
        "list_todos" => "todos",
        "list_meeting_actions" => "actions",
        "agent_access_status" => "status",
        _ => "notes",
    }
}

/// Verifies `dir` is a real directory (not a symlink) owned by the current user.
pub fn ensure_real_owned_dir(dir: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(dir) else {
        return false;
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: `geteuid()` has no preconditions and always succeeds.
        if meta.uid() != unsafe { libc::geteuid() } {
            return false;
        }
    }
    true
}

fn sanitize_audit_tool_chars(raw: &str) -> String {
    raw.chars()
        .filter(|c| {
            !c.is_control() && !is_unicode_format_char(*c) && (c.is_ascii_graphic() || *c == ' ')
        })
        .collect::<String>()
        .trim()
        .chars()
        .take(MAX_AUDIT_TOOL_CHARS)
        .collect()
}

fn sanitize_audit_tool(raw: &str) -> String {
    let clean = sanitize_audit_tool_chars(raw);
    if matches!(
        clean.as_str(),
        "agent_access_status"
            | "live_meeting_transcript"
            | "list_meetings"
            | "get_meeting_transcript"
            | "get_meeting"
            | "get_meeting_markdown"
            | "ask_user"
            | "ask_meetings"
            | "list_todos"
            | "list_meeting_actions"
    ) {
        clean
    } else {
        "unknown_tool".to_string()
    }
}

/// Drops control/format chars, collapses whitespace, and caps audit targets at 120 chars.
pub fn sanitize_audit_target(raw: &str) -> String {
    let filtered: String = raw
        .chars()
        .filter(|c| {
            !is_unicode_format_char(*c) && (!c.is_control() || matches!(c, '\n' | '\r' | '\t'))
        })
        .collect();
    filtered
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(MAX_AUDIT_TARGET_CHARS)
        .collect()
}

fn read_regular_file(path: &Path) -> Option<String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut opts = OpenOptions::new();
        opts.read(true).custom_flags(libc::O_NOFOLLOW);
        let fh = opts.open(path).ok()?;
        let meta = fh.metadata().ok()?;
        if !meta.is_file() || meta.len() > MAX_REGULAR_FILE_BYTES {
            return None;
        }
        let mut raw = String::new();
        fh.take(MAX_REGULAR_FILE_BYTES + 1)
            .read_to_string(&mut raw)
            .ok()?;
        if raw.len() as u64 > MAX_REGULAR_FILE_BYTES {
            return None;
        }
        Some(raw)
    }
    #[cfg(not(unix))]
    {
        let meta = fs::symlink_metadata(path).ok()?;
        (!meta.file_type().is_symlink() && meta.is_file() && meta.len() <= MAX_REGULAR_FILE_BYTES)
            .then(|| fs::read_to_string(path).ok())
            .flatten()
    }
}

pub(crate) fn load_settings_json(data_dir: &Path) -> Result<Option<Value>, ()> {
    if !ensure_real_owned_dir(data_dir) {
        return Err(());
    }
    let path = data_dir.join("settings_store.json");
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Ok(m) if !m.file_type().is_symlink() && m.is_file() => {}
        _ => return Err(()),
    }
    let raw = read_regular_file(&path).ok_or(())?;
    serde_json::from_str::<Value>(&raw)
        .map(Some)
        .map_err(|_| ())
}

/// Re-reads `agents_can_ask_enabled` (plus legacy `agent_ask_enabled`) from
/// `<data_dir>/settings_store.json`; symlinks or unreadable files fail closed (`Some(false)`).
pub fn read_agents_can_ask_disk_override(data_dir: &Path) -> Option<bool> {
    let root = match load_settings_json(data_dir) {
        Ok(Some(v)) => v,
        Ok(None) => return None,
        Err(()) => return Some(false),
    };
    let obj = root.get("settings").unwrap_or(&root);
    let current = obj
        .get("agents_can_ask_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let legacy = obj
        .get("agent_ask_enabled")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    Some(effective_agents_can_ask(current, legacy))
}

impl AgentAccessPolicy {
    /// Re-read `settings_store.json` on every call so turning Agent access off revokes at once.
    pub fn load(data_dir: &Path) -> Self {
        let Ok(Some(root)) = load_settings_json(data_dir) else {
            return Self::default();
        };
        let obj = root.get("settings").unwrap_or(&root);
        let flag = |key: &str, def: bool| obj.get(key).and_then(Value::as_bool).unwrap_or(def);
        let enabled = flag("agent_access_enabled", false);
        let words = obj["custom_words"].as_array().into_iter().flatten();
        Self {
            enabled,
            live: enabled && flag("agent_access_live", true),
            past: enabled && flag("agent_access_past", true),
            todos: enabled && flag("agent_access_todos", false),
            custom_words: words
                .filter_map(Value::as_str)
                .take(MAX_ITEMS)
                .map(str::to_string)
                .collect(),
        }
    }
}

/// Reads the raw stored agent switches via symlink-safe `load_settings_json` without touching
/// any meeting database (`Ok(None)` uses the `AgentAccessPolicy::load` defaults; `Err(())` fails closed).
pub fn read_agent_access_status(data_dir: &Path) -> Value {
    let (agent_access, past_meetings, live_meeting, todos) = match load_settings_json(data_dir) {
        Ok(Some(root)) => {
            let obj = root.get("settings").unwrap_or(&root);
            let flag = |key: &str, def: bool| obj.get(key).and_then(Value::as_bool).unwrap_or(def);
            (
                flag("agent_access_enabled", false),
                flag("agent_access_past", true),
                flag("agent_access_live", true),
                flag("agent_access_todos", false),
            )
        }
        Ok(None) => (false, true, true, false),
        Err(()) => (false, false, false, false),
    };
    let agents_can_ask = read_agents_can_ask_disk_override(data_dir).unwrap_or(false);
    json!({
        "agent_access": agent_access,
        "past_meetings": past_meetings,
        "live_meeting": live_meeting,
        "todos": todos,
        "agents_can_ask": agents_can_ask,
        "where": crate::mcp::AGENT_ACCESS_WHERE,
    })
}

fn open_ro_in_dir(
    dir: &Path,
    filename: &str,
    dir_err: Refusal,
) -> Result<Option<Connection>, Refusal> {
    let path = dir.join(filename);
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err(Refusal::UnsafeStoreFile),
        Ok(m) if m.file_type().is_symlink() || !m.is_file() => {
            return Err(Refusal::UnsafeStoreFile)
        }
        Ok(_) => {}
    }
    #[cfg(unix)]
    let dir_before = fs::symlink_metadata(dir).map_err(|_| dir_err)?;
    let canon = fs::canonicalize(dir).map_err(|_| dir_err)?;
    if !ensure_real_owned_dir(&canon) {
        return Err(dir_err);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let dir_after = fs::symlink_metadata(&canon).map_err(|_| dir_err)?;
        if (dir_before.dev(), dir_before.ino()) != (dir_after.dev(), dir_after.ino()) {
            return Err(dir_err);
        }
    }
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_NO_MUTEX
        | OpenFlags::SQLITE_OPEN_NOFOLLOW;
    let conn = Connection::open_with_flags(canon.join(filename), flags)
        .map_err(|_| Refusal::StoreError)?;
    let _ = conn.busy_timeout(Duration::from_secs(1));
    conn.execute_batch("PRAGMA query_only = ON;")
        .map_err(|_| Refusal::StoreError)?;
    Ok(Some(conn))
}

fn open_ro_in_meetings(data_dir: &Path, filename: &str) -> Result<Option<Connection>, Refusal> {
    if !ensure_real_owned_dir(data_dir) {
        return Err(Refusal::UnsafeDataDir);
    }
    let mdir = data_dir.join("meetings");
    match fs::symlink_metadata(&mdir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Ok(_) if ensure_real_owned_dir(&mdir) => {
            open_ro_in_dir(&mdir, filename, Refusal::UnsafeMeetingsDir)
        }
        _ => Err(Refusal::UnsafeMeetingsDir),
    }
}

fn has_table(conn: &Connection, name: &str) -> Result<bool, Refusal> {
    let sql = "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = ?1";
    conn.query_row(sql, params![name], |r| r.get(0))
        .map_err(|_| Refusal::StoreUnreadable)
}

fn table_cols(conn: &Connection, table: &str) -> Result<Vec<String>, Refusal> {
    let mut st = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|_| Refusal::StoreUnreadable)?;
    let rows = st
        .query_map([], |r| r.get::<_, String>(1))
        .map_err(|_| Refusal::StoreUnreadable)?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| Refusal::StoreUnreadable)
}

fn active_clause(conn: &Connection) -> Result<&'static str, Refusal> {
    let has_col = table_cols(conn, "meetings")?
        .iter()
        .any(|c| c == "trashed_at");
    let has_trash = has_table(conn, "meeting_trash")?;
    Ok(match (has_col, has_trash) {
        (true, true) => " AND meetings.status != 'trashed' AND meetings.trashed_at IS NULL AND NOT EXISTS (SELECT 1 FROM meeting_trash t WHERE t.meeting_id = meetings.id)",
        (true, false) => " AND meetings.status != 'trashed' AND meetings.trashed_at IS NULL",
        (false, true) => " AND meetings.status != 'trashed' AND NOT EXISTS (SELECT 1 FROM meeting_trash t WHERE t.meeting_id = meetings.id)",
        (false, false) => " AND meetings.status != 'trashed'",
    })
}

fn format_mm_ss(ms: i64) -> String {
    let s = (ms.max(0) / 1000) as u64;
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s % 3600) / 60, s % 60)
    } else {
        format!("{:02}:{:02}", s / 60, s % 60)
    }
}

fn tokenize(text: &str) -> Vec<String> {
    text.unicode_words()
        .map(str::to_lowercase)
        .filter(|w| w.len() > 1 && !STOP.split_ascii_whitespace().any(|s| s == w))
        .collect()
}

pub fn read_live_meeting(data_dir: &Path, after_id: i64) -> Result<(String, Value), Refusal> {
    let Some(conn) = open_ro_in_meetings(data_dir, "meetings.db")? else {
        return Ok((
            "none".into(),
            json!({ "source": UNTRUSTED_SOURCE, "recording": false, "segments": [] }),
        ));
    };
    let sql = format!(
        "SELECT id, started_at, title FROM meetings WHERE status = 'recording'{} ORDER BY id DESC LIMIT 1",
        active_clause(&conn)?
    );
    let Ok((id, started_at, title)): rusqlite::Result<(i64, i64, String)> =
        conn.query_row(&sql, [], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
    else {
        return Ok((
            "none".into(),
            json!({ "source": UNTRUSTED_SOURCE, "recording": false, "segments": [] }),
        ));
    };
    let segs = load_segments(&conn, id, after_id, MAX_ITEMS);
    let next = segs
        .last()
        .and_then(|s| s["id"].as_i64())
        .unwrap_or(after_id);
    let body = json!({
        "source": UNTRUSTED_SOURCE,
        "recording": true,
        "meeting": { "id": id, "title": &title, "started_at": started_at },
        "segments": segs,
        "next_after_segment_id": next
    });
    Ok((title, body))
}

const B64URL_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn b64url_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity((input.len() * 4).div_ceil(3));
    let mut i = 0usize;
    while i + 3 <= input.len() {
        let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8) | (input[i + 2] as u32);
        out.push(B64URL_ALPHABET[((n >> 18) & 0x3f) as usize] as char);
        out.push(B64URL_ALPHABET[((n >> 12) & 0x3f) as usize] as char);
        out.push(B64URL_ALPHABET[((n >> 6) & 0x3f) as usize] as char);
        out.push(B64URL_ALPHABET[(n & 0x3f) as usize] as char);
        i += 3;
    }
    match input.len() - i {
        1 => {
            let n = (input[i] as u32) << 16;
            out.push(B64URL_ALPHABET[((n >> 18) & 0x3f) as usize] as char);
            out.push(B64URL_ALPHABET[((n >> 12) & 0x3f) as usize] as char);
        }
        2 => {
            let n = ((input[i] as u32) << 16) | ((input[i + 1] as u32) << 8);
            out.push(B64URL_ALPHABET[((n >> 18) & 0x3f) as usize] as char);
            out.push(B64URL_ALPHABET[((n >> 12) & 0x3f) as usize] as char);
            out.push(B64URL_ALPHABET[((n >> 6) & 0x3f) as usize] as char);
        }
        _ => {}
    }
    out
}

fn b64url_val(b: u8) -> Option<u32> {
    match b {
        b'A'..=b'Z' => Some((b - b'A') as u32),
        b'a'..=b'z' => Some((b - b'a' + 26) as u32),
        b'0'..=b'9' => Some((b - b'0' + 52) as u32),
        b'-' => Some(62),
        b'_' => Some(63),
        _ => None,
    }
}

fn b64url_decode(raw: &str) -> Option<Vec<u8>> {
    let bytes = raw.as_bytes();
    if bytes.is_empty() || bytes.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(bytes.len() * 3 / 4);
    let mut i = 0usize;
    while i + 4 <= bytes.len() {
        let a = b64url_val(bytes[i])?;
        let b = b64url_val(bytes[i + 1])?;
        let c = b64url_val(bytes[i + 2])?;
        let d = b64url_val(bytes[i + 3])?;
        let n = (a << 18) | (b << 12) | (c << 6) | d;
        out.push(((n >> 16) & 0xff) as u8);
        out.push(((n >> 8) & 0xff) as u8);
        out.push((n & 0xff) as u8);
        i += 4;
    }
    match bytes.len() - i {
        2 => {
            let a = b64url_val(bytes[i])?;
            let b = b64url_val(bytes[i + 1])?;
            if (b & 0x0f) != 0 {
                return None;
            }
            let n = (a << 18) | (b << 12);
            out.push(((n >> 16) & 0xff) as u8);
        }
        3 => {
            let a = b64url_val(bytes[i])?;
            let b = b64url_val(bytes[i + 1])?;
            let c = b64url_val(bytes[i + 2])?;
            if (c & 0x03) != 0 {
                return None;
            }
            let n = (a << 18) | (b << 12) | (c << 6);
            out.push(((n >> 16) & 0xff) as u8);
            out.push(((n >> 8) & 0xff) as u8);
        }
        _ => {}
    }
    Some(out)
}

fn encode_list_cursor(started_at: i64, id: i64) -> String {
    b64url_encode(format!("lc1:{started_at}:{id}").as_bytes())
}

fn decode_list_cursor(raw: &str) -> Result<(i64, i64), Refusal> {
    let decoded = b64url_decode(raw.trim()).ok_or(Refusal::InvalidCursor)?;
    let s = std::str::from_utf8(&decoded).map_err(|_| Refusal::InvalidCursor)?;
    let rest = s.strip_prefix("lc1:").ok_or(Refusal::InvalidCursor)?;
    let mut parts = rest.split(':');
    let started_at: i64 = parts
        .next()
        .ok_or(Refusal::InvalidCursor)?
        .parse()
        .map_err(|_| Refusal::InvalidCursor)?;
    let id: i64 = parts
        .next()
        .ok_or(Refusal::InvalidCursor)?
        .parse()
        .map_err(|_| Refusal::InvalidCursor)?;
    if parts.next().is_some() || id <= 0 {
        return Err(Refusal::InvalidCursor);
    }
    Ok((started_at, id))
}

fn encode_sync_token(instance_id: &str, rev: i64, id: i64) -> String {
    b64url_encode(format!("st1:{instance_id}:{rev}:{id}").as_bytes())
}

fn decode_sync_token(raw: &str) -> Result<(String, i64, i64), Refusal> {
    let decoded = b64url_decode(raw.trim()).ok_or(Refusal::SyncTokenInvalid)?;
    let s = std::str::from_utf8(&decoded).map_err(|_| Refusal::SyncTokenInvalid)?;
    let rest = s.strip_prefix("st1:").ok_or(Refusal::SyncTokenInvalid)?;
    let mut parts = rest.split(':');
    let inst = parts.next().ok_or(Refusal::SyncTokenInvalid)?;
    if inst.is_empty() || inst.len() > 64 || !inst.chars().all(|c| c.is_ascii_hexdigit()) {
        return Err(Refusal::SyncTokenInvalid);
    }
    let rev: i64 = parts
        .next()
        .ok_or(Refusal::SyncTokenInvalid)?
        .parse()
        .map_err(|_| Refusal::SyncTokenInvalid)?;
    let id: i64 = parts
        .next()
        .ok_or(Refusal::SyncTokenInvalid)?
        .parse()
        .map_err(|_| Refusal::SyncTokenInvalid)?;
    if parts.next().is_some() || rev < 0 || id < 0 {
        return Err(Refusal::SyncTokenInvalid);
    }
    Ok((inst.to_string(), rev, id))
}

fn format_iso_offset_ms<Tz: TimeZone>(ms: i64, tz: &Tz) -> Result<String, Refusal>
where
    Tz::Offset: std::fmt::Display,
{
    chrono::DateTime::from_timestamp_millis(ms)
        .or_else(|| chrono::DateTime::from_timestamp(ms.div_euclid(1000), 0))
        .map(|dt| {
            dt.with_timezone(tz)
                .to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
        })
        .ok_or(Refusal::StoreUnreadable)
}

fn resolve_local_midnight<Tz: TimeZone>(date: chrono::NaiveDate, tz: &Tz) -> Result<i64, Refusal> {
    for minute in 0..180u32 {
        let Some(naive) = date.and_hms_opt(minute / 60, minute % 60, 0) else {
            continue;
        };
        if let Some(dt) = tz.from_local_datetime(&naive).earliest() {
            return Ok(dt.timestamp());
        }
    }
    Err(Refusal::InvalidDateRange)
}

fn parse_date_bound<Tz: TimeZone>(raw: &str, is_end: bool, tz: &Tz) -> Result<i64, Refusal> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(Refusal::InvalidDateRange);
    }
    if trimmed.len() == 10 {
        let date = chrono::NaiveDate::parse_from_str(trimmed, "%Y-%m-%d")
            .map_err(|_| Refusal::InvalidDateRange)?;
        if is_end {
            let next_date = date.succ_opt().ok_or(Refusal::InvalidDateRange)?;
            return resolve_local_midnight(next_date, tz);
        }
        return resolve_local_midnight(date, tz);
    }
    let dt =
        chrono::DateTime::parse_from_rfc3339(trimmed).map_err(|_| Refusal::InvalidDateRange)?;
    let secs = dt.timestamp();
    let nanos = dt.timestamp_subsec_nanos();
    if nanos == 0 {
        Ok(secs)
    } else {
        secs.checked_add(1).ok_or(Refusal::InvalidDateRange)
    }
}

#[derive(Debug)]
struct ParsedListArgs {
    query: Option<String>,
    from_inclusive: Option<i64>,
    to_exclusive: Option<i64>,
    limit: usize,
    cursor: Option<(i64, i64)>,
    changes_since: Option<String>,
}

fn opt_str_field<'a>(args: &'a Value, key: &str) -> Result<Option<&'a str>, Refusal> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.as_str())),
        Some(_) => Err(Refusal::InvalidArguments),
    }
}

fn parse_list_args<Tz: TimeZone>(args: &Value, tz: &Tz) -> Result<ParsedListArgs, Refusal> {
    if !args.is_null() && !args.is_object() {
        return Err(Refusal::InvalidArguments);
    }
    let limit = match args.get("limit") {
        None | Some(Value::Null) => MAX_ITEMS,
        Some(v) => {
            let n = v.as_i64().ok_or(Refusal::InvalidLimit)?;
            if n <= 0 {
                return Err(Refusal::InvalidLimit);
            }
            usize::try_from(n).map_or(MAX_LIST_LIMIT, |n| n.min(MAX_LIST_LIMIT))
        }
    };
    let query = opt_str_field(args, "query")?
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(fold_for_search);
    let raw_from = opt_str_field(args, "from")?;
    let raw_to = opt_str_field(args, "to")?;
    let raw_cursor = opt_str_field(args, "cursor")?;
    let raw_changes = opt_str_field(args, "changes_since")?;

    if let Some(cs) = raw_changes {
        let clean_cs = cs.trim();
        if clean_cs.is_empty() {
            return Err(Refusal::SyncTokenInvalid);
        }
        if query.is_some() || raw_from.is_some() || raw_to.is_some() || raw_cursor.is_some() {
            return Err(Refusal::ChangesSinceConflict);
        }
        return Ok(ParsedListArgs {
            query: None,
            from_inclusive: None,
            to_exclusive: None,
            limit,
            cursor: None,
            changes_since: Some(clean_cs.to_string()),
        });
    }

    let from_inclusive = match raw_from {
        Some(s) => Some(parse_date_bound(s, false, tz)?),
        None => None,
    };
    let to_exclusive = match raw_to {
        Some(s) => Some(parse_date_bound(s, true, tz)?),
        None => None,
    };
    if let (Some(f), Some(t)) = (from_inclusive, to_exclusive) {
        if f >= t {
            return Err(Refusal::InvalidDateRange);
        }
    }
    let cursor = match raw_cursor {
        Some(c) => Some(decode_list_cursor(c)?),
        None => None,
    };
    Ok(ParsedListArgs {
        query,
        from_inclusive,
        to_exclusive,
        limit,
        cursor,
        changes_since: None,
    })
}

struct V8SyncMeta {
    instance_id: String,
    current_rev: i64,
    max_id_at_current_rev: i64,
}

fn probe_v8_sync_meta(conn: &Connection, cols: &[String]) -> Result<Option<V8SyncMeta>, Refusal> {
    let has_cols = ["rev", "updated_at", "calendar_event_id"]
        .iter()
        .all(|want| cols.iter().any(|c| c == want));
    if !has_cols || !has_table(conn, "meeting_rev")? || !has_table(conn, "meeting_tombstones")? {
        return Ok(None);
    }
    let (current_rev, instance_id): (i64, String) = conn
        .query_row(
            "SELECT rev, instance_id FROM meeting_rev WHERE id = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|_| Refusal::StoreUnreadable)?;
    // Same shape the sync-token decoder accepts, so a token this store issues always reads back.
    if current_rev < 0
        || instance_id.is_empty()
        || instance_id.len() > 64
        || !instance_id.chars().all(|c| c.is_ascii_hexdigit())
    {
        return Err(Refusal::StoreUnreadable);
    }
    let max_id_at_current_rev: i64 = if current_rev == 0 {
        0
    } else {
        conn.query_row(
            "SELECT COALESCE(MAX(item_id), 0) FROM (
                 SELECT id AS item_id FROM meetings
                 WHERE rev = ?1 AND status NOT IN ('recording', 'processing')
                 UNION ALL
                 SELECT meeting_id AS item_id FROM meeting_tombstones
                 WHERE rev = ?1
             )",
            params![current_rev],
            |r| r.get(0),
        )
        .map_err(|_| Refusal::StoreUnreadable)?
    };
    Ok(Some(V8SyncMeta {
        instance_id,
        current_rev,
        max_id_at_current_rev,
    }))
}

fn escaped_json_row_cost(row: &Value) -> usize {
    let raw = row.to_string();
    serde_json::to_string(&raw)
        .map(|s| s.len() + 1)
        .unwrap_or(raw.len() * 2 + 3)
}

pub fn read_past_list(data_dir: &Path, query: &str) -> Result<(String, Value), Refusal> {
    let trimmed = query.trim();
    let args = if trimmed.is_empty() {
        json!({})
    } else {
        json!({ "query": trimmed })
    };
    read_list_meetings(data_dir, &args)
}

fn clip_list_title(title: String) -> String {
    match title.char_indices().nth(MAX_LIST_TITLE_CHARS) {
        Some((byte_idx, _)) => {
            let mut s = title;
            s.truncate(byte_idx);
            s
        }
        None => title,
    }
}

pub fn read_list_meetings(data_dir: &Path, args: &Value) -> Result<(String, Value), Refusal> {
    read_list_meetings_in_tz(data_dir, args, &Local)
}

pub fn read_list_meetings_in_tz<Tz: TimeZone>(
    data_dir: &Path,
    args: &Value,
    tz: &Tz,
) -> Result<(String, Value), Refusal>
where
    Tz::Offset: std::fmt::Display,
{
    let parsed = parse_list_args(args, tz)?;
    let Some(mut conn) = open_ro_in_meetings(data_dir, "meetings.db")? else {
        if let Some(cs) = &parsed.changes_since {
            if cs != "start" {
                let _ = decode_sync_token(cs)?;
                return Err(Refusal::SyncTokenInvalid);
            }
            return Err(Refusal::UpdatePending);
        }
        return Ok((
            "meetings".into(),
            json!({
                "source": UNTRUSTED_SOURCE,
                "meetings": [],
                "next_cursor": Value::Null,
                "sync_token": Value::Null,
            }),
        ));
    };

    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Deferred)
        .map_err(|_| Refusal::StoreUnreadable)?;
    let cols = table_cols(&tx, "meetings")?;
    let sync_meta = probe_v8_sync_meta(&tx, &cols)?;

    if let Some(cs) = &parsed.changes_since {
        let Some(meta) = sync_meta else {
            return Err(Refusal::UpdatePending);
        };
        let (tok_rev, tok_id) = if cs == "start" {
            (0i64, 0i64)
        } else {
            let (inst, r, i) = decode_sync_token(cs)?;
            if inst != meta.instance_id || r > meta.current_rev || (r == 0 && i > 0) {
                return Err(Refusal::SyncTokenInvalid);
            }
            (r, i)
        };
        let has_trash = has_table(&tx, "meeting_trash")?;
        let has_trashed_col = cols.iter().any(|c| c == "trashed_at");
        let trash_expr = match (has_trashed_col, has_trash) {
            (true, true) => "m.status = 'trashed' OR m.trashed_at IS NOT NULL OR EXISTS (SELECT 1 FROM meeting_trash t WHERE t.meeting_id = m.id)",
            (true, false) => "m.status = 'trashed' OR m.trashed_at IS NOT NULL",
            (false, true) => "m.status = 'trashed' OR EXISTS (SELECT 1 FROM meeting_trash t WHERE t.meeting_id = m.id)",
            (false, false) => "m.status = 'trashed'",
        };
        let sql = format!(
            "SELECT rev, item_id, entry_kind, started_at, ended_at, title, status, updated_at, calendar_event_id
             FROM (
                 SELECT
                     m.rev AS rev,
                     m.id AS item_id,
                     CASE WHEN ({trash_expr}) THEN 1 ELSE 0 END AS entry_kind,
                     m.started_at AS started_at,
                     m.ended_at AS ended_at,
                     CASE WHEN ({trash_expr}) THEN '' ELSE m.title END AS title,
                     CASE WHEN ({trash_expr}) THEN '' ELSE m.status END AS status,
                     COALESCE(m.updated_at, COALESCE(m.ended_at, m.started_at) * 1000) AS updated_at,
                     CASE WHEN ({trash_expr}) THEN NULL ELSE m.calendar_event_id END AS calendar_event_id
                 FROM meetings m
                 WHERE m.status NOT IN ('recording', 'processing')
                   AND m.rev > 0
                   AND (m.rev > ?1 OR (m.rev = ?1 AND m.id > ?2))
                 UNION ALL
                 SELECT
                     tb.rev AS rev,
                     tb.meeting_id AS item_id,
                     2 AS entry_kind,
                     0 AS started_at,
                     NULL AS ended_at,
                     '' AS title,
                     '' AS status,
                     tb.deleted_at_ms AS updated_at,
                     NULL AS calendar_event_id
                 FROM meeting_tombstones tb
                 WHERE tb.rev > ?1 OR (tb.rev = ?1 AND tb.meeting_id > ?2)
             )
             ORDER BY rev ASC, item_id ASC"
        );
        let mut st = tx.prepare(&sql).map_err(|_| Refusal::StoreUnreadable)?;
        let rows = st
            .query_map(params![tok_rev, tok_id], |r| {
                Ok::<ChangeFeedRow, _>((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                ))
            })
            .map_err(|_| Refusal::StoreUnreadable)?;

        let mut out: Vec<(i64, i64, Value)> = Vec::new();
        let mut page_bytes = 0usize;
        let mut has_more = false;
        for row_res in rows {
            let (
                rev,
                id,
                kind,
                started_at,
                ended_at,
                title,
                status,
                updated_at_ms,
                calendar_event_id,
            ) = row_res.map_err(|_| Refusal::StoreUnreadable)?;
            let item = match kind {
                1 => json!({ "id": id, "trashed": true }),
                2 => json!({ "id": id, "deleted": true }),
                _ => json!({
                    "id": id,
                    "title": clip_list_title(title),
                    "started_at": started_at,
                    "ended_at": ended_at,
                    "status": status,
                    "updated_at": format_iso_offset_ms(updated_at_ms, tz)?,
                    "calendar_event_id": calendar_event_id,
                }),
            };
            let cost = escaped_json_row_cost(&item);
            if out.len() >= parsed.limit
                || (!out.is_empty() && page_bytes + cost > MAX_PAGE_ESCAPED_BYTES)
            {
                has_more = true;
                break;
            }
            page_bytes += cost;
            out.push((rev, id, item));
        }
        let next_token = if let Some(&(last_rev, last_id, _)) = out.last() {
            encode_sync_token(&meta.instance_id, last_rev, last_id)
        } else if cs == "start" || meta.current_rev > tok_rev {
            encode_sync_token(
                &meta.instance_id,
                meta.current_rev,
                meta.max_id_at_current_rev,
            )
        } else {
            encode_sync_token(&meta.instance_id, tok_rev, tok_id)
        };
        let items: Vec<Value> = out.into_iter().map(|(_, _, v)| v).collect();
        return Ok((
            "meetings".into(),
            json!({
                "source": UNTRUSTED_SOURCE,
                "meetings": items,
                "sync_token": next_token,
                "has_more": has_more,
            }),
        ));
    }

    let active_sql = active_clause(&tx)?;
    let updated_expr = if cols.iter().any(|c| c == "updated_at") {
        "COALESCE(meetings.updated_at, COALESCE(meetings.ended_at, meetings.started_at) * 1000)"
    } else {
        "COALESCE(meetings.ended_at, meetings.started_at) * 1000"
    };
    let calendar_event_sql = if cols.iter().any(|c| c == "calendar_event_id") {
        "meetings.calendar_event_id"
    } else {
        "NULL"
    };
    let mut where_sql = format!("meetings.status NOT IN ('recording', 'processing'){active_sql}");
    let mut sql_params: Vec<SqlValue> = Vec::new();
    if let Some(f) = parsed.from_inclusive {
        sql_params.push(SqlValue::Integer(f));
        where_sql.push_str(&format!(
            " AND meetings.started_at >= ?{}",
            sql_params.len()
        ));
    }
    if let Some(t) = parsed.to_exclusive {
        sql_params.push(SqlValue::Integer(t));
        where_sql.push_str(&format!(" AND meetings.started_at < ?{}", sql_params.len()));
    }
    if let Some((cur_started, cur_id)) = parsed.cursor {
        sql_params.push(SqlValue::Integer(cur_started));
        let p_s = sql_params.len();
        sql_params.push(SqlValue::Integer(cur_id));
        let p_i = sql_params.len();
        where_sql.push_str(&format!(
            " AND (meetings.started_at < ?{p_s} OR (meetings.started_at = ?{p_s} AND meetings.id < ?{p_i}))"
        ));
    }
    let sql = format!(
        "SELECT meetings.id, meetings.started_at, meetings.ended_at, meetings.title, meetings.status, {updated_expr}, {calendar_event_sql}
         FROM meetings
         WHERE {where_sql}
         ORDER BY meetings.started_at DESC, meetings.id DESC"
    );
    let mut st = tx.prepare(&sql).map_err(|_| Refusal::StoreUnreadable)?;
    let rows = st
        .query_map(params_from_iter(sql_params.iter()), |r| {
            Ok::<ListMeetingRow, _>((
                r.get(0)?,
                r.get(1)?,
                r.get(2)?,
                r.get(3)?,
                r.get(4)?,
                r.get(5)?,
                r.get(6)?,
            ))
        })
        .map_err(|_| Refusal::StoreUnreadable)?;

    let needle = parsed.query.as_deref().unwrap_or("");
    let mut out: Vec<(i64, i64, Value)> = Vec::new();
    let mut page_bytes = 0usize;
    let mut has_more = false;
    for row_res in rows {
        let (id, started_at, ended_at, title, status, updated_at_ms, calendar_event_id) =
            row_res.map_err(|_| Refusal::StoreUnreadable)?;
        if !needle.is_empty() && !meeting_matches(&tx, id, &title, needle)? {
            continue;
        }
        let item = json!({
            "id": id,
            "title": clip_list_title(title),
            "started_at": started_at,
            "ended_at": ended_at,
            "status": status,
            "updated_at": format_iso_offset_ms(updated_at_ms, tz)?,
            "calendar_event_id": calendar_event_id,
        });
        let cost = escaped_json_row_cost(&item);
        if out.len() >= parsed.limit
            || (!out.is_empty() && page_bytes + cost > MAX_PAGE_ESCAPED_BYTES)
        {
            has_more = true;
            break;
        }
        page_bytes += cost;
        out.push((started_at, id, item));
    }
    let next_cursor = if has_more {
        out.last()
            .map(|&(last_started, last_id, _)| {
                Value::String(encode_list_cursor(last_started, last_id))
            })
            .unwrap_or(Value::Null)
    } else {
        Value::Null
    };
    let sync_token = match sync_meta {
        Some(meta) => Value::String(encode_sync_token(
            &meta.instance_id,
            meta.current_rev,
            meta.max_id_at_current_rev,
        )),
        None => Value::Null,
    };
    let items: Vec<Value> = out.into_iter().map(|(_, _, v)| v).collect();
    Ok((
        "meetings".into(),
        json!({
            "source": UNTRUSTED_SOURCE,
            "meetings": items,
            "next_cursor": next_cursor,
            "sync_token": sync_token,
        }),
    ))
}

fn fold_for_search(s: &str) -> String {
    // Normalize Greek final sigma so prefix queries like `ΜΕΣ` match `ΜΕΣΑ`
    // consistently across titles, transcripts, and notes.
    s.to_lowercase().replace('ς', "σ")
}

fn table_text_matches(
    conn: &Connection,
    sql: &str,
    id: i64,
    needle: &str,
) -> Result<bool, Refusal> {
    let mut stmt = conn.prepare(sql).map_err(|_| Refusal::StoreUnreadable)?;
    let mut rows = stmt
        .query(params![id])
        .map_err(|_| Refusal::StoreUnreadable)?;
    while let Some(row) = rows.next().map_err(|_| Refusal::StoreUnreadable)? {
        if let rusqlite::types::ValueRef::Text(bytes) =
            row.get_ref(0).map_err(|_| Refusal::StoreUnreadable)?
        {
            if fold_for_search(&String::from_utf8_lossy(bytes)).contains(needle) {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

fn meeting_matches(conn: &Connection, id: i64, title: &str, needle: &str) -> Result<bool, Refusal> {
    if fold_for_search(title).contains(needle) {
        return Ok(true);
    }
    if table_text_matches(
        conn,
        "SELECT text FROM meeting_segments WHERE meeting_id = ?1",
        id,
        needle,
    )? {
        return Ok(true);
    }
    if !has_table(conn, "meeting_notes")? {
        return Ok(false);
    }
    table_text_matches(
        conn,
        "SELECT text FROM meeting_notes WHERE meeting_id = ?1",
        id,
        needle,
    )
}

fn load_past_meeting_header(conn: &Connection, id: i64) -> Result<PastRow, Refusal> {
    let sql = format!(
        "SELECT id, started_at, ended_at, title, status FROM meetings WHERE id = ?1{}",
        active_clause(conn)?
    );
    let row: PastRow = conn
        .query_row(&sql, params![id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .map_err(|_| Refusal::NotFound)?;
    if row.4 == "recording" {
        return Err(Refusal::MeetingIsLive);
    }
    Ok(row)
}

pub fn read_past_meeting(data_dir: &Path, id: i64) -> Result<(String, Value), Refusal> {
    let conn = open_ro_in_meetings(data_dir, "meetings.db")?.ok_or(Refusal::NotFound)?;
    let (_, started_at, ended_at, title, status) = load_past_meeting_header(&conn, id)?;
    let body = json!({
        "source": UNTRUSTED_SOURCE,
        "meeting": { "id": id, "title": &title, "started_at": started_at, "ended_at": ended_at, "status": status },
        "notes": load_notes(&conn, id)?,
        "notepad": load_notepad(&conn, id)?,
        "segments": load_segments(&conn, id, 0, MAX_SEGMENTS)
    });
    Ok((title, body))
}

fn parse_markdown_cursor(cursor: Option<&str>) -> Result<(usize, Option<&str>), Refusal> {
    let Some(raw) = cursor else {
        return Ok((0, None));
    };
    let Some((off_str, hash_str)) = raw.split_once('.') else {
        return Err(Refusal::InvalidCursor);
    };
    if off_str.is_empty() || !off_str.bytes().all(|b| b.is_ascii_digit()) {
        return Err(Refusal::InvalidCursor);
    }
    if hash_str.len() != 16
        || !hash_str
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    {
        return Err(Refusal::InvalidCursor);
    }
    let offset = off_str
        .parse::<usize>()
        .map_err(|_| Refusal::InvalidCursor)?;
    Ok((offset, Some(hash_str)))
}

#[cfg(feature = "meetings")]
fn mcp_text_envelope_bytes(payload: &Value) -> usize {
    let text = payload.to_string();
    json!({
        "jsonrpc": "2.0",
        "id": 999_999,
        "result": {
            "content": [{ "type": "text", "text": text }],
            "isError": false
        }
    })
    .to_string()
    .len()
}

#[cfg(feature = "meetings")]
fn slice_markdown_chunk(
    full: &str,
    offset: usize,
    doc_hash: &str,
    title: &str,
    id: i64,
) -> Result<Value, Refusal> {
    if offset >= full.len() || !full.is_char_boundary(offset) {
        return Err(Refusal::InvalidCursor);
    }
    let make_payload = |chunk: &str, truncated: bool, next_cursor: Option<String>| {
        json!({
            "source": UNTRUSTED_SOURCE,
            "meeting_id": id,
            "title": title,
            "markdown": chunk,
            "truncated": truncated,
            "cursor": next_cursor,
        })
    };
    let rest = &full[offset..];
    let whole = make_payload(rest, false, None);
    if mcp_text_envelope_bytes(&whole) <= MARKDOWN_RPC_LINE_BUDGET {
        return Ok(whole);
    }

    let fits = |end: usize| {
        let candidate = make_payload(&full[offset..end], true, Some(format!("{end}.{doc_hash}")));
        mcp_text_envelope_bytes(&candidate) <= MARKDOWN_RPC_LINE_BUDGET
    };
    let mut scan_end = full
        .len()
        .min(offset.saturating_add(MARKDOWN_RPC_LINE_BUDGET));
    while scan_end > offset && !full.is_char_boundary(scan_end) {
        scan_end -= 1;
    }
    let line_ends: Vec<usize> = full.as_bytes()[offset..scan_end]
        .iter()
        .enumerate()
        .filter_map(|(i, &b)| {
            let end = offset + i + 1;
            (b == b'\n' && end < full.len()).then_some(end)
        })
        .collect();
    let line_idx = line_ends.partition_point(|&end| fits(end));
    if line_idx > 0 {
        let end = line_ends[line_idx - 1];
        return Ok(make_payload(
            &full[offset..end],
            true,
            Some(format!("{end}.{doc_hash}")),
        ));
    }

    let char_ends: Vec<usize> = rest[..scan_end - offset]
        .char_indices()
        .skip(1)
        .map(|(i, _)| offset + i)
        .filter(|&end| end < full.len())
        .collect();
    let char_idx = char_ends.partition_point(|&end| fits(end));
    if char_idx > 0 {
        let end = char_ends[char_idx - 1];
        return Ok(make_payload(
            &full[offset..end],
            true,
            Some(format!("{end}.{doc_hash}")),
        ));
    }
    Err(Refusal::PayloadTooLarge)
}

/// Read-only Markdown view of a completed meeting, byte-identical to Export and paged via `cursor`.
#[cfg(feature = "meetings")]
pub fn read_past_meeting_markdown(
    data_dir: &Path,
    id: i64,
    cursor: Option<&str>,
) -> Result<(String, Value), Refusal> {
    use sha2::{Digest, Sha256};

    let (offset, cursor_hash) = parse_markdown_cursor(cursor)?;
    let conn = open_ro_in_meetings(data_dir, "meetings.db")?.ok_or(Refusal::NotFound)?;
    let (_, started_at, ended_at, title, status) = load_past_meeting_header(&conn, id)?;
    let meeting = crate::managers::meetings::Meeting {
        id,
        started_at,
        ended_at,
        title: title.clone(),
        status,
        model_id: String::new(),
        saved: 0,
    };
    let notes = if has_table(&conn, "meeting_notes")? {
        let mut st = conn
            .prepare("SELECT kind, text, owner, citations FROM meeting_notes WHERE meeting_id = ?1 ORDER BY position ASC")
            .map_err(|_| Refusal::StoreUnreadable)?;
        let rows = st
            .query_map(params![id], |r| {
                let cites_raw: String = r.get(3)?;
                Ok(crate::managers::meetings::StoredNote {
                    kind: r.get(0)?,
                    text: r.get(1)?,
                    owner: r.get(2)?,
                    // Same as the store's loader: bad citations JSON fails the read, so Export and this tool never differ.
                    citations: serde_json::from_str(&cites_raw).map_err(|e| {
                        rusqlite::Error::FromSqlConversionFailure(
                            3,
                            rusqlite::types::Type::Text,
                            Box::new(e),
                        )
                    })?,
                })
            })
            .map_err(|_| Refusal::StoreUnreadable)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| Refusal::StoreUnreadable)?
    } else {
        Vec::new()
    };
    let segments = if has_table(&conn, "meeting_segments")? {
        let mut st = conn
            .prepare("SELECT id, start_ms, channel, text FROM meeting_segments WHERE meeting_id = ?1 ORDER BY start_ms ASC, id ASC")
            .map_err(|_| Refusal::StoreUnreadable)?;
        let rows = st
            .query_map(params![id], |r| {
                let channel: String = r.get(2)?;
                Ok(crate::managers::meetings_export::ExportSegment {
                    id: r.get(0)?,
                    start_ms: r.get(1)?,
                    channel: crate::meetings_list::normalize_export_channel(&channel),
                    text: r.get(3)?,
                })
            })
            .map_err(|_| Refusal::StoreUnreadable)?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|_| Refusal::StoreUnreadable)?
    } else {
        Vec::new()
    };
    let full = crate::managers::meetings_export::meeting_markdown(&meeting, &notes, &segments);
    let doc_hex = format!("{:x}", Sha256::digest(full.as_bytes()));
    let doc_hash = &doc_hex[..16];
    if let Some(expected_hash) = cursor_hash {
        if expected_hash != doc_hash {
            return Err(Refusal::InvalidCursor);
        }
    }
    let body = slice_markdown_chunk(&full, offset, doc_hash, &title, id)?;
    Ok((title, body))
}

#[cfg(not(feature = "meetings"))]
pub fn read_past_meeting_markdown(
    _data_dir: &Path,
    _id: i64,
    cursor: Option<&str>,
) -> Result<(String, Value), Refusal> {
    let _ = parse_markdown_cursor(cursor)?;
    Err(Refusal::MeetingsNotInBuild)
}

/// Pure read-only cited meeting search over `ask_index.db`, re-verified against `meetings.db`.
/// Never syncs and never creates any file.
pub fn read_ask_meetings(
    data_dir: &Path,
    question: &str,
    allow_live: bool,
) -> Result<(String, Value), Refusal> {
    let audit_target = sanitize_audit_target(question);
    if audit_target.is_empty() {
        return Err(Refusal::EmptyQuestion);
    }
    let Some(ic) = open_ro_in_meetings(data_dir, "ask_index.db")? else {
        return Ok((
            audit_target,
            json!({
                "source": UNTRUSTED_SOURCE,
                "message": "The meeting index isn't built yet. Open Coco Voice once.",
                "citations": []
            }),
        ));
    };
    let Some(mc) = open_ro_in_meetings(data_dir, "meetings.db")? else {
        return Ok((
            audit_target,
            json!({ "source": UNTRUSTED_SOURCE, "citations": [] }),
        ));
    };
    if !has_table(&ic, "ask_docs")? || !has_table(&ic, "ask_terms")? {
        return Ok((
            audit_target,
            json!({
                "source": UNTRUSTED_SOURCE,
                "message": "The meeting index isn't built yet. Open Coco Voice once.",
                "citations": []
            }),
        ));
    }
    if !has_table(&mc, "meetings")? {
        return Ok((
            audit_target,
            json!({ "source": UNTRUSTED_SOURCE, "citations": [] }),
        ));
    }

    type IndexDoc = (i64, i64, i64, i64, i64);
    let mut doc_st = ic.prepare(
        "SELECT doc_id, meeting_id, segment_id, start_ms, token_len FROM ask_docs ORDER BY meeting_id, segment_id",
    ).map_err(|_| Refusal::StoreError)?;
    let docs: Vec<IndexDoc> = doc_st
        .query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .map_err(|_| Refusal::StoreError)?
        .flatten()
        .collect();
    if docs.is_empty() {
        return Ok((
            audit_target,
            json!({ "source": UNTRUSTED_SOURCE, "citations": [] }),
        ));
    }

    let q_terms = tokenize(question);
    let ranked: Vec<&IndexDoc> = if question.to_lowercase().contains("what did i miss")
        || q_terms.is_empty()
    {
        docs.iter().rev().collect()
    } else {
        let n_docs = docs.len() as f64;
        let avg_len = (docs.iter().map(|d| d.4 as f64).sum::<f64>() / n_docs).max(1.0);
        let doc_map: HashMap<i64, &IndexDoc> = docs.iter().map(|d| (d.0, d)).collect();
        let mut scores = HashMap::<i64, f64>::new();
        let mut term_st = ic
            .prepare("SELECT doc_id, tf FROM ask_terms WHERE term = ?1")
            .map_err(|_| Refusal::StoreError)?;
        for term in &q_terms {
            let posts: Vec<(i64, i64)> = term_st
                .query_map(params![term], |r| Ok((r.get(0)?, r.get(1)?)))
                .map_err(|_| Refusal::StoreError)?
                .flatten()
                .filter(|(did, _)| doc_map.contains_key(did))
                .collect();
            if posts.is_empty() {
                continue;
            }
            let idf = ((n_docs - posts.len() as f64 + 0.5) / (posts.len() as f64 + 0.5) + 1.0).ln();
            for (did, tf) in posts {
                let (dl, tf_f) = (doc_map[&did].4 as f64, tf as f64);
                let norm = (tf_f * 2.2) / (tf_f + 1.2 * (0.25 + 0.75 * (dl / avg_len)));
                *scores.entry(did).or_insert(0.0) += idf * norm;
            }
        }
        let mut scored: Vec<(f64, &IndexDoc)> = scores
            .into_iter()
            .filter_map(|(did, s)| doc_map.get(&did).map(|d| (s, *d)))
            .collect();
        scored.sort_by(|a, b| {
            b.0.total_cmp(&a.0)
                .then_with(|| (a.1 .1, a.1 .2).cmp(&(b.1 .1, b.1 .2)))
        });
        scored.into_iter().map(|(_, d)| d).collect()
    };

    let meeting_sql = format!(
        "SELECT title, started_at, status FROM meetings WHERE id = ?1{}",
        active_clause(&mc)?
    );
    let has_notes_table = has_table(&mc, "meeting_notes")?;
    let mut citations = Vec::new();
    for &(_, meeting_id, segment_id, start_ms, _) in ranked {
        let Ok((title, started_at, status)): rusqlite::Result<(String, i64, String)> = mc
            .query_row(&meeting_sql, params![meeting_id], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
        else {
            continue;
        };
        if status == "recording" && !allow_live {
            continue;
        }
        let resolved = if segment_id < 0 {
            let Some(note_id) = has_notes_table.then(|| segment_id.checked_neg()).flatten() else {
                continue;
            };
            mc.query_row(
                "SELECT text FROM meeting_notes WHERE id = ?1 AND meeting_id = ?2",
                params![note_id, meeting_id],
                |r| r.get::<_, String>(0),
            )
            .ok()
            .filter(|t| !t.trim().is_empty())
            .map(|quote| (0i64, 0i64, "notes".to_string(), quote))
        } else {
            mc.query_row(
                "SELECT start_ms, end_ms, channel, text FROM meeting_segments WHERE id = ?1 AND meeting_id = ?2",
                params![segment_id, meeting_id],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?, r.get::<_, String>(2)?, r.get::<_, String>(3)?)),
            ).ok().filter(|(s_ms, _, _, txt)| *s_ms == start_ms && !txt.trim().is_empty())
        };
        let Some((s_ms, e_ms, chan, quote)) = resolved else {
            continue;
        };
        citations.push(json!({
            "meeting_id": meeting_id, "meeting_title": title, "started_at": started_at,
            "segment_id": segment_id, "start_ms": s_ms, "end_ms": e_ms,
            "timestamp": format_mm_ss(s_ms), "channel": chan, "quote": quote,
            "citation": format!("[M{meeting_id}:S{segment_id}]"),
        }));
        if citations.len() >= ASK_TOP_K {
            break;
        }
    }
    let payload =
        json!({ "source": UNTRUSTED_SOURCE, "question": &audit_target, "citations": citations });
    Ok((audit_target, payload))
}

/// Pure read-only last-14-day to-dos reader joining `todos.db` against ended, non-trashed meetings.
pub fn read_todos(data_dir: &Path) -> Result<(String, Value), Refusal> {
    let empty = || {
        Ok((
            "todos".into(),
            json!({ "source": UNTRUSTED_SOURCE, "todos": [] }),
        ))
    };
    let (Some(tc), Some(mc)) = (
        open_ro_in_meetings(data_dir, "todos.db")?,
        open_ro_in_meetings(data_dir, "meetings.db")?,
    ) else {
        return empty();
    };
    if !has_table(&tc, "meeting_todos")? || !has_table(&mc, "meetings")? {
        return empty();
    }
    let active_sql = format!(
        "SELECT id, title FROM meetings WHERE COALESCE(status, '') != 'recording'{}",
        active_clause(&mc)?
    );
    let mut mst = mc.prepare(&active_sql).map_err(|_| Refusal::StoreError)?;
    let active: HashMap<i64, String> = mst
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(|_| Refusal::StoreError)?
        .flatten()
        .collect();
    let cutoff = Utc::now()
        .timestamp()
        .saturating_sub(TODOS_LOOKBACK_DAYS * 86_400);
    let mut tst = tc.prepare(
        "SELECT id, text, status, origin_meeting_id, origin_started_at, origin_segment_id, origin_start_ms, origin_end_ms \
         FROM meeting_todos WHERE status = 'open' AND origin_started_at >= ?1 ORDER BY origin_started_at DESC, origin_start_ms ASC, id ASC",
    ).map_err(|_| Refusal::StoreError)?;
    let rows = tst
        .query_map(params![cutoff], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, i64>(3)?,
                r.get::<_, i64>(4)?,
                r.get::<_, i64>(5)?,
                r.get::<_, i64>(6)?,
                r.get::<_, i64>(7)?,
            ))
        })
        .map_err(|_| Refusal::StoreError)?;
    let mut todos = Vec::new();
    for (id, text, status, mid, started_at, seg_id, start_ms, end_ms) in rows.flatten() {
        let Some(live_title) = active.get(&mid) else {
            continue;
        };
        todos.push(json!({
            "id": id, "text": text, "status": status, "meeting_id": mid, "meeting_title": live_title,
            "meeting_started_at": started_at, "segment_id": seg_id, "start_ms": start_ms, "end_ms": end_ms,
            "timestamp": format_mm_ss(start_ms),
        }));
        if todos.len() >= MAX_ITEMS {
            break;
        }
    }
    Ok((
        "todos".into(),
        json!({ "source": UNTRUSTED_SOURCE, "todos": todos }),
    ))
}

/// Read stored decisions and actions without querying transcript segments.
pub fn read_meeting_actions(data_dir: &Path, args: &Value) -> Result<(String, Value), Refusal> {
    if !args.is_null() && !args.is_object() {
        return Err(Refusal::InvalidArguments);
    }
    let meeting_id = match args.get("meeting_id") {
        None | Some(Value::Null) => None,
        Some(id) => Some(id.as_i64().ok_or(Refusal::InvalidMeetingId)?),
    };
    let since = match opt_str_field(args, "since").map_err(|_| Refusal::InvalidDateRange)? {
        Some(since) => Some(parse_date_bound(since, false, &Local)?),
        None if meeting_id.is_none() => Some(
            Utc::now()
                .timestamp()
                .saturating_sub(TODOS_LOOKBACK_DAYS * 86_400),
        ),
        None => None,
    };
    let payload = |actions: Vec<Value>| {
        (
            "actions".into(),
            json!({ "source": UNTRUSTED_SOURCE, "actions": actions }),
        )
    };
    let Some(mut conn) = open_ro_in_meetings(data_dir, "meetings.db")? else {
        return Ok(payload(Vec::new()));
    };
    // Check schema and active status against the same read snapshot.
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Deferred)
        .map_err(|_| Refusal::StoreUnreadable)?;
    if !has_table(&tx, "meetings")? || !has_table(&tx, "meeting_notes")? {
        return Ok(payload(Vec::new()));
    }
    let sql = format!(
        "SELECT meetings.id, meetings.title, n.kind, n.text, n.owner, n.citations
         FROM meeting_notes n JOIN meetings ON meetings.id = n.meeting_id
         WHERE n.kind IN ('decision', 'action') AND COALESCE(meetings.status, '') != 'recording'{}
           AND (?1 IS NULL OR meetings.id = ?1) AND (?2 IS NULL OR meetings.started_at >= ?2)
         ORDER BY meetings.started_at DESC, meetings.id DESC, n.position, n.id LIMIT ?3",
        active_clause(&tx)?
    );
    let mut statement = tx.prepare(&sql).map_err(|_| Refusal::StoreUnreadable)?;
    let rows = statement
        .query_map(params![meeting_id, since, MAX_ITEMS as i64], |row| {
            // Same as read_past_meeting_markdown: bad citations JSON fails the read.
            let citations: Vec<i64> =
                serde_json::from_str(&row.get::<_, String>(5)?).map_err(|e| {
                    rusqlite::Error::FromSqlConversionFailure(
                        5,
                        rusqlite::types::Type::Text,
                        Box::new(e),
                    )
                })?;
            Ok(json!({
                "meeting_id": row.get::<_, i64>(0)?,
                "meeting_title": row.get::<_, String>(1)?,
                "kind": row.get::<_, String>(2)?,
                "text": row.get::<_, String>(3)?,
                "owner": row.get::<_, Option<String>>(4)?,
                "citations": citations,
                "due": null,
            }))
        })
        .map_err(|_| Refusal::StoreUnreadable)?;
    let actions = rows
        .collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| Refusal::StoreUnreadable)?;
    Ok(payload(actions))
}

fn load_segments(conn: &Connection, id: i64, after_id: i64, limit: usize) -> Vec<Value> {
    let sql = "SELECT id, start_ms, end_ms, channel, text FROM meeting_segments WHERE meeting_id = ?1 AND id > ?2 ORDER BY id ASC LIMIT ?3";
    let Ok(mut st) = conn.prepare(sql) else {
        return Vec::new();
    };
    let Ok(rows) = st.query_map(params![id, after_id, limit as i64], |r| {
        Ok(json!({ "id": r.get::<_, i64>(0)?, "start_ms": r.get::<_, i64>(1)?, "end_ms": r.get::<_, i64>(2)?, "channel": r.get::<_, String>(3)?, "text": r.get::<_, String>(4)? }))
    }) else { return Vec::new() };
    rows.flatten().collect()
}

fn query_table_rows<F>(
    conn: &Connection,
    table: &str,
    sql: &str,
    id: i64,
    f: F,
) -> Result<Vec<Value>, Refusal>
where
    F: FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<Value>,
{
    if !has_table(conn, table)? {
        return Ok(Vec::new());
    }
    let mut st = conn.prepare(sql).map_err(|_| Refusal::StoreUnreadable)?;
    let rows = st
        .query_map(params![id], f)
        .map_err(|_| Refusal::StoreUnreadable)?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| Refusal::StoreUnreadable)
}

fn load_notes(conn: &Connection, id: i64) -> Result<Vec<Value>, Refusal> {
    query_table_rows(conn, "meeting_notes", "SELECT kind, text, owner, citations FROM meeting_notes WHERE meeting_id = ?1 ORDER BY position ASC", id, |r| {
        let cites: Value = serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_else(|_| json!([]));
        Ok(json!({ "kind": r.get::<_, String>(0)?, "text": r.get::<_, String>(1)?, "owner": r.get::<_, Option<String>>(2)?, "citations": cites }))
    })
}

fn load_notepad(conn: &Connection, id: i64) -> Result<Vec<Value>, Refusal> {
    query_table_rows(
        conn,
        "meeting_notepad",
        "SELECT at_ms, text FROM meeting_notepad WHERE meeting_id = ?1 ORDER BY at_ms ASC, id ASC",
        id,
        |r| Ok(json!({ "at_ms": r.get::<_, i64>(0)?, "text": r.get::<_, String>(1)? })),
    )
}

pub fn read_dictation_history(data_dir: &Path) -> Result<(String, Value), Refusal> {
    if !ensure_real_owned_dir(data_dir) {
        return Err(Refusal::UnsafeDataDir);
    }
    let Some(conn) = open_ro_in_dir(data_dir, "history.db", Refusal::UnsafeDataDir)? else {
        return Ok(("dictation_history".into(), json!({ "entries": [] })));
    };
    if !has_table(&conn, "transcription_history")? {
        return Ok(("dictation_history".into(), json!({ "entries": [] })));
    }
    let sql = "SELECT id, timestamp, title, COALESCE(post_processed_text, transcription_text) FROM transcription_history ORDER BY timestamp DESC, id DESC LIMIT ?1";
    let mut st = conn.prepare(sql).map_err(|_| Refusal::StoreError)?;
    let rows = st
        .query_map(params![MAX_ITEMS as i64], |r| {
            Ok(json!({ "id": r.get::<_, i64>(0)?, "timestamp": r.get::<_, i64>(1)?, "title": r.get::<_, String>(2)?, "text": r.get::<_, String>(3)? }))
        })
        .map_err(|_| Refusal::StoreError)?;
    Ok((
        "dictation_history".into(),
        json!({ "entries": rows.flatten().collect::<Vec<_>>() }),
    ))
}

#[cfg(unix)]
fn acquire_audit_lock(data_dir: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    use std::os::unix::io::AsRawFd;
    let lock_path = data_dir.join(".agent_reads.lock");
    let mut opts = OpenOptions::new();
    opts.create(true)
        .read(true)
        .write(true)
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW);
    let fh = opts.open(&lock_path)?;
    if !fh.metadata()?.is_file() {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    let _ = fh.set_permissions(fs::Permissions::from_mode(0o600));
    loop {
        // SAFETY: `fh` is a valid open file descriptor held for the duration of the lock.
        let rc = unsafe { libc::flock(fh.as_raw_fd(), libc::LOCK_EX) };
        if rc == 0 {
            return Ok(fh);
        }
        let err = io::Error::last_os_error();
        if err.kind() != io::ErrorKind::Interrupted {
            return Err(err);
        }
    }
}

fn ensure_audit_target_is_not_symlink(path: &Path) -> io::Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if meta.file_type().is_symlink() || !meta.is_file() {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
    }
    Ok(())
}

pub fn record_read(data_dir: &Path, client: &str, tool: &str, target: &str) -> io::Result<()> {
    record_read_with_kind(data_dir, client, tool, target, None)
}

pub fn record_read_with_kind(
    data_dir: &Path,
    client: &str,
    tool: &str,
    target: &str,
    kind: Option<&str>,
) -> io::Result<()> {
    if !ensure_real_owned_dir(data_dir) {
        return Err(io::Error::from(io::ErrorKind::InvalidInput));
    }
    let _ = crate::portable::make_private(data_dir);
    let path = data_dir.join("agent_reads.jsonl");
    ensure_audit_target_is_not_symlink(&path)?;
    #[cfg(unix)]
    let _lock = acquire_audit_lock(data_dir)?;
    ensure_audit_target_is_not_symlink(&path)?;

    let mut rows = load_audit_rows(data_dir);
    let clean_tool = sanitize_audit_tool(tool);
    let resolved_kind = audit_read_kind(&clean_tool, kind).to_string();
    rows.insert(
        0,
        AgentReadEntry {
            ts: Utc::now().timestamp(),
            client: sanitize_agent_name(client),
            tool: clean_tool,
            target: sanitize_audit_target(target),
            kind: Some(resolved_kind),
        },
    );
    rows.truncate(MAX_AUDIT_ROWS);

    let seq = AUDIT_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp_path = data_dir.join(format!(".agent_reads.{}.{}.tmp", std::process::id(), seq));
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    let write_res: io::Result<()> = (|| {
        let mut fh = opts.open(&tmp_path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fh.set_permissions(fs::Permissions::from_mode(0o600));
        }
        for row in rows.iter().rev() {
            writeln!(fh, "{}", serde_json::to_string(row).unwrap_or_default())?;
        }
        fh.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = ensure_audit_target_is_not_symlink(&path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    if let Err(err) = fs::rename(&tmp_path, &path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

pub(crate) fn load_audit_rows(data_dir: &Path) -> Vec<AgentReadEntry> {
    let Some(raw) = read_regular_file(&data_dir.join("agent_reads.jsonl")) else {
        return Vec::new();
    };
    let mut rows: Vec<AgentReadEntry> = raw
        .lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    rows.reverse();
    rows
}

pub fn recent_reads(data_dir: &Path) -> Vec<AgentReadEntry> {
    load_audit_rows(data_dir)
        .into_iter()
        .filter(|r| {
            !matches!(
                audit_read_kind(&r.tool, r.kind.as_deref()),
                "status" | "refused"
            )
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "meetings")]
    #[test]
    #[ignore = "requires the G2 harness and a fresh synthetic data directory"]
    fn g2_fixture_meeting_writer() {
        use crate::managers::meetings::{MeetingChannel, MeetingsStore, StoredNote};
        use std::io::Write;
        use std::path::PathBuf;
        use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

        let Some(data) = std::env::var_os("COCO_VOICE_G2_DATA_DIR") else {
            println!("g2_writer skipped: COCO_VOICE_G2_DATA_DIR is unset");
            return;
        };
        let root = std::env::temp_dir();
        let data = PathBuf::from(data);
        assert!(root.is_absolute());
        assert!(root
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("coco-voice-g2-")));
        assert_eq!(data, root.join("data"));
        assert_eq!(fs::canonicalize(&data).unwrap(), data);
        assert!(fs::symlink_metadata(data.join(".g2-fixture"))
            .unwrap()
            .is_file());
        assert_eq!(
            fs::symlink_metadata(data.join("meetings"))
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::NotFound,
        );
        let count: i64 = match std::env::var("COCO_VOICE_G2_SEGMENTS") {
            Ok(value) => value.parse().expect("G2 segment count must be an integer"),
            Err(std::env::VarError::NotPresent) => 30,
            Err(err) => panic!("invalid G2 segment count: {err}"),
        };
        assert!((1..=300).contains(&count));

        let store = MeetingsStore::open(&data).unwrap();
        let meeting = store.start_meeting("G2 fixture", "fixture").unwrap();
        let mut last = 0;
        for n in 1..=count {
            if n > 1 {
                std::thread::sleep(Duration::from_secs(1));
            }
            last = store
                .insert_segment(
                    meeting,
                    (n - 1) * 1000,
                    n * 1000,
                    MeetingChannel::Me,
                    &format!("Synthetic segment {n}."),
                )
                .unwrap();
            let inserted = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_millis();
            println!("g2_writer id={last} inserted_epoch_ms={inserted}");
            std::io::stdout().flush().unwrap();
        }

        // Ending the meeting hides its live cursor. Wait for the client's final drain.
        let ack = data.join(".g2-live-drained");
        let deadline = Instant::now() + Duration::from_secs(30);
        let expected = last.to_string();
        loop {
            match fs::read_to_string(&ack) {
                Ok(value) if value == expected => break,
                Ok(_) => (),
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => (),
                Err(err) => panic!("cannot read the G2 drain acknowledgment: {err}"),
            }
            assert!(
                Instant::now() < deadline,
                "G2 client did not drain the live cursor"
            );
            std::thread::sleep(Duration::from_millis(50));
        }

        store.finalise(meeting, false).unwrap();
        store
            .save_notes(
                meeting,
                &[StoredNote {
                    kind: "summary".into(),
                    text: "Synthetic G2 note.".into(),
                    owner: None,
                    citations: vec![last],
                }],
            )
            .unwrap();
        store.set_status(meeting, "notes_ready").unwrap();
        println!("g2_writer done meeting={meeting} segments={count}");
        std::io::stdout().flush().unwrap();
    }

    #[test]
    fn policy_defaults_off_and_audit_log_is_private_without_transcript_text() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        assert_eq!(AgentAccessPolicy::load(p), AgentAccessPolicy::default());
        let sf = p.join("settings_store.json");
        fs::write(&sf, r#"{"settings":{"agent_access_enabled":false,"agent_access_live":true,"agent_access_past":true}}"#).unwrap();
        let off = AgentAccessPolicy::load(p);
        assert!(!off.enabled && !off.live && !off.past);

        fs::write(&sf, r#"{"settings":{"agent_access_enabled":true,"agent_access_live":false,"custom_words":["Parakeet"]}}"#).unwrap();
        let sc = AgentAccessPolicy::load(p);
        assert!(sc.enabled && !sc.live && sc.past && sc.custom_words == vec!["Parakeet"]);

        record_read(p, "Local Editor", "get_meeting", "Product sync").unwrap();
        let got = recent_reads(p);
        assert_eq!(got.len(), 1);
        assert_eq!(
            (&*got[0].client, &*got[0].target),
            ("Local Editor", "Product sync")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let md = fs::metadata(p.join("agent_reads.jsonl")).unwrap();
            assert_eq!(md.permissions().mode() & 0o777, 0o600);
            let victim = p.join("victim.txt");
            fs::write(&victim, "keep-intact").unwrap();
            fs::remove_file(p.join("agent_reads.jsonl")).unwrap();
            std::os::unix::fs::symlink(&victim, p.join("agent_reads.jsonl")).unwrap();
            assert!(record_read(p, "Local Editor", "get_meeting", "Product sync").is_err());
            assert_eq!(fs::read_to_string(&victim).unwrap(), "keep-intact");
            assert!(recent_reads(p).is_empty());
        }
        fs::create_dir_all(p.join("meetings")).unwrap();
        let mc = Connection::open(p.join("meetings/meetings.db")).unwrap();
        mc.execute_batch(
            "CREATE TABLE meetings (id INTEGER PRIMARY KEY, started_at INTEGER NOT NULL, ended_at INTEGER, title TEXT NOT NULL, status TEXT NOT NULL, model_id TEXT NOT NULL, saved INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE meeting_trash (meeting_id INTEGER PRIMARY KEY, trashed_at INTEGER NOT NULL);
             INSERT INTO meetings VALUES (1, 100, 200, 'Kept sync', 'notes_ready', 'local', 0), (2, 300, 400, 'Trashed sync', 'notes_ready', 'local', 0);
             INSERT INTO meeting_trash VALUES (2, 500);",
        ).unwrap();
        let listed = read_past_list(p, "").unwrap().1;
        assert_eq!(listed["meetings"].as_array().unwrap().len(), 1);
        assert_eq!(listed["meetings"][0]["id"], json!(1));
        assert_eq!(read_past_meeting(p, 2), Err(Refusal::NotFound));
    }

    #[cfg(feature = "meetings")]
    fn concurrent_live_read_fixture(duration: Duration, poll: Duration, enforce_timing: bool) {
        use crate::managers::meetings::{MeetingChannel, MeetingsStore};
        use std::sync::{mpsc, Barrier};
        use std::thread;
        use std::time::Instant;

        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let meeting = store
            .start_meeting("Concurrent fixture", "fixture")
            .unwrap();
        let start = Barrier::new(2);
        let (finish, finished) = mpsc::channel();
        let write_interval = Duration::from_millis(100).min(poll);

        let (written, observed) = thread::scope(|scope| {
            let start = &start;
            let dir = dir.path();
            let writer = scope.spawn(move || {
                let mut written = Vec::new();
                start.wait();
                let mut next = Instant::now();
                let end = next + duration;
                while Instant::now() < end {
                    let start_ms = written.len() as i64 * 100;
                    let insert_started = Instant::now();
                    let id = store
                        .insert_segment(
                            meeting,
                            start_ms,
                            start_ms + 100,
                            MeetingChannel::Others,
                            "Synthetic segment.",
                        )
                        .expect("writer returned an insert error");
                    let committed = Instant::now();
                    written.push((id, committed, committed.duration_since(insert_started)));
                    next += write_interval;
                    thread::sleep(next.min(end).saturating_duration_since(Instant::now()));
                }
                let _ = finish.send(written.len());
                written
            });
            let reader = scope.spawn(move || {
                let mut observed = Vec::new();
                let mut cursor = 0;
                let mut drain = None;
                start.wait();
                loop {
                    let (_, body) = read_live_meeting(dir, cursor).expect("live read failed");
                    assert_eq!(body["recording"], json!(true));
                    assert_eq!(body["meeting"]["id"], json!(meeting));
                    let seen_at = Instant::now();
                    let page = body["segments"].as_array().unwrap();
                    observed.extend(
                        page.iter()
                            .map(|row| (row["id"].as_i64().unwrap(), seen_at)),
                    );
                    cursor = body["next_after_segment_id"].as_i64().unwrap();

                    if drain.is_none() {
                        match finished.try_recv() {
                            Ok(expected) => {
                                drain = Some((expected, Instant::now() + Duration::from_secs(5)));
                            }
                            Err(mpsc::TryRecvError::Disconnected) => {
                                panic!("writer did not finish")
                            }
                            Err(mpsc::TryRecvError::Empty) => {}
                        }
                    }
                    if let Some((expected, deadline)) = drain {
                        if observed.len() >= expected {
                            break;
                        }
                        assert!(
                            Instant::now() < deadline,
                            "cursor did not drain all written ids"
                        );
                    }
                    if page.len() < MAX_ITEMS {
                        thread::sleep(poll);
                    }
                }
                observed
            });
            (writer.join().unwrap(), reader.join().unwrap())
        });

        assert!(!written.is_empty());
        let written_ids: Vec<_> = written.iter().map(|&(id, _, _)| id).collect();
        let observed_ids: Vec<_> = observed.iter().map(|&(id, _)| id).collect();
        assert_eq!(
            written_ids, observed_ids,
            "read ids differ from written ids"
        );
        assert!(observed_ids.windows(2).all(|ids| ids[0] + 1 == ids[1]));

        let slowest_insert = written
            .iter()
            .map(|&(_, _, elapsed)| elapsed)
            .max()
            .unwrap();
        let slowest_visibility = written
            .iter()
            .zip(&observed)
            .map(|(&(_, committed, _), &(_, seen))| seen.saturating_duration_since(committed))
            .max()
            .unwrap();
        println!(
            "segments: {}; slowest visibility: {:?}; slowest insert: {:?}; busy-retry count: not observable",
            written.len(),
            slowest_visibility,
            slowest_insert
        );
        if enforce_timing {
            assert!(slowest_visibility <= Duration::from_secs(2));
            assert!(slowest_insert < Duration::from_millis(250));
        }
    }

    #[cfg(feature = "meetings")]
    #[test]
    fn live_read_keeps_pace_with_concurrent_production_writes() {
        concurrent_live_read_fixture(Duration::from_secs(10), Duration::from_millis(200), false);
    }

    #[cfg(feature = "meetings")]
    #[test]
    #[ignore = "10-minute concurrent SQLite soak"]
    fn live_read_concurrent_production_writes_soak() {
        concurrent_live_read_fixture(Duration::from_secs(10 * 60), Duration::from_secs(1), true);
    }

    #[test]
    fn list_meetings_query_searches_beyond_newest_fifty_meetings() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::create_dir_all(p.join("meetings")).unwrap();
        let mc = Connection::open(p.join("meetings/meetings.db")).unwrap();
        mc.execute_batch(
            "CREATE TABLE meetings (id INTEGER PRIMARY KEY, started_at INTEGER NOT NULL, ended_at INTEGER, title TEXT NOT NULL, status TEXT NOT NULL, model_id TEXT NOT NULL, saved INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE meeting_segments (id INTEGER PRIMARY KEY, meeting_id INTEGER NOT NULL, start_ms INTEGER NOT NULL, end_ms INTEGER NOT NULL, channel TEXT NOT NULL, text TEXT NOT NULL);",
        )
        .unwrap();
        mc.execute(
            "INSERT INTO meetings VALUES (1, 100, 200, 'Quarter four retrospective', 'notes_ready', 'local', 0)",
            [],
        )
        .unwrap();
        for idx in 2..=60 {
            mc.execute(
                "INSERT INTO meetings VALUES (?1, ?2, ?3, ?4, 'notes_ready', 'local', 0)",
                params![
                    idx,
                    idx * 1000,
                    idx * 1000 + 500,
                    format!("Daily standup {idx}")
                ],
            )
            .unwrap();
        }
        let unfiltered = read_past_list(p, "").unwrap().1;
        assert_eq!(unfiltered["meetings"].as_array().unwrap().len(), MAX_ITEMS);
        let filtered = read_past_list(p, "retrospective").unwrap().1;
        let hits = filtered["meetings"].as_array().unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0]["id"], json!(1));
    }

    #[test]
    fn list_meetings_query_is_case_insensitive_for_non_ascii_in_transcripts_and_notes() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::create_dir_all(p.join("meetings")).unwrap();
        let mc = Connection::open(p.join("meetings/meetings.db")).unwrap();
        mc.execute_batch(
            "CREATE TABLE meetings (id INTEGER PRIMARY KEY, started_at INTEGER NOT NULL, ended_at INTEGER, title TEXT NOT NULL, status TEXT NOT NULL, model_id TEXT NOT NULL, saved INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE meeting_segments (id INTEGER PRIMARY KEY, meeting_id INTEGER NOT NULL, start_ms INTEGER NOT NULL, end_ms INTEGER NOT NULL, channel TEXT NOT NULL, text TEXT NOT NULL);
             CREATE TABLE meeting_notes (id INTEGER PRIMARY KEY, meeting_id INTEGER NOT NULL, kind TEXT NOT NULL, text TEXT NOT NULL, owner TEXT);",
        )
        .unwrap();
        mc.execute_batch(
            "INSERT INTO meetings VALUES (1, 100, 200, 'Plain title 1', 'notes_ready', 'local', 0);
             INSERT INTO meetings VALUES (2, 300, 400, 'Plain title 2', 'notes_ready', 'local', 0);
             INSERT INTO meetings VALUES (3, 500, 600, 'Plain title 3', 'notes_ready', 'local', 0);
             INSERT INTO meetings VALUES (4, 700, 800, 'Unrelated sync', 'notes_ready', 'local', 0);",
        )
        .unwrap();
        // Meeting 1: uppercase accented Latin + bad-byte blob preceding valid segment.
        mc.execute(
            "INSERT INTO meeting_segments VALUES (1, 1, 0, 1000, 'me', X'FFFE00')",
            [],
        )
        .unwrap();
        mc.execute(
            "INSERT INTO meeting_segments VALUES (2, 1, 1000, 2000, 'me', 'Planification pour ÉTÉ prochain')",
            [],
        )
        .unwrap();
        // Meeting 2: uppercase Cyrillic in notes and Greek (including ΜΕΣΑ) in transcript after a huge filler prefix.
        let huge_greek = format!("{} ΑΘΉΝΑ ΜΕΣΑ 2027", "x ".repeat(40_000));
        mc.execute(
            "INSERT INTO meeting_segments VALUES (3, 2, 0, 1000, 'others', ?1)",
            params![huge_greek],
        )
        .unwrap();
        mc.execute(
            "INSERT INTO meeting_notes VALUES (1, 2, 'summary', 'ПРИВЕТ команде на встрече', NULL)",
            [],
        )
        .unwrap();
        // Meeting 3: lowercase non-ASCII in notes, searched with uppercase query.
        mc.execute(
            "INSERT INTO meeting_notes VALUES (2, 3, 'summary', 'voyage en été à athènes', NULL)",
            [],
        )
        .unwrap();
        // Meeting 4: unrelated ASCII text with literal SQL LIKE wildcards.
        mc.execute(
            "INSERT INTO meeting_segments VALUES (4, 4, 0, 1000, 'me', 'Quarterly 50% budget_review')",
            [],
        )
        .unwrap();
        drop(mc);

        let ids_for = |q: &str| -> Vec<i64> {
            let val = read_past_list(p, q).unwrap().1;
            val["meetings"]
                .as_array()
                .unwrap()
                .iter()
                .map(|m| m["id"].as_i64().unwrap())
                .collect()
        };

        assert_eq!(ids_for("été"), vec![3, 1]);
        assert_eq!(ids_for("ÉTÉ"), vec![3, 1]);
        assert_eq!(ids_for("привет"), vec![2]);
        assert_eq!(ids_for("ПРИВЕТ"), vec![2]);
        assert_eq!(ids_for("αθήνα"), vec![2]);
        assert_eq!(ids_for("ΑΘΉΝΑ"), vec![2]);
        assert_eq!(ids_for("ΜΕΣ"), vec![2]);
        assert_eq!(ids_for("μες"), vec![2]);
        assert_eq!(ids_for("50%"), vec![4]);
        assert_eq!(ids_for("budget_review"), vec![4]);
        assert!(ids_for("%").contains(&4) && !ids_for("%").contains(&1));
    }

    #[test]
    fn audit_read_kind_maps_all_four_kinds_and_legacy_rows_deserialize() {
        assert_eq!(audit_read_kind("get_meeting", Some("notes")), "notes");
        assert_eq!(
            audit_read_kind("get_meeting_markdown", Some("notes")),
            "notes"
        );
        assert_eq!(
            audit_read_kind("get_meeting", Some("transcript")),
            "transcript"
        );
        assert_eq!(audit_read_kind("live_meeting_transcript", None), "live");
        assert_eq!(audit_read_kind("list_meetings", None), "list");
        assert_eq!(audit_read_kind("get_meeting", None), "notes");
        assert_eq!(audit_read_kind("get_meeting_markdown", None), "notes");

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::write(
            p.join("agent_reads.jsonl"),
            "{\"ts\":1700000000,\"client\":\"cursor\",\"tool\":\"get_meeting\",\"target\":\"Weekly sync\"}\n",
        )
        .unwrap();
        let rows = recent_reads(p);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].client, "cursor");
        assert_eq!(rows[0].target, "Weekly sync");
        assert_eq!(rows[0].kind, None);
        assert_eq!(
            audit_read_kind(&rows[0].tool, rows[0].kind.as_deref()),
            "notes"
        );
    }

    #[cfg(unix)]
    #[test]
    fn settings_symlink_is_refused_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        let target = p.join("real_settings.json");
        fs::write(
            &target,
            r#"{"settings":{"agent_access_enabled":true,"agent_access_live":true,"agent_access_past":true}}"#,
        )
        .unwrap();
        std::os::unix::fs::symlink(&target, p.join("settings_store.json")).unwrap();
        assert_eq!(AgentAccessPolicy::load(p), AgentAccessPolicy::default());
    }

    #[test]
    fn concurrent_record_read_stays_valid_jsonl_and_preserves_rows() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().to_path_buf();
        let mut handles = Vec::new();
        for tid in 0..4 {
            let p_clone = p.clone();
            handles.push(std::thread::spawn(move || {
                for n in 0..5 {
                    record_read_with_kind(
                        &p_clone,
                        "claude-code",
                        "get_meeting",
                        &format!("Meeting {tid}-{n}"),
                        Some("notes"),
                    )
                    .unwrap();
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        let rows = recent_reads(&p);
        assert_eq!(rows.len(), 20);
        assert!(rows.iter().all(|r| r.kind.as_deref() == Some("notes")));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let md = fs::metadata(p.join("agent_reads.jsonl")).unwrap();
            assert_eq!(md.permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn probe_errors_fail_closed_with_store_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::create_dir_all(p.join("meetings")).unwrap();
        let mc = Connection::open(p.join("meetings/meetings.db")).unwrap();
        mc.execute_batch(
            "CREATE TABLE meetings (id INTEGER PRIMARY KEY, started_at INTEGER NOT NULL, ended_at INTEGER, title TEXT NOT NULL, status TEXT NOT NULL, model_id TEXT NOT NULL, saved INTEGER NOT NULL DEFAULT 0);
             CREATE TABLE meeting_segments (id INTEGER PRIMARY KEY, meeting_id INTEGER NOT NULL, start_ms INTEGER NOT NULL, end_ms INTEGER NOT NULL, channel TEXT NOT NULL, text TEXT NOT NULL);
             CREATE TABLE meeting_notes (bad INTEGER); CREATE TABLE meeting_notepad (bad INTEGER);
             INSERT INTO meetings VALUES (1, 100, 200, 'Alpha sync', 'notes_ready', 'local', 0);
             INSERT INTO meeting_segments VALUES (1, 1, 0, 1000, 'me', 'Hello');",
        ).unwrap();
        assert_eq!(
            (read_past_list(p, "needle"), read_past_meeting(p, 1)),
            (Err(Refusal::StoreUnreadable), Err(Refusal::StoreUnreadable))
        );
        Connection::open(p.join("meetings/todos.db")).unwrap()
            .execute_batch("CREATE TABLE meeting_todos (id INTEGER PRIMARY KEY, dedup_key TEXT NOT NULL, text TEXT NOT NULL, status TEXT NOT NULL, origin_meeting_id INTEGER NOT NULL, origin_started_at INTEGER NOT NULL, origin_segment_id INTEGER NOT NULL, origin_start_ms INTEGER NOT NULL, origin_end_ms INTEGER NOT NULL);").unwrap();
        mc.execute_batch("BEGIN EXCLUSIVE; UPDATE meetings SET title = 'Locked' WHERE id = 1;")
            .unwrap();
        let assert_unreadable = || {
            for res in [
                read_live_meeting(p, 0),
                read_past_list(p, ""),
                read_past_meeting(p, 1),
                read_todos(p),
            ] {
                assert_eq!(res, Err(Refusal::StoreUnreadable));
            }
        };
        assert_unreadable();
        drop(mc);
        fs::write(p.join("meetings/meetings.db"), b"not-a-sqlite-database").unwrap();
        assert_unreadable();
    }

    #[test]
    fn audit_tool_and_target_sanitization_bounds_and_unknown_fallback() {
        assert_eq!((MAX_AUDIT_TOOL_CHARS, MAX_AUDIT_TARGET_CHARS), (64, 120));
        let raw_long = format!("custom\u{202E} café {}", "A".repeat(100));
        let chars_clean = sanitize_audit_tool_chars(&raw_long);
        assert!(
            chars_clean.len() == 64 && !chars_clean.contains('\u{202E}') && chars_clean.is_ascii()
        );
        let long_target = format!("Line1\u{202E}\n\tLine2 {}", "Z".repeat(200));
        let clean_target = sanitize_audit_target(&long_target);
        assert!(
            clean_target.chars().count() == 120
                && !clean_target.contains('\u{202E}')
                && !clean_target.contains('\n')
        );
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        record_read_with_kind(
            p,
            "Claude\u{202E} Code",
            &raw_long,
            &long_target,
            Some("refused"),
        )
        .unwrap();
        record_read_with_kind(
            p,
            "Claude Code",
            "get_meeting\u{202E}",
            "Sync",
            Some("notes"),
        )
        .unwrap();
        let rows = load_audit_rows(p);
        assert_eq!(
            (
                rows.len(),
                rows[0].tool.as_str(),
                rows[1].tool.as_str(),
                rows[1].kind.as_deref()
            ),
            (2, "get_meeting", "unknown_tool", Some("refused"))
        );
        assert_eq!(recent_reads(p).len(), 1);
        assert!(fs::metadata(p.join("agent_reads.jsonl")).unwrap().len() < 4096);
    }

    #[test]
    fn recent_reads_excludes_status_and_refused_while_audit_log_keeps_all_five_rows() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        record_read_with_kind(p, "Local Editor", "agent_access_status", "", Some("status"))
            .unwrap();
        record_read_with_kind(
            p,
            "Local Editor",
            "list_meetings",
            "refused: unknown_tool",
            Some("refused"),
        )
        .unwrap();
        record_read_with_kind(
            p,
            "Local Editor",
            "get_meeting",
            "Product sync",
            Some("notes"),
        )
        .unwrap();
        record_read_with_kind(
            p,
            "Local Editor",
            "live_meeting_transcript",
            "Live design review",
            Some("live"),
        )
        .unwrap();
        record_read_with_kind(p, "Local Editor", "list_todos", "todos", Some("todos")).unwrap();

        let reads = recent_reads(p);
        let raw_lines: Vec<AgentReadEntry> = fs::read_to_string(p.join("agent_reads.jsonl"))
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(raw_lines.len(), 5);
        let stored_kinds: Vec<Option<&str>> = raw_lines.iter().map(|r| r.kind.as_deref()).collect();
        assert_eq!(
            stored_kinds,
            vec![
                Some("status"),
                Some("refused"),
                Some("notes"),
                Some("live"),
                Some("todos"),
            ]
        );
        assert_eq!(reads.len(), 3);
        let visible_kinds: Vec<Option<&str>> = reads.iter().map(|r| r.kind.as_deref()).collect();
        assert_eq!(
            visible_kinds,
            vec![Some("todos"), Some("live"), Some("notes")]
        );
    }

    #[test]
    fn read_agents_can_ask_disk_override_handles_missing_valid_legacy_and_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        assert_eq!(read_agents_can_ask_disk_override(p), None);
        let sf = p.join("settings_store.json");
        for (raw, exp) in [
            (
                r#"{"settings":{"agents_can_ask_enabled":true}}"#,
                Some(true),
            ),
            (
                r#"{"settings":{"agents_can_ask_enabled":false,"agent_ask_enabled":true}}"#,
                Some(true),
            ),
            (
                r#"{"settings":{"agents_can_ask_enabled":false}}"#,
                Some(false),
            ),
            ("not-json", Some(false)),
        ] {
            fs::write(&sf, raw).unwrap();
            assert_eq!(read_agents_can_ask_disk_override(p), exp);
        }
        #[cfg(unix)]
        {
            let real = p.join("real.json");
            fs::write(&real, r#"{"settings":{"agents_can_ask_enabled":true}}"#).unwrap();
            fs::remove_file(&sf).unwrap();
            std::os::unix::fs::symlink(&real, &sf).unwrap();
            assert_eq!(read_agents_can_ask_disk_override(p), Some(false));
        }
    }

    #[test]
    fn read_todos_excludes_recording_trashed_deleted_done_and_stale_rows() {
        assert_eq!(TODOS_LOOKBACK_DAYS, 14);
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::create_dir_all(p.join("meetings")).unwrap();
        let now = Utc::now().timestamp();
        let stale = now - (TODOS_LOOKBACK_DAYS + 1) * 86_400;
        let mc = Connection::open(p.join("meetings/meetings.db")).unwrap();
        mc.execute_batch(&format!(
            "CREATE TABLE meetings (id INTEGER PRIMARY KEY, started_at INTEGER NOT NULL, ended_at INTEGER, title TEXT NOT NULL, status TEXT NOT NULL, model_id TEXT NOT NULL, saved INTEGER NOT NULL DEFAULT 0, trashed_at INTEGER);
             CREATE TABLE meeting_trash (meeting_id INTEGER PRIMARY KEY, trashed_at INTEGER NOT NULL);
             INSERT INTO meetings VALUES (1,{0},{0},'Live call','recording','local',0,NULL),(2,{0},{0},'Ended call','ended','local',0,NULL),(3,{0},{0},'Status trashed','trashed','local',0,NULL),(4,{0},{0},'Col trashed','ended','local',0,{0}),(5,{0},{0},'Table trashed','ended','local',0,NULL);
             INSERT INTO meeting_trash VALUES (5,{0});",
            now - 600
        )).unwrap();
        let tc = Connection::open(p.join("meetings/todos.db")).unwrap();
        tc.execute_batch(&format!(
            "CREATE TABLE meeting_todos (id INTEGER PRIMARY KEY, dedup_key TEXT NOT NULL, text TEXT NOT NULL, status TEXT NOT NULL, origin_meeting_id INTEGER NOT NULL, origin_started_at INTEGER NOT NULL, origin_segment_id INTEGER NOT NULL, origin_start_ms INTEGER NOT NULL, origin_end_ms INTEGER NOT NULL);
             INSERT INTO meeting_todos VALUES (1,'k1','Live','open',1,{now},1,5000,6000),(2,'k2','Send deck','open',2,{now},1,65000,66000),(3,'k3','Done','done',2,{now},1,1000,2000),(4,'k4','Old','open',2,{stale},1,1000,2000),(5,'k5','StatusTrash','open',3,{now},1,1000,2000),(6,'k6','ColTrash','open',4,{now},1,1000,2000),(7,'k7','TableTrash','open',5,{now},1,1000,2000),(8,'k8','Del','open',99,{now},1,1000,2000);"
        )).unwrap();
        let (_, body1) = read_todos(p).unwrap();
        assert_eq!(body1["source"], json!(UNTRUSTED_SOURCE));
        let t1 = body1["todos"].as_array().unwrap();
        assert_eq!(
            (
                t1.len(),
                &t1[0]["meeting_id"],
                &t1[0]["timestamp"],
                &t1[0]["meeting_title"]
            ),
            (1, &json!(2), &json!("01:05"), &json!("Ended call"))
        );
        mc.execute(
            "UPDATE meetings SET status = 'ended', ended_at = ?1 WHERE id = 1",
            params![now],
        )
        .unwrap();
        let (_, body2) = read_todos(p).unwrap();
        let mids: Vec<i64> = body2["todos"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["meeting_id"].as_i64().unwrap())
            .collect();
        assert_eq!(mids, vec![1, 2]);
    }

    #[test]
    fn read_ask_meetings_missing_empty_and_corrupt_index_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        assert_eq!(
            read_ask_meetings(p, "   \u{202E} ", false),
            Err(Refusal::EmptyQuestion)
        );
        let (_, missing) = read_ask_meetings(p, "homepage", false).unwrap();
        assert_eq!(missing["citations"], json!([]));
        assert!(missing["message"]
            .as_str()
            .unwrap()
            .contains("Open Coco Voice once"));
        assert!(!p.join("meetings").exists());

        fs::create_dir_all(p.join("meetings")).unwrap();
        fs::write(p.join("meetings/ask_index.db"), b"not-sqlite").unwrap();
        fs::write(p.join("meetings/meetings.db"), b"not-sqlite").unwrap();
        assert_eq!(
            read_ask_meetings(p, "homepage", false),
            Err(Refusal::StoreUnreadable)
        );
    }

    #[test]
    fn read_ask_meetings_rechecks_live_trash_fresh_title_and_top_k_from_meetings_db() {
        assert_eq!(ASK_TOP_K, 5);
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::create_dir_all(p.join("meetings")).unwrap();
        let mc = Connection::open(p.join("meetings/meetings.db")).unwrap();
        mc.execute_batch(
            "CREATE TABLE meetings (id INTEGER PRIMARY KEY, started_at INTEGER NOT NULL, ended_at INTEGER, title TEXT NOT NULL, status TEXT NOT NULL, model_id TEXT NOT NULL, saved INTEGER NOT NULL DEFAULT 0, trashed_at INTEGER);
             CREATE TABLE meeting_trash (meeting_id INTEGER PRIMARY KEY, trashed_at INTEGER NOT NULL);
             CREATE TABLE meeting_segments (id INTEGER PRIMARY KEY, meeting_id INTEGER NOT NULL, start_ms INTEGER NOT NULL, end_ms INTEGER NOT NULL, channel TEXT NOT NULL, text TEXT NOT NULL);
             CREATE TABLE meeting_notes (id INTEGER PRIMARY KEY, meeting_id INTEGER NOT NULL, kind TEXT NOT NULL, text TEXT NOT NULL, owner TEXT, citations TEXT NOT NULL DEFAULT '[]', position INTEGER NOT NULL DEFAULT 0);
             INSERT INTO meetings VALUES (1,100,200,'Fresh Title','ended','local',0,NULL),(2,300,NULL,'Live Call','recording','local',0,NULL),(3,400,500,'Status Trash','trashed','local',0,NULL),(4,500,600,'Col Trash','ended','local',0,999),(5,600,700,'Table Trash','ended','local',0,NULL);
             INSERT INTO meeting_trash VALUES (5,999);
             INSERT INTO meeting_segments VALUES (10,1,1000,2000,'me','Fresh quote alpha'),(11,1,3000,4000,'me','Second alpha'),(12,1,5000,6000,'me','Third alpha'),(13,1,7000,8000,'me','Fourth alpha'),(14,1,9000,10000,'me','Fifth alpha'),(15,1,11000,12000,'me','Sixth alpha'),(20,2,1000,2000,'me','Live alpha'),(30,3,1000,2000,'me','Trash1 alpha'),(40,4,1000,2000,'me','Trash2 alpha'),(50,5,1000,2000,'me','Trash3 alpha');
             INSERT INTO meeting_notes VALUES (7,1,'summary','Fresh note alpha',NULL,'[]',0);",
        ).unwrap();
        let ic = Connection::open(p.join("meetings/ask_index.db")).unwrap();
        ic.execute_batch(
            "CREATE TABLE ask_docs (doc_id INTEGER PRIMARY KEY, meeting_id INTEGER NOT NULL, segment_id INTEGER NOT NULL, start_ms INTEGER NOT NULL, end_ms INTEGER NOT NULL, channel TEXT NOT NULL, text TEXT NOT NULL, token_len INTEGER NOT NULL);
             CREATE TABLE ask_terms (term TEXT NOT NULL, doc_id INTEGER NOT NULL, tf INTEGER NOT NULL, PRIMARY KEY (term, doc_id));
             INSERT INTO ask_docs VALUES (1,1,10,1000,2000,'me','Stale index text',3),(2,1,-7,0,0,'notes','Stale note text',3),(3,1,11,3000,4000,'me','s2',2),(4,1,12,5000,6000,'me','s3',2),(5,1,13,7000,8000,'me','s4',2),(6,1,14,9000,10000,'me','s5',2),(7,1,15,11000,12000,'me','s6',2),(8,2,20,1000,2000,'me','live',2),(9,3,30,1000,2000,'me','t1',2),(10,4,40,1000,2000,'me','t2',2),(11,5,50,1000,2000,'me','t3',2),(12,99,990,1000,2000,'me','ghost',2);
             INSERT INTO ask_terms VALUES ('alpha',1,3),('alpha',2,2),('alpha',3,1),('alpha',4,1),('alpha',5,1),('alpha',6,1),('alpha',7,1),('alpha',8,4),('alpha',9,4),('alpha',10,4),('alpha',11,4),('alpha',12,4);",
        ).unwrap();

        let before_idx = fs::read(p.join("meetings/ask_index.db")).unwrap();
        let before_mdb = fs::read(p.join("meetings/meetings.db")).unwrap();
        let (_, past_only) = read_ask_meetings(p, "alpha", false).unwrap();
        let cites = past_only["citations"].as_array().unwrap();
        assert_eq!(cites.len(), 5);
        assert!(cites.iter().all(|c| c["meeting_id"] == json!(1)));
        assert_eq!(cites[0]["meeting_title"], json!("Fresh Title"));
        assert_eq!(cites[0]["quote"], json!("Fresh quote alpha"));
        assert_eq!(cites[1]["segment_id"], json!(-7));
        assert_eq!(cites[1]["quote"], json!("Fresh note alpha"));

        let (_, with_live) = read_ask_meetings(p, "alpha", true).unwrap();
        let live_cites = with_live["citations"].as_array().unwrap();
        assert_eq!(live_cites[0]["meeting_id"], json!(2));
        assert_eq!(live_cites[0]["quote"], json!("Live alpha"));
        assert_eq!(
            fs::read(p.join("meetings/ask_index.db")).unwrap(),
            before_idx
        );
        assert_eq!(
            fs::read(p.join("meetings/meetings.db")).unwrap(),
            before_mdb
        );
    }

    #[test]
    fn r2_date_only_today_in_non_utc_zones_and_exclusive_datetime_to() {
        use chrono::FixedOffset;
        assert_eq!(MAX_PAGE_ESCAPED_BYTES, 56_000);
        assert_eq!(MAX_LIST_TITLE_CHARS, 1_000);
        let clipped = clip_list_title("é".repeat(1_050));
        assert_eq!(clipped.chars().count(), 1_000);

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::create_dir_all(p.join("meetings")).unwrap();
        let mc = Connection::open(p.join("meetings/meetings.db")).unwrap();
        mc.execute_batch(
            "CREATE TABLE meetings (
                id INTEGER PRIMARY KEY,
                started_at INTEGER NOT NULL,
                ended_at INTEGER,
                title TEXT NOT NULL,
                status TEXT NOT NULL,
                model_id TEXT NOT NULL,
                saved INTEGER NOT NULL DEFAULT 0,
                rev INTEGER NOT NULL DEFAULT 1,
                updated_at INTEGER,
                calendar_event_id TEXT
             );
             CREATE TABLE meeting_rev (id INTEGER PRIMARY KEY CHECK (id = 1), rev INTEGER NOT NULL, instance_id TEXT NOT NULL);
             INSERT INTO meeting_rev VALUES (1, 1, '0123456789abcdef0123456789abcdef');
             CREATE TABLE meeting_tombstones (meeting_id INTEGER PRIMARY KEY, rev INTEGER NOT NULL, deleted_at_ms INTEGER NOT NULL);",
        )
        .unwrap();

        // In -05:00 (EST), local day 2026-12-02 spans:
        //   2026-12-02T00:00:00-05:00 = 2026-12-02T05:00:00Z = 1796187600
        //   2026-12-02T23:59:59-05:00 = 2026-12-03T04:59:59Z = 1796273999
        let est = FixedOffset::west_opt(5 * 3600).unwrap();
        let start_of_day = chrono::DateTime::parse_from_rfc3339("2026-12-02T00:00:00-05:00")
            .unwrap()
            .timestamp();
        let late_evening = chrono::DateTime::parse_from_rfc3339("2026-12-02T21:30:00-05:00")
            .unwrap()
            .timestamp();
        let end_of_day = chrono::DateTime::parse_from_rfc3339("2026-12-02T23:59:59-05:00")
            .unwrap()
            .timestamp();
        let prev_night = start_of_day - 1; // 2026-12-01T23:59:59-05:00 (already 2026-12-02 in UTC!)
        let next_morning = end_of_day + 1; // 2026-12-03T00:00:00-05:00

        for (id, ts, title) in [
            (1i64, prev_night, "Yesterday 23:59 EST"),
            (2, start_of_day, "Today 00:00 EST"),
            (3, late_evening, "Today 21:30 EST (next UTC day)"),
            (4, end_of_day, "Today 23:59:59 EST"),
            (5, next_morning, "Tomorrow 00:00 EST"),
        ] {
            mc.execute(
                "INSERT INTO meetings (id, started_at, ended_at, title, status, model_id, saved, rev, updated_at, calendar_event_id)
                 VALUES (?1, ?2, ?3, ?4, 'notes_ready', 'local', 0, 1, ?5, NULL)",
                params![id, ts, ts + 600, title, (ts + 600) * 1000],
            )
            .unwrap();
        }

        let (_, est_today) =
            read_list_meetings_in_tz(p, &json!({"from": "2026-12-02", "to": "2026-12-02"}), &est)
                .unwrap();
        let est_ids: Vec<i64> = est_today["meetings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_i64().unwrap())
            .collect();
        assert_eq!(est_ids, vec![4, 3, 2]);
        assert!(est_today["meetings"][0]["updated_at"]
            .as_str()
            .unwrap()
            .ends_with("-05:00"));
        assert_eq!(est_today["meetings"][0]["calendar_event_id"], Value::Null);

        // Also verify +05:30 (IST) across the opposite UTC boundary:
        let ist = FixedOffset::east_opt(5 * 3600 + 1800).unwrap();
        let (_, ist_today) =
            read_list_meetings_in_tz(p, &json!({"from": "2026-12-02", "to": "2026-12-02"}), &ist)
                .unwrap();
        // In +05:30, 2026-12-02 local ends at 2026-12-02T18:30:00Z, so `late_evening` (02:30Z Dec 3) is Dec 3 IST!
        let ist_ids: Vec<i64> = ist_today["meetings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_i64().unwrap())
            .collect();
        assert_eq!(ist_ids, vec![2, 1]);
        assert!(ist_today["meetings"][0]["updated_at"]
            .as_str()
            .unwrap()
            .ends_with("+05:30"));

        // Datetime `from` is inclusive, while datetime `to` is exclusive:
        let (_, dt_win) = read_list_meetings_in_tz(
            p,
            &json!({
                "from": "2026-12-02T00:00:00-05:00",
                "to": "2026-12-02T21:30:00-05:00"
            }),
            &est,
        )
        .unwrap();
        let dt_ids: Vec<i64> = dt_win["meetings"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["id"].as_i64().unwrap())
            .collect();
        assert_eq!(dt_ids, vec![2], "datetime `to` must be exclusive");
    }

    #[cfg(feature = "meetings")]
    #[test]
    fn m8_live_and_list_payloads_omit_internal_transcription_state() {
        use crate::managers::meetings::{MeetingChannel, MeetingsStore};

        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let past_id = store.start_meeting("Past fixture", "parakeet").unwrap();
        store
            .insert_failed_segment(past_id, 0, 1000, MeetingChannel::Me)
            .unwrap();
        store.finalise(past_id, false).unwrap();
        let live_id = store.start_meeting("Live fixture", "parakeet").unwrap();
        let segment_id = store
            .insert_segment(live_id, 0, 1000, MeetingChannel::Me, "Fixture speech")
            .unwrap();

        let (_, live) = read_live_meeting(dir.path(), 0).unwrap();
        assert_eq!(live["recording"], true);
        assert_eq!(live["meeting"]["id"].as_i64(), Some(live_id));
        assert_eq!(live["segments"][0]["id"].as_i64(), Some(segment_id));
        let (_, list) = read_list_meetings(dir.path(), &json!({})).unwrap();
        assert_eq!(list["meetings"][0]["id"].as_i64(), Some(past_id));
        for payload in [live, list] {
            let json = serde_json::to_string(&payload).unwrap();
            assert!(!json.contains("\"transcription_state\":"));
        }
    }

    #[test]
    fn r2_v7_update_pending_and_corrupt_row_decode_fail_closed() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path();
        fs::create_dir_all(p.join("meetings")).unwrap();
        let mc = Connection::open(p.join("meetings/meetings.db")).unwrap();
        mc.execute_batch(
            "CREATE TABLE meetings (
                id INTEGER PRIMARY KEY,
                started_at INTEGER NOT NULL,
                ended_at INTEGER,
                title TEXT NOT NULL,
                status TEXT NOT NULL,
                model_id TEXT NOT NULL,
                saved INTEGER NOT NULL DEFAULT 0
             );
             INSERT INTO meetings VALUES (1, 1700000100, 1700000700, 'Legacy v7 row', 'notes_ready', 'local', 0);",
        )
        .unwrap();

        // v7 DB refuses changes_since with exact update_pending message, while list mode still works with sync_token=null.
        assert_eq!(
            read_list_meetings(p, &json!({"changes_since": "start"})),
            Err(Refusal::UpdatePending)
        );
        let (_, v7_list) = read_list_meetings(p, &json!({})).unwrap();
        assert_eq!(v7_list["meetings"].as_array().unwrap().len(), 1);
        assert_eq!(v7_list["sync_token"], Value::Null);

        // Corrupt dynamic-typed column value must fail closed instead of silently skipping via flatten().
        mc.execute(
            "INSERT INTO meetings VALUES (2, 'not-an-integer', NULL, 'Bad row', 'notes_ready', 'local', 0)",
            [],
        )
        .unwrap();
        assert_eq!(
            read_list_meetings(p, &json!({})),
            Err(Refusal::StoreUnreadable)
        );
    }

    #[test]
    fn read_past_meeting_markdown_rejects_bad_cursors_and_recording_or_trashed_meetings() {
        for bad in [
            "",
            "-1.0123456789abcdef",
            "abc",
            " 10.0123456789abcdef",
            "+5.0123456789abcdef",
            "0",
            "100",
            "100.",
            ".0123456789abcdef",
            "100.0123456789abcde",
            "100.0123456789abcdef0",
            "100.0123456789ABCDEF",
            "100.0123456789abcdeg",
            "100.01234567.89abcdef",
            "999999999999999999999999999.0123456789abcdef",
        ] {
            assert_eq!(
                parse_markdown_cursor(Some(bad)),
                Err(Refusal::InvalidCursor),
                "cursor={bad:?}"
            );
        }
        assert_eq!(parse_markdown_cursor(None), Ok((0, None)));
        assert_eq!(
            parse_markdown_cursor(Some("0.0123456789abcdef")),
            Ok((0, Some("0123456789abcdef")))
        );

        #[cfg(feature = "meetings")]
        {
            assert_eq!(MARKDOWN_RPC_LINE_BUDGET, 56_000);
            let dir = tempfile::tempdir().unwrap();
            let p = dir.path();
            assert_eq!(
                read_past_meeting_markdown(p, 1, None),
                Err(Refusal::NotFound)
            );
            fs::create_dir_all(p.join("meetings")).unwrap();
            let mc = Connection::open(p.join("meetings/meetings.db")).unwrap();
            mc.execute_batch(
                "CREATE TABLE meetings (id INTEGER PRIMARY KEY, started_at INTEGER NOT NULL, ended_at INTEGER, title TEXT NOT NULL, status TEXT NOT NULL, model_id TEXT NOT NULL, saved INTEGER NOT NULL DEFAULT 0);
                 CREATE TABLE meeting_trash (meeting_id INTEGER PRIMARY KEY, trashed_at INTEGER NOT NULL);
                 INSERT INTO meetings VALUES (1, 100, NULL, 'Live call', 'recording', 'local', 0), (2, 200, 300, 'Trashed call', 'notes_ready', 'local', 0);
                 INSERT INTO meeting_trash VALUES (2, 400);",
            )
            .unwrap();
            assert_eq!(
                read_past_meeting_markdown(p, 1, None),
                Err(Refusal::MeetingIsLive)
            );
            assert_eq!(
                read_past_meeting_markdown(p, 2, None),
                Err(Refusal::NotFound)
            );
        }
    }
}

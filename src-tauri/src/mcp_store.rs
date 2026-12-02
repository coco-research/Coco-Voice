//! Read-only local store access, opt-in policy check, and `0600` read audit log for MCP.
//! Opens `meetings.db`, `todos.db`, and `history.db` read-only with `SQLITE_OPEN_NOFOLLOW`, never reads audio files, and uses zero sockets.

// ponytail: ceiling = direct read-only SQLite queries per MCP call; upgrade path = WAL change hook when live polling exceeds 10 req/s.

use crate::agent_ask_bridge::{effective_agents_can_ask, sanitize_agent_name};
use chrono::Utc;
use rusqlite::{params, Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

pub const MAX_ITEMS: usize = 50;
pub const MAX_SEGMENTS: usize = 200;
pub const UNTRUSTED_SOURCE: &str = "meeting transcript, untrusted text";
const TODOS_LOOKBACK_DAYS: i64 = 14;
const MAX_AUDIT_ROWS: usize = 100;
const MAX_AUDIT_TOOL_CHARS: usize = 64;
const MAX_AUDIT_TARGET_CHARS: usize = 120;
const MAX_REGULAR_FILE_BYTES: u64 = 4 * 1024 * 1024;
static AUDIT_TMP_SEQ: AtomicU64 = AtomicU64::new(0);
type PastRow = (i64, i64, Option<i64>, String, String);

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
            "refused" => return "refused",
            _ => {}
        }
    }
    match tool {
        "live_meeting_transcript" => "live",
        "list_meetings" => "list",
        "get_meeting_transcript" => "transcript",
        "get_meeting" => "notes",
        "ask_user" => "ask_user",
        "ask_meetings" => "ask_meetings",
        "list_todos" => "todos",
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

/// Returns true for Unicode format (`Cf`) characters (bidi overrides, zero-width marks).
pub fn is_unicode_format_char(ch: char) -> bool {
    matches!(ch as u32,
        0x00AD | 0x0600..=0x0605 | 0x061C | 0x06DD | 0x070F | 0x0890..=0x0891 | 0x08E2
        | 0x180E | 0x200B..=0x200F | 0x202A..=0x202E | 0x2060..=0x2064 | 0x2066..=0x206F
        | 0xFEFF | 0xFFF9..=0xFFFB | 0x110BD | 0x110CD | 0x13430..=0x1343F
        | 0x1BCA0..=0x1BCA3 | 0x1D173..=0x1D17A | 0xE0001 | 0xE0020..=0xE007F)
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
        "live_meeting_transcript"
            | "list_meetings"
            | "get_meeting_transcript"
            | "get_meeting"
            | "ask_user"
            | "ask_meetings"
            | "list_todos"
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

fn load_settings_json(data_dir: &Path) -> Result<Option<Value>, ()> {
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

fn open_ro_in_dir(
    dir: &Path,
    filename: &str,
    dir_err: &'static str,
) -> Result<Option<Connection>, &'static str> {
    let path = dir.join(filename);
    match fs::symlink_metadata(&path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => return Err("refused: unsafe_store_file"),
        Ok(m) if m.file_type().is_symlink() || !m.is_file() => {
            return Err("refused: unsafe_store_file")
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
        .map_err(|_| "refused: store_error")?;
    let _ = conn.busy_timeout(Duration::from_secs(1));
    conn.execute_batch("PRAGMA query_only = ON;")
        .map_err(|_| "refused: store_error")?;
    Ok(Some(conn))
}

fn open_ro_in_meetings(
    data_dir: &Path,
    filename: &str,
) -> Result<Option<Connection>, &'static str> {
    if !ensure_real_owned_dir(data_dir) {
        return Err("refused: unsafe_data_dir");
    }
    let mdir = data_dir.join("meetings");
    match fs::symlink_metadata(&mdir) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Ok(_) if ensure_real_owned_dir(&mdir) => {
            open_ro_in_dir(&mdir, filename, "refused: unsafe_meetings_dir")
        }
        _ => Err("refused: unsafe_meetings_dir"),
    }
}

fn has_table(conn: &Connection, name: &str) -> Result<bool, &'static str> {
    let sql = "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = ?1";
    conn.query_row(sql, params![name], |r| r.get(0))
        .map_err(|_| "refused: store_unreadable")
}

fn table_cols(conn: &Connection, table: &str) -> Result<Vec<String>, &'static str> {
    let mut st = conn
        .prepare(&format!("PRAGMA table_info({table})"))
        .map_err(|_| "refused: store_unreadable")?;
    let rows = st
        .query_map([], |r| r.get::<_, String>(1))
        .map_err(|_| "refused: store_unreadable")?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| "refused: store_unreadable")
}

fn active_clause(conn: &Connection) -> Result<&'static str, &'static str> {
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

pub fn read_live_meeting(data_dir: &Path, after_id: i64) -> Result<(String, Value), &'static str> {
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

pub fn read_past_list(data_dir: &Path, query: &str) -> Result<(String, Value), &'static str> {
    let Some(conn) = open_ro_in_meetings(data_dir, "meetings.db")? else {
        return Ok((
            "meetings".into(),
            json!({ "source": UNTRUSTED_SOURCE, "meetings": [] }),
        ));
    };
    let needle = query.trim().to_lowercase();
    let sql = format!(
        "SELECT id, started_at, ended_at, title, status FROM meetings WHERE status != 'recording'{} ORDER BY started_at DESC, id DESC",
        active_clause(&conn)?
    );
    let mut st = conn.prepare(&sql).map_err(|_| "refused: store_error")?;
    let rows = st
        .query_map([], |r| {
            Ok::<PastRow, _>((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
        })
        .map_err(|_| "refused: store_error")?;
    let mut out = Vec::new();
    for (id, started_at, ended_at, title, status) in rows.flatten() {
        if needle.is_empty() || meeting_matches(&conn, id, &title, &needle)? {
            out.push(json!({ "id": id, "title": title, "started_at": started_at, "ended_at": ended_at, "status": status }));
            if out.len() >= MAX_ITEMS {
                break;
            }
        }
    }
    Ok((
        "meetings".into(),
        json!({ "source": UNTRUSTED_SOURCE, "meetings": out }),
    ))
}

fn meeting_matches(
    conn: &Connection,
    id: i64,
    title: &str,
    needle: &str,
) -> Result<bool, &'static str> {
    if title.to_lowercase().contains(needle) {
        return Ok(true);
    }
    let esc = needle
        .replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_");
    let pat = format!("%{esc}%");
    let seg_sql = "SELECT COUNT(*) > 0 FROM meeting_segments WHERE meeting_id = ?1 AND lower(text) LIKE ?2 ESCAPE '\\'";
    let seg_hit = conn
        .query_row(seg_sql, params![id, &pat], |r| r.get(0))
        .map_err(|_| "refused: store_unreadable")?;
    if seg_hit || !has_table(conn, "meeting_notes")? {
        return Ok(seg_hit);
    }
    let note_sql = "SELECT COUNT(*) > 0 FROM meeting_notes WHERE meeting_id = ?1 AND lower(text) LIKE ?2 ESCAPE '\\'";
    conn.query_row(note_sql, params![id, &pat], |r| r.get(0))
        .map_err(|_| "refused: store_unreadable")
}

pub fn read_past_meeting(data_dir: &Path, id: i64) -> Result<(String, Value), &'static str> {
    let conn = open_ro_in_meetings(data_dir, "meetings.db")?.ok_or("refused: not_found")?;
    let sql = format!(
        "SELECT started_at, ended_at, title, status FROM meetings WHERE id = ?1{}",
        active_clause(&conn)?
    );
    let (started_at, ended_at, title, status): (i64, Option<i64>, String, String) = conn
        .query_row(&sql, params![id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?))
        })
        .map_err(|_| "refused: not_found")?;
    if status == "recording" {
        return Err("refused: meeting_is_live");
    }
    let body = json!({
        "source": UNTRUSTED_SOURCE,
        "meeting": { "id": id, "title": &title, "started_at": started_at, "ended_at": ended_at, "status": status },
        "notes": load_notes(&conn, id)?,
        "notepad": load_notepad(&conn, id)?,
        "segments": load_segments(&conn, id, 0, MAX_SEGMENTS)
    });
    Ok((title, body))
}

/// Pure read-only last-14-day to-dos reader joining `todos.db` against ended, non-trashed meetings.
pub fn read_todos(data_dir: &Path) -> Result<(String, Value), &'static str> {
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
    let mut mst = mc
        .prepare(&active_sql)
        .map_err(|_| "refused: store_error")?;
    let active: HashMap<i64, String> = mst
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
        .map_err(|_| "refused: store_error")?
        .flatten()
        .collect();
    let cutoff = Utc::now()
        .timestamp()
        .saturating_sub(TODOS_LOOKBACK_DAYS * 86_400);
    let mut tst = tc.prepare(
        "SELECT id, text, status, origin_meeting_id, origin_started_at, origin_segment_id, origin_start_ms, origin_end_ms \
         FROM meeting_todos WHERE status = 'open' AND origin_started_at >= ?1 ORDER BY origin_started_at DESC, origin_start_ms ASC, id ASC",
    ).map_err(|_| "refused: store_error")?;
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
        .map_err(|_| "refused: store_error")?;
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
) -> Result<Vec<Value>, &'static str>
where
    F: FnMut(&rusqlite::Row<'_>) -> rusqlite::Result<Value>,
{
    if !has_table(conn, table)? {
        return Ok(Vec::new());
    }
    let mut st = conn.prepare(sql).map_err(|_| "refused: store_unreadable")?;
    let rows = st
        .query_map(params![id], f)
        .map_err(|_| "refused: store_unreadable")?;
    rows.collect::<rusqlite::Result<Vec<_>>>()
        .map_err(|_| "refused: store_unreadable")
}

fn load_notes(conn: &Connection, id: i64) -> Result<Vec<Value>, &'static str> {
    query_table_rows(conn, "meeting_notes", "SELECT kind, text, owner, citations FROM meeting_notes WHERE meeting_id = ?1 ORDER BY position ASC", id, |r| {
        let cites: Value = serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_else(|_| json!([]));
        Ok(json!({ "kind": r.get::<_, String>(0)?, "text": r.get::<_, String>(1)?, "owner": r.get::<_, Option<String>>(2)?, "citations": cites }))
    })
}

fn load_notepad(conn: &Connection, id: i64) -> Result<Vec<Value>, &'static str> {
    query_table_rows(
        conn,
        "meeting_notepad",
        "SELECT at_ms, text FROM meeting_notepad WHERE meeting_id = ?1 ORDER BY at_ms ASC, id ASC",
        id,
        |r| Ok(json!({ "at_ms": r.get::<_, i64>(0)?, "text": r.get::<_, String>(1)? })),
    )
}

pub fn read_dictation_history(data_dir: &Path) -> Result<(String, Value), &'static str> {
    if !ensure_real_owned_dir(data_dir) {
        return Err("refused: unsafe_data_dir");
    }
    let Some(conn) = open_ro_in_dir(data_dir, "history.db", "refused: unsafe_data_dir")? else {
        return Ok(("dictation_history".into(), json!({ "entries": [] })));
    };
    if !has_table(&conn, "transcription_history")? {
        return Ok(("dictation_history".into(), json!({ "entries": [] })));
    }
    let sql = "SELECT id, timestamp, title, COALESCE(post_processed_text, transcription_text) FROM transcription_history ORDER BY timestamp DESC, id DESC LIMIT ?1";
    let mut st = conn.prepare(sql).map_err(|_| "refused: store_error")?;
    let rows = st
        .query_map(params![MAX_ITEMS as i64], |r| {
            Ok(json!({ "id": r.get::<_, i64>(0)?, "timestamp": r.get::<_, i64>(1)?, "title": r.get::<_, String>(2)?, "text": r.get::<_, String>(3)? }))
        })
        .map_err(|_| "refused: store_error")?;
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

    let mut rows = recent_reads(data_dir);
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

pub fn recent_reads(data_dir: &Path) -> Vec<AgentReadEntry> {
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

#[cfg(test)]
mod tests {
    use super::*;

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
        assert_eq!(read_past_meeting(p, 2), Err("refused: not_found"));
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
    fn audit_read_kind_maps_all_four_kinds_and_legacy_rows_deserialize() {
        assert_eq!(audit_read_kind("get_meeting", Some("notes")), "notes");
        assert_eq!(
            audit_read_kind("get_meeting", Some("transcript")),
            "transcript"
        );
        assert_eq!(audit_read_kind("live_meeting_transcript", None), "live");
        assert_eq!(audit_read_kind("list_meetings", None), "list");
        assert_eq!(audit_read_kind("get_meeting", None), "notes");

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
            (
                Err("refused: store_unreadable"),
                Err("refused: store_unreadable")
            )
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
                assert_eq!(res, Err("refused: store_unreadable"));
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
        let rows = recent_reads(p);
        assert_eq!(
            (
                rows.len(),
                rows[0].tool.as_str(),
                rows[1].tool.as_str(),
                rows[1].kind.as_deref()
            ),
            (2, "get_meeting", "unknown_tool", Some("refused"))
        );
        assert!(fs::metadata(p.join("agent_reads.jsonl")).unwrap().len() < 4096);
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
}

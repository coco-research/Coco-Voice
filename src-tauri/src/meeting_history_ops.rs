//! Meeting history operations: soft-trash and restore, single-span deletion
//! (segments, WAV range, and citing note lines), optional transcript retention
//! timer, single-transcript search, and concurrent older-meeting reads.

#![cfg(feature = "meetings")]

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use rusqlite::{params, Connection};
use serde::Serialize;
use specta::Type;

use crate::audio_toolkit::audio::AppendWav;
pub use crate::managers::meetings::{Meeting, MeetingSegment, MeetingsStore, StoredNote};

pub const TRASH_RETENTION_DAYS: i64 = 30;
const SECS_PER_DAY: i64 = 86_400;
const WAV_HEADER_BYTES: u64 = 44;
const SAMPLES_PER_MS: u64 = 16;

fn meeting_io_locks() -> &'static Mutex<HashMap<i64, Arc<Mutex<()>>>> {
    static LOCKS: OnceLock<Mutex<HashMap<i64, Arc<Mutex<()>>>>> = OnceLock::new();
    LOCKS.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Serialize per-meeting audio/file mutations (e.g. WAV silencing vs retention cleanup).
pub fn with_meeting_io_lock<T>(meeting_id: i64, f: impl FnOnce() -> T) -> T {
    let lock = {
        let mut map = meeting_io_locks()
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Arc::clone(
            map.entry(meeting_id)
                .or_insert_with(|| Arc::new(Mutex::new(()))),
        )
    };
    let _guard = lock.lock().unwrap_or_else(PoisonError::into_inner);
    f()
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrashedMeeting {
    pub meeting: Meeting,
    pub trashed_at: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Type)]
pub struct SpanDeleteOutcome {
    pub removed_segments: usize,
    pub removed_notes: usize,
    pub wiped_audio_files: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Type)]
pub struct TranscriptMatchRange {
    pub start: usize,
    pub end: usize,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Type)]
pub struct TranscriptSearchHit {
    pub segment_id: i64,
    pub start_ms: i64,
    pub end_ms: i64,
    pub channel: String,
    pub text: String,
    pub ranges: Vec<TranscriptMatchRange>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MeetingDetail {
    pub meeting: Meeting,
    pub notes: Vec<StoredNote>,
    pub segments: Vec<MeetingSegment>,
    pub notepad: Vec<(i64, String)>,
}

fn open_conn(store: &MeetingsStore) -> Result<Connection> {
    let conn = Connection::open(store.db_path())?;
    conn.busy_timeout(Duration::from_secs(1))?;
    let _ = conn.execute_batch("PRAGMA secure_delete = ON;");
    Ok(conn)
}

fn sync_and_compact_ask_index(store: &MeetingsStore, context: &str) {
    let Some(app_data_dir) = store.db_path().parent().and_then(Path::parent) else {
        return;
    };
    crate::meeting_ask_index::sync_or_defer(app_data_dir, true, context);
}

fn like_pattern(query: &str) -> String {
    let mut out = String::with_capacity(query.len() + 2);
    out.push('%');
    for ch in query.chars() {
        if matches!(ch, '%' | '_' | '\\') {
            out.push('\\');
        }
        out.push(ch);
    }
    out.push('%');
    out
}

/// Move `id` to soft trash at `now_secs`, hiding it from normal list and search.
pub fn trash_meeting_at(store: &MeetingsStore, id: i64, now_secs: i64) -> Result<()> {
    if store.meeting(id)?.status == "recording" {
        bail!("cannot trash an actively recording meeting");
    }
    open_conn(store)?.execute(
        "INSERT INTO meeting_trash (meeting_id, deleted_at)
         VALUES (?1, ?2)
         ON CONFLICT(meeting_id) DO UPDATE SET deleted_at = excluded.deleted_at",
        params![id, now_secs],
    )?;
    Ok(())
}

/// Restore `id` from soft trash back into active meeting history.
pub fn restore_meeting(store: &MeetingsStore, id: i64) -> Result<()> {
    let removed = open_conn(store)?.execute(
        "DELETE FROM meeting_trash WHERE meeting_id = ?1",
        params![id],
    )?;
    if removed == 0 {
        bail!("meeting {id} is not in trash");
    }
    Ok(())
}

/// List meetings currently in soft trash, newest `trashed_at` first.
pub fn list_trashed_meetings(store: &MeetingsStore) -> Result<Vec<TrashedMeeting>> {
    let conn = open_conn(store)?;
    let mut stmt = conn.prepare(
        "SELECT m.id, m.started_at, m.ended_at, m.title, m.status, m.model_id, m.saved, t.deleted_at
         FROM meeting_trash t JOIN meetings m ON m.id = t.meeting_id
         ORDER BY t.deleted_at DESC, m.id DESC",
    )?;
    let rows = stmt.query_map([], |r| {
        Ok(TrashedMeeting {
            meeting: Meeting {
                id: r.get(0)?,
                started_at: r.get(1)?,
                ended_at: r.get(2)?,
                title: r.get(3)?,
                status: r.get(4)?,
                model_id: r.get(5)?,
                saved: r.get(6)?,
            },
            trashed_at: r.get(7)?,
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|err| anyhow!(err))
}

/// Permanently delete trashed meetings kept for at least 30 days.
pub fn purge_expired_trash(store: &MeetingsStore, now_secs: i64) -> Result<usize> {
    let cutoff = now_secs - TRASH_RETENTION_DAYS * SECS_PER_DAY;
    let expired: Vec<i64> = {
        let conn = open_conn(store)?;
        let mut stmt =
            conn.prepare("SELECT meeting_id FROM meeting_trash WHERE deleted_at <= ?1")?;
        let rows = stmt.query_map(params![cutoff], |r| r.get(0))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };
    for id in &expired {
        store.delete_meeting_forever(*id)?;
    }
    if !expired.is_empty() {
        store.checkpoint_and_vacuum_secure_or_defer("purge_expired_trash");
        sync_and_compact_ask_index(store, "purge_expired_trash");
    }
    Ok(expired.len())
}

fn wipe_wav_span(path: &Path, start_ms: i64, end_ms: i64) -> Result<bool> {
    if !path.exists() {
        return Ok(false);
    }
    AppendWav::open(path)?.flush()?;
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let file_len = file.metadata()?.len();
    let start_byte = WAV_HEADER_BYTES + (start_ms.max(0) as u64) * SAMPLES_PER_MS * 2;
    let end_byte = (WAV_HEADER_BYTES + (end_ms.max(0) as u64) * SAMPLES_PER_MS * 2).min(file_len);
    if file_len <= WAV_HEADER_BYTES || start_byte >= end_byte {
        return Ok(false);
    }
    file.seek(SeekFrom::Start(start_byte))?;
    let mut remaining = (end_byte - start_byte) as usize;
    let zeros = [0u8; 8192];
    while remaining > 0 {
        let step = remaining.min(zeros.len());
        file.write_all(&zeros[..step])?;
        remaining -= step;
    }
    file.sync_all()?;
    Ok(true)
}

fn prune_notes_for_deleted_segments(
    tx: &rusqlite::Transaction<'_>,
    meeting_id: i64,
    deleted_ids: &HashSet<i64>,
) -> Result<usize> {
    if deleted_ids.is_empty() {
        return Ok(0);
    }
    let mut removed_notes = 0usize;
    let mut kept: Vec<(String, String, Option<String>, String)> = Vec::new();
    {
        let mut stmt = tx.prepare(
            "SELECT kind, text, owner, citations FROM meeting_notes WHERE meeting_id = ?1 ORDER BY position",
        )?;
        let rows = stmt.query_map(params![meeting_id], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get::<_, String>(3)?))
        })?;
        for row in rows {
            let (kind, text, owner, raw_cites) = row?;
            let cites: Vec<i64> = serde_json::from_str(&raw_cites)
                .with_context(|| format!("meeting {meeting_id}: invalid citations JSON"))?;
            if cites.is_empty() {
                kept.push((kind, text, owner, raw_cites));
                continue;
            }
            let remaining: Vec<i64> = cites
                .into_iter()
                .filter(|cid| !deleted_ids.contains(cid))
                .collect();
            if remaining.is_empty() {
                removed_notes += 1;
            } else {
                let updated_json = serde_json::to_string(&remaining)?;
                kept.push((kind, text, owner, updated_json));
            }
        }
    }
    tx.execute(
        "DELETE FROM meeting_notes WHERE meeting_id = ?1",
        params![meeting_id],
    )?;
    for (pos, (kind, text, owner, cites)) in kept.iter().enumerate() {
        tx.execute(
            "INSERT INTO meeting_notes (meeting_id, kind, text, owner, citations, position)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![meeting_id, kind, text, owner.as_deref(), cites, pos as i64],
        )?;
    }
    Ok(removed_notes)
}

fn has_left_out_table(tx: &rusqlite::Transaction<'_>) -> bool {
    tx.query_row(
        "SELECT COUNT(*) > 0 FROM sqlite_master WHERE type = 'table' AND name = 'meeting_left_out'",
        [],
        |r| r.get(0),
    )
    .unwrap_or(false)
}

/// Delete overlapping transcript segments in `[start_ms, end_ms)`, wipe their
/// WAV audio range under the per-meeting lock, prune note citations (dropping
/// a note only when all its sources were deleted), remove overlapping left-out
/// rows, and securely checkpoint/vacuum `meetings.db` and `ask_index.db`.
pub fn delete_transcript_span(
    store: &MeetingsStore,
    meeting_id: i64,
    start_ms: i64,
    end_ms: i64,
) -> Result<SpanDeleteOutcome> {
    if start_ms < 0 || end_ms <= start_ms {
        bail!("invalid transcript span [{start_ms}, {end_ms})");
    }
    if store.meeting(meeting_id)?.status == "recording" {
        bail!("cannot delete a span from an actively recording meeting");
    }
    let (removed_segments, removed_notes) = {
        let mut conn = open_conn(store)?;
        let tx = conn.transaction()?;
        let deleted_ids: HashSet<i64> = {
            let mut stmt = tx.prepare(
                "SELECT id FROM meeting_segments WHERE meeting_id = ?1 AND end_ms > ?2 AND start_ms < ?3",
            )?;
            let rows = stmt.query_map(params![meeting_id, start_ms, end_ms], |r| r.get(0))?;
            rows.collect::<std::result::Result<HashSet<_>, _>>()?
        };
        let removed_segments = tx.execute(
            "DELETE FROM meeting_segments WHERE meeting_id = ?1 AND end_ms > ?2 AND start_ms < ?3",
            params![meeting_id, start_ms, end_ms],
        )?;
        let removed_notes = prune_notes_for_deleted_segments(&tx, meeting_id, &deleted_ids)?;
        if has_left_out_table(&tx) {
            let _ = tx.execute(
                "DELETE FROM meeting_left_out WHERE meeting_id = ?1 AND end_ms > ?2 AND start_ms < ?3",
                params![meeting_id, start_ms, end_ms],
            );
        }
        tx.commit()?;
        (removed_segments, removed_notes)
    };

    store.checkpoint_and_vacuum_secure_or_defer("delete_transcript_span");
    sync_and_compact_ask_index(store, "delete_transcript_span");

    let wiped_audio_files = with_meeting_io_lock(meeting_id, || -> Result<usize> {
        let mut wiped = 0usize;
        if let Some(meetings_dir) = store.db_path().parent() {
            let dir = meetings_dir.join(meeting_id.to_string());
            for name in ["mic.wav", "system.wav"] {
                if wipe_wav_span(&dir.join(name), start_ms, end_ms)? {
                    wiped += 1;
                }
            }
        }
        Ok(wiped)
    })?;
    Ok(SpanDeleteOutcome {
        removed_segments,
        removed_notes,
        wiped_audio_files,
    })
}

/// Delete specific transcript segments by ID, wiping each segment's audio span,
/// pruning note citations, and compacting both DBs securely.
pub fn delete_transcript_segments_by_ids(
    store: &MeetingsStore,
    meeting_id: i64,
    segment_ids: &[i64],
) -> Result<SpanDeleteOutcome> {
    if segment_ids.is_empty() {
        return Ok(SpanDeleteOutcome {
            removed_segments: 0,
            removed_notes: 0,
            wiped_audio_files: 0,
        });
    }
    if store.meeting(meeting_id)?.status == "recording" {
        bail!("cannot delete segments from an actively recording meeting");
    }
    let id_set: HashSet<i64> = segment_ids.iter().copied().collect();
    let mut spans: Vec<(i64, i64)> = Vec::new();
    let (removed_segments, removed_notes) = {
        let mut conn = open_conn(store)?;
        let tx = conn.transaction()?;
        {
            let mut stmt = tx.prepare(
                "SELECT id, start_ms, end_ms FROM meeting_segments WHERE meeting_id = ?1",
            )?;
            let rows = stmt.query_map(params![meeting_id], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })?;
            for row in rows {
                let (sid, s_ms, e_ms) = row?;
                if id_set.contains(&sid) && e_ms > s_ms {
                    spans.push((s_ms, e_ms));
                }
            }
        }
        let mut removed_segments = 0usize;
        for &sid in &id_set {
            removed_segments += tx.execute(
                "DELETE FROM meeting_segments WHERE meeting_id = ?1 AND id = ?2",
                params![meeting_id, sid],
            )?;
        }
        let removed_notes = prune_notes_for_deleted_segments(&tx, meeting_id, &id_set)?;
        if has_left_out_table(&tx) {
            for &(s_ms, e_ms) in &spans {
                let _ = tx.execute(
                    "DELETE FROM meeting_left_out WHERE meeting_id = ?1 AND end_ms > ?2 AND start_ms < ?3",
                    params![meeting_id, s_ms, e_ms],
                );
            }
        }
        tx.commit()?;
        (removed_segments, removed_notes)
    };

    store.checkpoint_and_vacuum_secure_or_defer("delete_transcript_segments");
    sync_and_compact_ask_index(store, "delete_transcript_segments");

    let wiped_audio_files = with_meeting_io_lock(meeting_id, || -> Result<usize> {
        let mut wiped_files = HashSet::new();
        if let Some(meetings_dir) = store.db_path().parent() {
            let dir = meetings_dir.join(meeting_id.to_string());
            for &(s_ms, e_ms) in &spans {
                for name in ["mic.wav", "system.wav"] {
                    if wipe_wav_span(&dir.join(name), s_ms, e_ms)? {
                        wiped_files.insert(name);
                    }
                }
            }
        }
        Ok(wiped_files.len())
    })?;
    Ok(SpanDeleteOutcome {
        removed_segments,
        removed_notes,
        wiped_audio_files,
    })
}

fn retention_error_code(err: &anyhow::Error) -> &'static str {
    match err.downcast_ref::<rusqlite::Error>() {
        Some(rusqlite::Error::SqliteFailure(ffi, _)) => match ffi.code {
            rusqlite::ErrorCode::DatabaseBusy => "sqlite_busy",
            rusqlite::ErrorCode::DatabaseLocked => "sqlite_locked",
            rusqlite::ErrorCode::ReadOnly => "sqlite_readonly",
            rusqlite::ErrorCode::DiskFull => "sqlite_full",
            rusqlite::ErrorCode::SystemIoFailure => "sqlite_ioerr",
            rusqlite::ErrorCode::DatabaseCorrupt => "sqlite_corrupt",
            rusqlite::ErrorCode::CannotOpen => "sqlite_cantopen",
            rusqlite::ErrorCode::ConstraintViolation => "sqlite_constraint",
            rusqlite::ErrorCode::OperationAborted => "sqlite_abort",
            rusqlite::ErrorCode::SchemaChanged => "sqlite_schema",
            _ => "sqlite_error",
        },
        Some(_) => "sqlite_other",
        None => "retention_error",
    }
}

pub(crate) fn run_transcript_retention(app: &tauri::AppHandle, store: &MeetingsStore) {
    match crate::settings::with_transcript_timer(app, |settings| {
        apply_transcript_retention(store, chrono::Utc::now().timestamp(), settings)
    }) {
        Ok(Ok(0)) => return,
        Ok(Ok(_)) => {}
        Ok(Err(e)) => log::warn!(
            "transcript retention incomplete: {}",
            retention_error_code(&e)
        ),
        Err(code) => {
            log::warn!("transcript retention deferred: {code}");
            return;
        }
    }
    // Release the settings lock before compaction. Earlier meetings can have
    // committed even if a later meeting failed.
    store.checkpoint_and_vacuum_secure_or_defer("apply_transcript_retention");
    // Remove derived transcript copies without invoking the separate to-do purge.
    if let Some(dir) = store.db_path().parent().and_then(Path::parent) {
        if dir.join("meetings/ask_index.db").exists()
            && crate::meeting_ask_index::run_ask_store_clean(dir, true).is_err()
        {
            log::warn!("transcript index cleanup deferred to startup");
        }
    }
}

fn apply_transcript_retention(
    store: &MeetingsStore,
    now_secs: i64,
    settings: &mut crate::settings::AppSettings,
) -> Result<usize> {
    let Some(days) = settings.transcript_delete_after_days.filter(|d| *d > 0) else {
        settings.transcript_delete_enforced_since = None;
        return Ok(0);
    };
    let Some(since) = settings.transcript_delete_enforced_since.filter(|t| *t > 0) else {
        settings.transcript_delete_enforced_since = Some(now_secs);
        return Ok(0);
    };
    // max(ended_at, since) <= cutoff requires BOTH timestamps to be due.
    let cutoff = now_secs.saturating_sub(i64::from(days) * SECS_PER_DAY);
    if since > cutoff {
        return Ok(0);
    }
    let mut conn = open_conn(store)?;
    let ids: Vec<i64> = {
        let mut stmt = conn.prepare(
            "SELECT DISTINCT m.id FROM meetings m
             JOIN meeting_segments s ON s.meeting_id = m.id
             WHERE m.saved = 0 AND m.ended_at <= ?1
             AND m.status NOT IN ('recording', 'processing') ORDER BY m.id",
        )?;
        let rows = stmt.query_map(params![cutoff], |r| r.get(0))?;
        rows.collect::<std::result::Result<Vec<_>, _>>()?
    };
    let mut purged = 0;
    // ponytail: one scan per due meeting on the current unindexed meeting_id.
    // Add an index in a schema migration if large histories slow startup.
    for id in ids {
        // Recheck eligibility in the write itself. Even a trigger using RAISE(FAIL)
        // cannot leave the first few rows deleted when the transaction drops.
        let tx = conn.transaction()?;
        let removed = tx.execute(
            "DELETE FROM meeting_segments WHERE meeting_id = ?1 AND EXISTS (
                SELECT 1 FROM meetings WHERE id = ?1 AND saved = 0
                AND status IN ('transcript_ready', 'notes_ready', 'notes_failed', 'ended', 'stopped')
                AND ended_at IS NOT NULL AND typeof(ended_at) = 'integer'
                AND started_at >= 0 AND ended_at BETWEEN started_at AND ?2
             )",
            params![id, cutoff],
        )?;
        // Left-out topics describe the deleted transcript; the manual delete removes them too.
        if removed > 0 && has_left_out_table(&tx) {
            tx.execute(
                "DELETE FROM meeting_left_out WHERE meeting_id = ?1",
                params![id],
            )?;
        }
        tx.commit()?;
        if removed > 0 {
            purged += 1;
        }
    }
    Ok(purged)
}

fn fold_char(ch: char) -> char {
    match ch.to_lowercase().next().unwrap_or(ch) {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => 'a',
        'ç' | 'ć' | 'ĉ' | 'ċ' | 'č' => 'c',
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => 'e',
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' => 'i',
        'ñ' | 'ń' | 'ņ' | 'ň' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' => 'o',
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => 'u',
        'ý' | 'ÿ' | 'ŷ' => 'y',
        'ž' | 'ź' | 'ż' => 'z',
        'š' | 'ś' | 'ŝ' | 'ş' => 's',
        other => other,
    }
}

fn fold_text_with_char_offsets(input: &str) -> (Vec<char>, Vec<usize>) {
    let mut folded = Vec::with_capacity(input.chars().count());
    let mut orig_indices = Vec::with_capacity(input.chars().count());
    for (idx, ch) in input.chars().enumerate() {
        if ('\u{0300}'..='\u{036F}').contains(&ch) {
            continue;
        }
        folded.push(fold_char(ch));
        orig_indices.push(idx);
    }
    (folded, orig_indices)
}

/// Case- and accent-insensitive single-transcript search returning matching segments
/// with character match ranges (`AC-X3`).
pub fn search_meeting_transcript_matches(
    store: &MeetingsStore,
    meeting_id: i64,
    query: &str,
) -> Result<Vec<TranscriptSearchHit>> {
    store.meeting(meeting_id)?;
    let (needle, _) = fold_text_with_char_offsets(query.trim());
    if needle.is_empty() {
        return Ok(Vec::new());
    }
    let segments = store.segments(meeting_id)?;
    let mut hits = Vec::new();
    for seg in segments {
        let (hay, offsets) = fold_text_with_char_offsets(&seg.text);
        if hay.len() < needle.len() {
            continue;
        }
        let mut ranges = Vec::new();
        let mut i = 0usize;
        while i + needle.len() <= hay.len() {
            if hay[i..i + needle.len()] == needle[..] {
                let start = offsets[i];
                let end = offsets[i + needle.len() - 1] + 1;
                ranges.push(TranscriptMatchRange { start, end });
                i += needle.len();
            } else {
                i += 1;
            }
        }
        if !ranges.is_empty() {
            hits.push(TranscriptSearchHit {
                segment_id: seg.id,
                start_ms: seg.start_ms,
                end_ms: seg.end_ms,
                channel: seg.channel,
                text: seg.text,
                ranges,
            });
        }
    }
    Ok(hits)
}

/// Escaped substring search scoped strictly to a single meeting's transcript.
pub fn search_meeting_transcript(
    store: &MeetingsStore,
    meeting_id: i64,
    query: &str,
) -> Result<Vec<MeetingSegment>> {
    store.meeting(meeting_id)?;
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Ok(Vec::new());
    }
    let conn = open_conn(store)?;
    let mut stmt = conn.prepare(
        "SELECT id, meeting_id, start_ms, end_ms, channel, text
         FROM meeting_segments WHERE meeting_id = ?1 AND text LIKE ?2 ESCAPE '\\'
         ORDER BY start_ms, id",
    )?;
    let rows = stmt.query_map(params![meeting_id, like_pattern(trimmed)], |r| {
        Ok(MeetingSegment {
            id: r.get(0)?,
            meeting_id: r.get(1)?,
            start_ms: r.get(2)?,
            end_ms: r.get(3)?,
            channel: r.get(4)?,
            text: r.get(5)?,
        })
    })?;
    rows.collect::<std::result::Result<Vec<_>, _>>()
        .map_err(|err| anyhow!(err))
}

/// Read an existing meeting's notes, transcript, and notepad without disturbing
/// any active recording session.
pub fn read_meeting_detail(store: &MeetingsStore, meeting_id: i64) -> Result<MeetingDetail> {
    Ok(MeetingDetail {
        meeting: store.meeting(meeting_id)?,
        notes: store.notes(meeting_id)?,
        segments: store.segments(meeting_id)?,
        notepad: store.notepad(meeting_id)?,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use crate::audio_toolkit::read_wav_samples;
    use crate::managers::meetings::{
        meeting_is_active, set_meeting_active, test_lock, MeetingChannel,
    };

    fn seed_finalised_meeting(root: &Path, title: &str, ended_at: i64) -> (MeetingsStore, i64) {
        let store = MeetingsStore::open(root).unwrap();
        let id = store.start_meeting(title, "turbo").unwrap();
        open_conn(&store)
            .unwrap()
            .execute(
                "UPDATE meetings SET started_at = ?1, ended_at = ?2, status = 'transcript_ready' WHERE id = ?3",
                params![ended_at - 600, ended_at, id],
            )
            .unwrap();
        (store, id)
    }

    #[test]
    fn trash_hides_and_restore_brings_back_and_purges_after_30_days() {
        let dir = tempfile::tempdir().unwrap();
        let now = 1_800_000_000;
        let (store, id_a) = seed_finalised_meeting(dir.path(), "Monday standup", now);
        let (_, id_b) = seed_finalised_meeting(dir.path(), "Product sync", now + 10);

        trash_meeting_at(&store, id_a, now).unwrap();
        let visible: Vec<i64> = store
            .list_meetings()
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(visible, vec![id_b]);
        assert!(store.search_meetings("Monday").unwrap().is_empty());
        assert_eq!(list_trashed_meetings(&store).unwrap().len(), 1);

        restore_meeting(&store, id_a).unwrap();
        assert_eq!(store.list_meetings().unwrap().len(), 2);
        assert_eq!(store.search_meetings("Monday").unwrap().len(), 1);

        trash_meeting_at(&store, id_a, now).unwrap();
        assert_eq!(
            purge_expired_trash(&store, now + 29 * SECS_PER_DAY).unwrap(),
            0
        );
        assert_eq!(
            purge_expired_trash(&store, now + 30 * SECS_PER_DAY).unwrap(),
            1
        );
        assert!(store.meeting(id_a).is_err());
    }

    #[test]
    fn delete_span_removes_segments_wipes_wav_range_and_leaves_zero_dangling_citations() {
        let dir = tempfile::tempdir().unwrap();
        let (store, id) = seed_finalised_meeting(dir.path(), "Retro", 1_800_000_000);
        let s1 = store
            .insert_segment(
                id,
                0,
                1_000,
                crate::managers::meetings::MeetingChannel::Me,
                "Keep intro",
            )
            .unwrap();
        let s2 = store
            .insert_segment(
                id,
                1_000,
                2_000,
                crate::managers::meetings::MeetingChannel::Others,
                "Private span",
            )
            .unwrap();
        let s3 = store
            .insert_segment(
                id,
                2_000,
                3_000,
                crate::managers::meetings::MeetingChannel::Me,
                "Keep wrap-up",
            )
            .unwrap();
        store
            .save_notes(
                id,
                &[
                    StoredNote {
                        kind: "summary".to_string(),
                        text: "Intro summary".to_string(),
                        owner: None,
                        citations: vec![s1],
                    },
                    StoredNote {
                        kind: "decision".to_string(),
                        text: "Cited private span".to_string(),
                        owner: None,
                        citations: vec![s2],
                    },
                    StoredNote {
                        kind: "action".to_string(),
                        text: "Wrap-up action".to_string(),
                        owner: Some("Me".to_string()),
                        citations: vec![s3],
                    },
                ],
            )
            .unwrap();

        let audio_dir = dir.path().join("meetings").join(id.to_string());
        fs::create_dir_all(&audio_dir).unwrap();
        let mic_path = audio_dir.join("mic.wav");
        let mut wav = AppendWav::create(&mic_path).unwrap();
        wav.append(&vec![8_000i16; 3 * 16_000]).unwrap();
        wav.flush().unwrap();
        drop(wav);

        let out = delete_transcript_span(&store, id, 1_000, 2_000).unwrap();
        assert_eq!(out.removed_segments, 1);
        assert_eq!(out.removed_notes, 1);
        assert_eq!(out.wiped_audio_files, 1);

        let seg_ids: Vec<i64> = store
            .segments(id)
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(seg_ids, vec![s1, s3]);
        for note in store.notes(id).unwrap() {
            assert!(
                note.citations.iter().all(|cid| seg_ids.contains(cid)),
                "dangling citation in {note:?}"
            );
        }

        let samples = read_wav_samples(&mic_path).unwrap();
        assert!(samples[..16_000].iter().all(|s| s.abs() > 0.1));
        assert!(samples[16_000..32_000].iter().all(|s| *s == 0.0));
        assert!(samples[32_000..48_000].iter().all(|s| s.abs() > 0.1));
    }

    #[test]
    fn transcript_timer_defaults_off_has_no_training_switch_and_expires_old_transcripts() {
        let mut defaults = crate::settings::get_default_settings();
        assert_eq!(defaults.transcript_delete_after_days, None);
        assert_eq!(defaults.transcript_delete_enforced_since, None);
        let raw = serde_json::to_value(&defaults).unwrap();
        let obj = raw.as_object().unwrap();
        assert!(
            obj.keys()
                .all(|k| !k.to_ascii_lowercase().contains("train")),
            "unexpected training key in settings: {:?}",
            obj.keys().collect::<Vec<_>>()
        );

        let dir = tempfile::tempdir().unwrap();
        let now = 1_800_000_000;
        let (store, old_id) =
            seed_finalised_meeting(dir.path(), "Old sync", now - 10 * SECS_PER_DAY);
        let (_, recent_id) = seed_finalised_meeting(dir.path(), "Recent sync", now + 1);
        let s_old = store
            .insert_segment(
                old_id,
                0,
                1_000,
                crate::managers::meetings::MeetingChannel::Me,
                "Old words",
            )
            .unwrap();
        store
            .insert_segment(
                recent_id,
                0,
                1_000,
                crate::managers::meetings::MeetingChannel::Me,
                "New words",
            )
            .unwrap();
        store
            .save_notes(
                old_id,
                &[StoredNote {
                    kind: "summary".to_string(),
                    text: "Kept summary".to_string(),
                    owner: None,
                    citations: vec![s_old],
                }],
            )
            .unwrap();
        let left_out = crate::meeting_notes_v42::LeftOutRecord {
            kind: "small_talk".to_string(),
            start_ms: 0,
            end_ms: 1_000,
            topic: "Weekend plans".to_string(),
            reason: "Off topic".to_string(),
            segment_ids: vec![],
        };
        for id in [old_id, recent_id] {
            crate::meeting_notes_v42::save_left_out_spans(&store, id, &[left_out.clone()]).unwrap();
        }

        store.set_status(old_id, "notes_ready").unwrap();
        store.add_notepad_point(old_id, 0, "My note").unwrap();
        let audio = dir.path().join("meetings").join(old_id.to_string());
        fs::create_dir_all(&audio).unwrap();
        fs::write(audio.join("mic.wav"), b"synthetic audio").unwrap();
        let before = read_meeting_detail(&store, old_id).unwrap();
        assert_eq!(
            apply_transcript_retention(&store, now, &mut defaults).unwrap(),
            0
        );
        assert_eq!(read_meeting_detail(&store, old_id).unwrap(), before);
        assert_eq!(defaults.transcript_delete_enforced_since, None);

        // Simulate upgrading an existing enabled store with no grace timestamp.
        let mut settings: crate::settings::AppSettings =
            serde_json::from_value(serde_json::json!({"transcript_delete_after_days": 7})).unwrap();
        assert_eq!(
            apply_transcript_retention(&store, now, &mut settings).unwrap(),
            0
        );
        assert_eq!(settings.transcript_delete_enforced_since, Some(now));
        let mut settings = serde_json::from_value(serde_json::to_value(settings).unwrap()).unwrap();
        let due = now + 7 * SECS_PER_DAY;
        assert_eq!(
            apply_transcript_retention(&store, due - 1, &mut settings).unwrap(),
            0
        );
        assert_eq!(store.segments(old_id).unwrap().len(), 1);
        assert_eq!(
            apply_transcript_retention(&store, due, &mut settings).unwrap(),
            1
        );
        let reopened = MeetingsStore::open(dir.path()).unwrap();
        let after = read_meeting_detail(&reopened, old_id).unwrap();
        assert!(after.segments.is_empty());
        assert_eq!(after.meeting, before.meeting);
        assert_eq!(after.notes, before.notes);
        assert_eq!(after.notepad, before.notepad);
        assert_eq!(
            fs::read(audio.join("mic.wav")).unwrap().as_slice(),
            b"synthetic audio"
        );
        let snapshot =
            crate::meeting_pipeline::build_meeting_notes_snapshot(&reopened, None, old_id).unwrap();
        assert_eq!(snapshot.state, "ready");
        assert!(snapshot.notes_without_transcript);
        assert_eq!(snapshot.lines[0].text, "Kept summary");
        assert_eq!(snapshot.lines[0].start_ms, None);
        assert_eq!(store.segments(recent_id).unwrap().len(), 1);
        let left_out_rows = |id| {
            crate::meeting_notes_v42::load_left_out_spans(&reopened, id)
                .unwrap()
                .len()
        };
        assert_eq!((left_out_rows(old_id), left_out_rows(recent_id)), (0, 1));
        assert_eq!(
            apply_transcript_retention(&store, due, &mut settings).unwrap(),
            0
        );
        assert_eq!(
            apply_transcript_retention(&store, due + 1, &mut settings).unwrap(),
            1
        );
    }

    #[test]
    fn transcript_timer_spares_saved_imports_recordings_and_unfinished_meetings() {
        let dir = tempfile::tempdir().unwrap();
        let (store, saved) = seed_finalised_meeting(dir.path(), "Saved", 1_700_000_000);
        let (_, live) = seed_finalised_meeting(dir.path(), "Live", 1_700_000_000);
        let (_, pending) = seed_finalised_meeting(dir.path(), "Pending", 1_700_000_000);
        let (_, processing) = seed_finalised_meeting(dir.path(), "Processing", 1_700_000_000);
        let (_, due) = seed_finalised_meeting(dir.path(), "Due", 1_700_000_000);
        let conn = open_conn(&store).unwrap();
        conn.execute("UPDATE meetings SET saved = 1 WHERE id = ?1", [saved])
            .unwrap();
        store.set_status(live, "recording").unwrap(); // A stale end must not suffice.
        conn.execute(
            "UPDATE meetings SET ended_at = NULL WHERE id = ?1",
            [pending],
        )
        .unwrap();
        store.set_status(processing, "processing").unwrap();
        for id in [saved, live, pending, processing, due] {
            store
                .insert_segment(id, 0, 100, MeetingChannel::Me, "Words")
                .unwrap();
        }
        let path = dir.path().join("import.md");
        fs::write(
            &path,
            "# Import\n\n2023-11-14 22:13 UTC to 22:43 UTC\n\n## Transcript\n[00:05] Me: Imported words\n",
        )
        .unwrap();
        let imported = crate::meeting_import::import_notes_path(&store, &path, None)
            .unwrap()
            .meeting_ids[0];
        assert_eq!(store.meeting(imported).unwrap().saved, 1);
        assert_eq!(store.segments(imported).unwrap().len(), 1);
        let mut settings = crate::settings::get_default_settings();
        settings.set_transcript_delete_days(Some(7));
        settings.transcript_delete_enforced_since = Some(1_700_000_000);
        assert_eq!(
            apply_transcript_retention(&store, 1_800_000_000, &mut settings).unwrap(),
            1
        );
        assert!(store.segments(due).unwrap().is_empty());
        for id in [saved, live, pending, processing, imported] {
            assert_eq!(store.segments(id).unwrap().len(), 1);
        }
    }

    #[test]
    fn transcript_timer_reenable_starts_over_and_mid_delete_failure_rolls_back() {
        let dir = tempfile::tempdir().unwrap();
        let (store, first) = seed_finalised_meeting(dir.path(), "First", 1_700_000_000);
        let (_, id) = seed_finalised_meeting(dir.path(), "Rollback", 1_700_000_000);
        store
            .insert_segment(first, 0, 100, MeetingChannel::Me, "Earlier")
            .unwrap();
        for text in ["one", "two"] {
            store
                .insert_segment(id, 0, 100, MeetingChannel::Me, text)
                .unwrap();
        }
        let before = store.segments(id).unwrap();
        let mut settings = crate::settings::get_default_settings();
        settings.set_transcript_delete_days(Some(7));
        settings.transcript_delete_enforced_since = Some(1_700_000_000);
        settings.set_transcript_delete_days(None);
        assert_eq!(settings.transcript_delete_enforced_since, None);
        let now = 1_800_000_000;
        assert_eq!(
            apply_transcript_retention(&store, now, &mut settings).unwrap(),
            0
        );
        settings.set_transcript_delete_days(Some(7));
        assert_eq!(
            apply_transcript_retention(&store, now, &mut settings).unwrap(),
            0
        );
        assert_eq!(settings.transcript_delete_enforced_since, Some(now));
        // FAIL preserves earlier row changes unless the outer transaction rolls back.
        open_conn(&store)
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER fail_second BEFORE DELETE ON meeting_segments
             WHEN OLD.text != 'Earlier' AND
                 (SELECT COUNT(*) FROM meeting_segments WHERE meeting_id = OLD.meeting_id) = 1
             BEGIN SELECT RAISE(FAIL, 'second segment'); END;",
            )
            .unwrap();
        let err =
            apply_transcript_retention(&store, now + 7 * SECS_PER_DAY, &mut settings).unwrap_err();
        assert!(err.to_string().contains("second segment"));
        let code = retention_error_code(&err);
        assert_eq!(code, "sqlite_constraint");
        assert!(!code.contains("second segment"));
        assert_eq!(
            retention_error_code(&anyhow!("arbitrary transcript text")),
            "retention_error"
        );
        assert!(store.segments(first).unwrap().is_empty());
        assert_eq!(store.segments(id).unwrap(), before);
    }

    #[test]
    fn search_one_transcript_scopes_to_single_meeting_and_escapes_wildcards() {
        let dir = tempfile::tempdir().unwrap();
        let (store, id_a) = seed_finalised_meeting(dir.path(), "A", 1_800_000_000);
        let (_, id_b) = seed_finalised_meeting(dir.path(), "B", 1_800_000_100);
        store
            .insert_segment(
                id_a,
                0,
                1_000,
                crate::managers::meetings::MeetingChannel::Me,
                "100% ready for launch",
            )
            .unwrap();
        store
            .insert_segment(
                id_a,
                1_000,
                2_000,
                crate::managers::meetings::MeetingChannel::Others,
                "1000 items queued",
            )
            .unwrap();
        store
            .insert_segment(
                id_b,
                0,
                1_000,
                crate::managers::meetings::MeetingChannel::Me,
                "100% in another meeting",
            )
            .unwrap();

        let hits = search_meeting_transcript(&store, id_a, "100%").unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].meeting_id, id_a);
        assert!(hits[0].text.contains("100% ready"));
    }

    #[test]
    fn reading_older_meeting_during_active_recording_leaves_sample_count_rising() {
        let _guard = test_lock();
        let dir = tempfile::tempdir().unwrap();
        let (store, older_id) =
            seed_finalised_meeting(dir.path(), "Design critique", 1_800_000_000);
        let seg = store
            .insert_segment(
                older_id,
                0,
                1_000,
                crate::managers::meetings::MeetingChannel::Others,
                "Dana owns export",
            )
            .unwrap();
        store
            .save_notes(
                older_id,
                &[StoredNote {
                    kind: "action".to_string(),
                    text: "Dana owns the export flow".to_string(),
                    owner: Some("Dana".to_string()),
                    citations: vec![seg],
                }],
            )
            .unwrap();

        let active_id = store.start_meeting("Live standup", "turbo").unwrap();
        set_meeting_active(true);
        let active_dir = dir.path().join("meetings").join(active_id.to_string());
        fs::create_dir_all(&active_dir).unwrap();
        let mic_wav = active_dir.join("mic.wav");
        let mut wav = AppendWav::create(&mic_wav).unwrap();
        let frame = vec![4_000i16; 16_000];
        store.append_pcm(active_id, &mut wav, &frame).unwrap();
        wav.flush().unwrap();
        let count_before = read_wav_samples(&mic_wav).unwrap().len();

        let older = read_meeting_detail(&store, older_id).unwrap();
        assert_eq!(older.meeting.title, "Design critique");
        assert_eq!(older.notes[0].text, "Dana owns the export flow");
        assert!(meeting_is_active());

        store.append_pcm(active_id, &mut wav, &frame).unwrap();
        wav.flush().unwrap();
        set_meeting_active(false);
        let count_after = read_wav_samples(&mic_wav).unwrap().len();
        assert!(
            count_after > count_before,
            "{count_after} <= {count_before}"
        );
    }

    #[test]
    fn delete_span_scrubs_raw_db_bytes_keeps_partially_cited_notes_and_accent_search_matches() {
        let dir = tempfile::tempdir().unwrap();
        let (store, id) = seed_finalised_meeting(dir.path(), "Cafe Review", 1_800_000_000);
        let removed_phrase = "canary lantern phrase";
        let s1 = store
            .insert_segment(
                id,
                0,
                1_000,
                crate::managers::meetings::MeetingChannel::Me,
                "Meet at the Café on Tuesday",
            )
            .unwrap();
        let s2 = store
            .insert_segment(
                id,
                1_000,
                2_000,
                crate::managers::meetings::MeetingChannel::Others,
                &format!("Off the record: {removed_phrase}"),
            )
            .unwrap();
        store
            .save_notes(
                id,
                &[
                    StoredNote {
                        kind: "summary".to_string(),
                        text: "Shared summary".to_string(),
                        owner: None,
                        citations: vec![s1, s2],
                    },
                    StoredNote {
                        kind: "decision".to_string(),
                        text: format!("Only from {removed_phrase}"),
                        owner: None,
                        citations: vec![s2],
                    },
                ],
            )
            .unwrap();

        let idx = crate::meeting_ask_index::MeetingAskIndex::open(dir.path()).unwrap();
        idx.sync().unwrap();

        let accent_hits = search_meeting_transcript_matches(&store, id, "cafe").unwrap();
        assert_eq!(accent_hits.len(), 1);
        assert_eq!(accent_hits[0].segment_id, s1);
        assert_eq!(accent_hits[0].ranges.len(), 1);

        let out = delete_transcript_span(&store, id, 1_000, 2_000).unwrap();
        assert_eq!(out.removed_segments, 1);
        assert_eq!(out.removed_notes, 1);

        let remaining_notes = store.notes(id).unwrap();
        assert_eq!(remaining_notes.len(), 1);
        assert_eq!(remaining_notes[0].citations, vec![s1]);

        let needle = removed_phrase.as_bytes();
        for rel in [
            "meetings/meetings.db",
            "meetings/meetings.db-wal",
            "meetings/ask_index.db",
            "meetings/ask_index.db-wal",
        ] {
            let p = dir.path().join(rel);
            if p.exists() {
                let raw = fs::read(&p).unwrap();
                assert!(
                    !raw.windows(needle.len()).any(|w| w == needle),
                    "deleted phrase bytes remained in {rel}"
                );
            }
        }
    }
}

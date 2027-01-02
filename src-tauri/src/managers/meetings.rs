//! Meetings database, separate from dictation `history.db`.
//!
//! File: `{app_data_dir}/meetings/meetings.db`. Its migration list starts at 1.
//! WAL is turned on when the file is created so a later live view can read
//! while rows are written. A public build without the `meetings` feature does
//! not open this file and must not delete it, its `-wal` sidecar, or its WAVs.

#![cfg(feature = "meetings")]

use anyhow::{anyhow, Context, Result};
use chrono::Utc;
use log::info;
use rusqlite::{params, Connection, OpenFlags};
use rusqlite_migration::{Migrations, M};
use serde::Serialize;
use specta::Type;
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;
use tauri::AppHandle;

/// Background wake interval for retrying a deferred secure database clean.
pub const SECURE_CLEAN_RETRY_INTERVAL: Duration = Duration::from_secs(10 * 60);

/// Interval between scheduled trash purges (startup purge is unchanged).
pub const DAILY_TRASH_PURGE_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// True once at least 24 hours have elapsed since the previous daily trash purge.
pub fn should_run_daily_purge(elapsed: Duration) -> bool {
    elapsed >= DAILY_TRASH_PURGE_INTERVAL
}

// ponytail: ceiling = the pending-clean flag lives in memory per database path,
// which is safe because SQLite checkpoints and drops the WAL when the last
// connection closes on exit; upgrade path = persist a marker file beside
// meetings.db if cross-restart recovery cleans are needed.
fn pending_secure_clean_set() -> &'static Mutex<HashSet<PathBuf>> {
    static PENDING: OnceLock<Mutex<HashSet<PathBuf>>> = OnceLock::new();
    PENDING.get_or_init(|| Mutex::new(HashSet::new()))
}

/// True when any meetings store has a deferred secure clean waiting to retry.
pub fn any_secure_clean_pending() -> bool {
    let guard = pending_secure_clean_set()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    !guard.is_empty()
}

pub(crate) fn wal_checkpoint_truncate(conn: &Connection) -> Result<()> {
    let mut stmt = conn.prepare("PRAGMA wal_checkpoint(TRUNCATE);")?;
    let mut rows = stmt.query([])?;
    let mut saw_row = false;
    while let Some(row) = rows.next()? {
        saw_row = true;
        let busy: i64 = row.get(0)?;
        if busy != 0 {
            anyhow::bail!("wal checkpoint busy");
        }
    }
    if !saw_row {
        anyhow::bail!("wal checkpoint returned no status row");
    }
    Ok(())
}

/// One meeting at a time. Mute and the meeting controller read this.
static MEETING_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Whether a meeting is recording. Dictation mute checks this and returns.
pub fn meeting_is_active() -> bool {
    MEETING_ACTIVE.load(Ordering::Acquire)
}

pub fn set_meeting_active(active: bool) {
    MEETING_ACTIVE.store(active, Ordering::Release);
}

#[cfg(test)]
pub(crate) fn test_lock() -> std::sync::MutexGuard<'static, ()> {
    static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    LOCK.lock().unwrap_or_else(|err| err.into_inner())
}

use crate::audio_toolkit::audio::AppendWav;

/// Nine migrations. `rusqlite_migration` stores them as `user_version` 9.
/// A newer meetings.db is refused (`DatabaseTooFarAhead`); dictation is a
/// different file and is unaffected. The first public meetings binary has to
/// carry every migration already on disk; a later meetings migration takes the
/// next number.
static MIGRATIONS: &[M] = &[
    M::up(
        "CREATE TABLE meetings (
        id INTEGER PRIMARY KEY,
        started_at INTEGER NOT NULL,
        ended_at INTEGER,
        title TEXT NOT NULL,
        status TEXT NOT NULL,
        model_id TEXT NOT NULL,
        saved INTEGER NOT NULL DEFAULT 0
    );
    CREATE TABLE meeting_segments (
        id INTEGER PRIMARY KEY,
        meeting_id INTEGER NOT NULL,
        start_ms INTEGER NOT NULL,
        end_ms INTEGER NOT NULL,
        channel TEXT NOT NULL,
        text TEXT NOT NULL
    );",
    ),
    M::up(
        "CREATE TABLE meeting_notes (
            id INTEGER PRIMARY KEY,
            meeting_id INTEGER NOT NULL,
            kind TEXT NOT NULL,
            text TEXT NOT NULL,
            owner TEXT,
            citations TEXT NOT NULL,
            position INTEGER NOT NULL
        );
        CREATE INDEX meeting_notes_meeting ON meeting_notes(meeting_id, position);
        CREATE TABLE meeting_notepad (
            id INTEGER PRIMARY KEY,
            meeting_id INTEGER NOT NULL,
            at_ms INTEGER NOT NULL,
            text TEXT NOT NULL
        );
        CREATE INDEX meeting_notepad_meeting ON meeting_notepad(meeting_id, at_ms);",
    ),
    M::up(
        "CREATE TABLE meeting_folders (
            id INTEGER PRIMARY KEY,
            name TEXT NOT NULL UNIQUE,
            created_at INTEGER NOT NULL
        );
        CREATE TABLE meeting_templates (
            id INTEGER PRIMARY KEY,
            name TEXT NOT NULL UNIQUE,
            body TEXT NOT NULL,
            created_at INTEGER NOT NULL
        );
        ALTER TABLE meetings ADD COLUMN folder_id INTEGER;
        ALTER TABLE meetings ADD COLUMN markdown_file TEXT;
        CREATE TABLE meeting_trash (
            meeting_id INTEGER PRIMARY KEY,
            deleted_at INTEGER NOT NULL
        );",
    ),
    M::up(
        "CREATE TABLE meeting_imports (
            source_hash TEXT PRIMARY KEY,
            meeting_id INTEGER NOT NULL,
            folder TEXT NOT NULL,
            source_relpath TEXT NOT NULL,
            raw_text TEXT NOT NULL,
            imported_at INTEGER NOT NULL
        );
        CREATE INDEX meeting_imports_folder ON meeting_imports(folder, meeting_id);",
    ),
    M::up(
        "ALTER TABLE meeting_segments ADD COLUMN speaker_label TEXT NOT NULL DEFAULT '';
        CREATE TABLE IF NOT EXISTS meeting_speaker_names (
            meeting_id INTEGER NOT NULL,
            speaker_label TEXT NOT NULL,
            custom_name TEXT NOT NULL,
            PRIMARY KEY (meeting_id, speaker_label)
        );",
    ),
    M::up(
        "CREATE TABLE meeting_left_out (
            id INTEGER PRIMARY KEY,
            meeting_id INTEGER NOT NULL,
            kind TEXT NOT NULL,
            start_ms INTEGER NOT NULL,
            end_ms INTEGER NOT NULL,
            topic TEXT NOT NULL DEFAULT '',
            reason TEXT NOT NULL DEFAULT '',
            segment_ids TEXT NOT NULL DEFAULT '[]'
        );
        CREATE INDEX meeting_left_out_meeting ON meeting_left_out(meeting_id, start_ms);
        ALTER TABLE meetings ADD COLUMN template_id INTEGER;
        ALTER TABLE meetings ADD COLUMN attendees TEXT;
        ALTER TABLE meeting_folders ADD COLUMN last_template_id INTEGER;",
    ),
    M::up("ALTER TABLE meetings ADD COLUMN system_audio_silent INTEGER NOT NULL DEFAULT 0;"),
    M::up(
        "CREATE TABLE meeting_rev (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            rev INTEGER NOT NULL,
            instance_id TEXT NOT NULL
        );
        INSERT INTO meeting_rev (id, rev, instance_id)
        VALUES (1, 0, lower(hex(randomblob(16))));
        ALTER TABLE meetings ADD COLUMN rev INTEGER NOT NULL DEFAULT 0;
        ALTER TABLE meetings ADD COLUMN updated_at INTEGER;
        ALTER TABLE meetings ADD COLUMN calendar_event_id TEXT;
        CREATE TABLE meeting_tombstones (
            meeting_id INTEGER PRIMARY KEY,
            rev INTEGER NOT NULL,
            deleted_at_ms INTEGER NOT NULL
        );
        UPDATE meetings
        SET updated_at = COALESCE(ended_at, started_at) * 1000
        WHERE updated_at IS NULL;
        UPDATE meeting_rev
        SET rev = 1
        WHERE id = 1
          AND EXISTS (
              SELECT 1 FROM meetings WHERE status NOT IN ('recording', 'processing')
          );
        UPDATE meetings
        SET rev = 1
        WHERE status NOT IN ('recording', 'processing');
        CREATE INDEX meetings_rev_id ON meetings(rev, id);
        CREATE INDEX meetings_started_id ON meetings(started_at DESC, id DESC);
        CREATE INDEX meeting_tombstones_rev_id ON meeting_tombstones(rev, meeting_id);

        CREATE TRIGGER trg_meetings_clear_tombstone_ins
        AFTER INSERT ON meetings
        BEGIN
            DELETE FROM meeting_tombstones WHERE meeting_id = NEW.id;
        END;

        CREATE TRIGGER trg_meetings_rev_ins
        AFTER INSERT ON meetings
        WHEN NEW.status NOT IN ('recording', 'processing')
        BEGIN
            UPDATE meeting_rev SET rev = rev + 1 WHERE id = 1;
            UPDATE meetings
            SET rev = (SELECT rev FROM meeting_rev WHERE id = 1),
                updated_at = COALESCE(
                    NEW.updated_at,
                    CAST((julianday('now') - 2440587.5) * 86400000.0 AS INTEGER)
                )
            WHERE id = NEW.id;
        END;

        CREATE TRIGGER trg_meetings_rev_upd
        AFTER UPDATE OF title, started_at, ended_at, status, folder_id, attendees, calendar_event_id ON meetings
        WHEN NEW.status NOT IN ('recording', 'processing')
          AND (
              OLD.title IS NOT NEW.title
              OR OLD.started_at IS NOT NEW.started_at
              OR OLD.ended_at IS NOT NEW.ended_at
              OR OLD.status IS NOT NEW.status
              OR OLD.folder_id IS NOT NEW.folder_id
              OR OLD.attendees IS NOT NEW.attendees
              OR OLD.calendar_event_id IS NOT NEW.calendar_event_id
          )
        BEGIN
            UPDATE meeting_rev SET rev = rev + 1 WHERE id = 1;
            UPDATE meetings
            SET rev = (SELECT rev FROM meeting_rev WHERE id = 1),
                updated_at = CAST((julianday('now') - 2440587.5) * 86400000.0 AS INTEGER)
            WHERE id = NEW.id;
        END;

        CREATE TRIGGER trg_meetings_rev_del
        AFTER DELETE ON meetings
        WHEN OLD.rev > 0 OR OLD.status NOT IN ('recording', 'processing')
        BEGIN
            UPDATE meeting_rev SET rev = rev + 1 WHERE id = 1;
            INSERT OR REPLACE INTO meeting_tombstones (meeting_id, rev, deleted_at_ms)
            VALUES (
                OLD.id,
                (SELECT rev FROM meeting_rev WHERE id = 1),
                CAST((julianday('now') - 2440587.5) * 86400000.0 AS INTEGER)
            );
        END;

        CREATE TRIGGER trg_meeting_notes_rev_ins
        AFTER INSERT ON meeting_notes
        WHEN EXISTS (
            SELECT 1 FROM meetings
            WHERE id = NEW.meeting_id AND status NOT IN ('recording', 'processing')
        )
        BEGIN
            UPDATE meeting_rev SET rev = rev + 1 WHERE id = 1;
            UPDATE meetings
            SET rev = (SELECT rev FROM meeting_rev WHERE id = 1),
                updated_at = CAST((julianday('now') - 2440587.5) * 86400000.0 AS INTEGER)
            WHERE id = NEW.meeting_id;
        END;

        CREATE TRIGGER trg_meeting_notes_rev_del
        AFTER DELETE ON meeting_notes
        WHEN EXISTS (
            SELECT 1 FROM meetings
            WHERE id = OLD.meeting_id AND status NOT IN ('recording', 'processing')
        )
        BEGIN
            UPDATE meeting_rev SET rev = rev + 1 WHERE id = 1;
            UPDATE meetings
            SET rev = (SELECT rev FROM meeting_rev WHERE id = 1),
                updated_at = CAST((julianday('now') - 2440587.5) * 86400000.0 AS INTEGER)
            WHERE id = OLD.meeting_id;
        END;

        CREATE TRIGGER trg_meeting_notes_rev_upd
        AFTER UPDATE OF kind, text, owner, citations, position ON meeting_notes
        WHEN (
            OLD.kind IS NOT NEW.kind
            OR OLD.text IS NOT NEW.text
            OR OLD.owner IS NOT NEW.owner
            OR OLD.citations IS NOT NEW.citations
            OR OLD.position IS NOT NEW.position
        )
          AND EXISTS (
              SELECT 1 FROM meetings
              WHERE id = NEW.meeting_id AND status NOT IN ('recording', 'processing')
          )
        BEGIN
            UPDATE meeting_rev SET rev = rev + 1 WHERE id = 1;
            UPDATE meetings
            SET rev = (SELECT rev FROM meeting_rev WHERE id = 1),
                updated_at = CAST((julianday('now') - 2440587.5) * 86400000.0 AS INTEGER)
            WHERE id = NEW.meeting_id;
        END;

        CREATE TRIGGER trg_meeting_segments_rev_ins
        AFTER INSERT ON meeting_segments
        WHEN EXISTS (
            SELECT 1 FROM meetings
            WHERE id = NEW.meeting_id AND status NOT IN ('recording', 'processing')
        )
        BEGIN
            UPDATE meeting_rev SET rev = rev + 1 WHERE id = 1;
            UPDATE meetings
            SET rev = (SELECT rev FROM meeting_rev WHERE id = 1),
                updated_at = CAST((julianday('now') - 2440587.5) * 86400000.0 AS INTEGER)
            WHERE id = NEW.meeting_id;
        END;

        CREATE TRIGGER trg_meeting_segments_rev_del
        AFTER DELETE ON meeting_segments
        WHEN EXISTS (
            SELECT 1 FROM meetings
            WHERE id = OLD.meeting_id AND status NOT IN ('recording', 'processing')
        )
        BEGIN
            UPDATE meeting_rev SET rev = rev + 1 WHERE id = 1;
            UPDATE meetings
            SET rev = (SELECT rev FROM meeting_rev WHERE id = 1),
                updated_at = CAST((julianday('now') - 2440587.5) * 86400000.0 AS INTEGER)
            WHERE id = OLD.meeting_id;
        END;

        CREATE TRIGGER trg_meeting_segments_rev_upd
        AFTER UPDATE OF start_ms, end_ms, channel, text, speaker_label ON meeting_segments
        WHEN (
            OLD.start_ms IS NOT NEW.start_ms
            OR OLD.end_ms IS NOT NEW.end_ms
            OR OLD.channel IS NOT NEW.channel
            OR OLD.text IS NOT NEW.text
            OR OLD.speaker_label IS NOT NEW.speaker_label
        )
          AND EXISTS (
              SELECT 1 FROM meetings
              WHERE id = NEW.meeting_id AND status NOT IN ('recording', 'processing')
          )
        BEGIN
            UPDATE meeting_rev SET rev = rev + 1 WHERE id = 1;
            UPDATE meetings
            SET rev = (SELECT rev FROM meeting_rev WHERE id = 1),
                updated_at = CAST((julianday('now') - 2440587.5) * 86400000.0 AS INTEGER)
            WHERE id = NEW.meeting_id;
        END;

        CREATE TRIGGER trg_meeting_notepad_rev_ins
        AFTER INSERT ON meeting_notepad
        WHEN EXISTS (
            SELECT 1 FROM meetings
            WHERE id = NEW.meeting_id AND status NOT IN ('recording', 'processing')
        )
        BEGIN
            UPDATE meeting_rev SET rev = rev + 1 WHERE id = 1;
            UPDATE meetings
            SET rev = (SELECT rev FROM meeting_rev WHERE id = 1),
                updated_at = CAST((julianday('now') - 2440587.5) * 86400000.0 AS INTEGER)
            WHERE id = NEW.meeting_id;
        END;

        CREATE TRIGGER trg_meeting_notepad_rev_del
        AFTER DELETE ON meeting_notepad
        WHEN EXISTS (
            SELECT 1 FROM meetings
            WHERE id = OLD.meeting_id AND status NOT IN ('recording', 'processing')
        )
        BEGIN
            UPDATE meeting_rev SET rev = rev + 1 WHERE id = 1;
            UPDATE meetings
            SET rev = (SELECT rev FROM meeting_rev WHERE id = 1),
                updated_at = CAST((julianday('now') - 2440587.5) * 86400000.0 AS INTEGER)
            WHERE id = OLD.meeting_id;
        END;

        CREATE TRIGGER trg_meeting_notepad_rev_upd
        AFTER UPDATE OF at_ms, text ON meeting_notepad
        WHEN (OLD.at_ms IS NOT NEW.at_ms OR OLD.text IS NOT NEW.text)
          AND EXISTS (
              SELECT 1 FROM meetings
              WHERE id = NEW.meeting_id AND status NOT IN ('recording', 'processing')
          )
        BEGIN
            UPDATE meeting_rev SET rev = rev + 1 WHERE id = 1;
            UPDATE meetings
            SET rev = (SELECT rev FROM meeting_rev WHERE id = 1),
                updated_at = CAST((julianday('now') - 2440587.5) * 86400000.0 AS INTEGER)
            WHERE id = NEW.meeting_id;
        END;

        CREATE TRIGGER trg_meeting_speaker_names_rev_ins
        AFTER INSERT ON meeting_speaker_names
        WHEN EXISTS (
            SELECT 1 FROM meetings
            WHERE id = NEW.meeting_id AND status NOT IN ('recording', 'processing')
        )
        BEGIN
            UPDATE meeting_rev SET rev = rev + 1 WHERE id = 1;
            UPDATE meetings
            SET rev = (SELECT rev FROM meeting_rev WHERE id = 1),
                updated_at = CAST((julianday('now') - 2440587.5) * 86400000.0 AS INTEGER)
            WHERE id = NEW.meeting_id;
        END;

        CREATE TRIGGER trg_meeting_speaker_names_rev_del
        AFTER DELETE ON meeting_speaker_names
        WHEN EXISTS (
            SELECT 1 FROM meetings
            WHERE id = OLD.meeting_id AND status NOT IN ('recording', 'processing')
        )
        BEGIN
            UPDATE meeting_rev SET rev = rev + 1 WHERE id = 1;
            UPDATE meetings
            SET rev = (SELECT rev FROM meeting_rev WHERE id = 1),
                updated_at = CAST((julianday('now') - 2440587.5) * 86400000.0 AS INTEGER)
            WHERE id = OLD.meeting_id;
        END;

        CREATE TRIGGER trg_meeting_speaker_names_rev_upd
        AFTER UPDATE OF speaker_label, custom_name ON meeting_speaker_names
        WHEN (
            OLD.speaker_label IS NOT NEW.speaker_label
            OR OLD.custom_name IS NOT NEW.custom_name
        )
          AND EXISTS (
              SELECT 1 FROM meetings
              WHERE id = NEW.meeting_id AND status NOT IN ('recording', 'processing')
          )
        BEGIN
            UPDATE meeting_rev SET rev = rev + 1 WHERE id = 1;
            UPDATE meetings
            SET rev = (SELECT rev FROM meeting_rev WHERE id = 1),
                updated_at = CAST((julianday('now') - 2440587.5) * 86400000.0 AS INTEGER)
            WHERE id = NEW.meeting_id;
        END;

        CREATE TRIGGER trg_meeting_trash_rev_ins
        AFTER INSERT ON meeting_trash
        WHEN EXISTS (
            SELECT 1 FROM meetings
            WHERE id = NEW.meeting_id AND status NOT IN ('recording', 'processing')
        )
        BEGIN
            UPDATE meeting_rev SET rev = rev + 1 WHERE id = 1;
            UPDATE meetings
            SET rev = (SELECT rev FROM meeting_rev WHERE id = 1),
                updated_at = CAST((julianday('now') - 2440587.5) * 86400000.0 AS INTEGER)
            WHERE id = NEW.meeting_id;
        END;

        CREATE TRIGGER trg_meeting_trash_rev_del
        AFTER DELETE ON meeting_trash
        WHEN EXISTS (
            SELECT 1 FROM meetings
            WHERE id = OLD.meeting_id AND status NOT IN ('recording', 'processing')
        )
        BEGIN
            UPDATE meeting_rev SET rev = rev + 1 WHERE id = 1;
            UPDATE meetings
            SET rev = (SELECT rev FROM meeting_rev WHERE id = 1),
                updated_at = CAST((julianday('now') - 2440587.5) * 86400000.0 AS INTEGER)
            WHERE id = OLD.meeting_id;
        END;

        CREATE TRIGGER trg_meeting_folders_rev_upd
        AFTER UPDATE OF name ON meeting_folders
        WHEN OLD.name IS NOT NEW.name
          AND EXISTS (
              SELECT 1 FROM meetings
              WHERE folder_id = NEW.id AND status NOT IN ('recording', 'processing')
          )
        BEGIN
            UPDATE meeting_rev SET rev = rev + 1 WHERE id = 1;
            UPDATE meetings
            SET rev = (SELECT rev FROM meeting_rev WHERE id = 1),
                updated_at = CAST((julianday('now') - 2440587.5) * 86400000.0 AS INTEGER)
            WHERE folder_id = NEW.id
              AND status NOT IN ('recording', 'processing');
        END;",
    ),
    M::up(
        "ALTER TABLE meetings ADD COLUMN transcription_state INTEGER NOT NULL DEFAULT 0;",
    ),
];

pub const MAX_FOLDER_OR_TEMPLATE_NAME_CHARS: usize = 60;
const BACKUP_RETENTION_DAYS: u64 = 14;
// Unset means this store has observed no outcome. A success always wins over failures.
const TRANSCRIPTION_FAILED: i64 = 1;
const TRANSCRIPTION_SUCCEEDED: i64 = 2;
const RECORD_TRANSCRIPTION_OUTCOME: &str =
    "UPDATE meetings SET transcription_state = ?1 WHERE id = ?2 AND transcription_state < ?1";

fn is_migration_backup_name(base_name: &str, name: &str) -> bool {
    name.starts_with(&format!("{base_name}.pre-v")) && name.ends_with(".bak")
}

fn is_backup_tmp_name(base_name: &str, name: &str) -> bool {
    name.strip_prefix('.')
        .and_then(|rest| rest.strip_suffix(".tmp"))
        .is_some_and(|rest| is_migration_backup_name(base_name, rest))
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Type)]
pub struct MeetingFolder {
    pub id: i64,
    pub name: String,
    pub created_at: i64,
    pub last_template_id: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Type)]
pub struct MeetingTemplate {
    pub id: i64,
    pub name: String,
    pub body: String,
    pub created_at: i64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FolderFilter {
    All,
    Unfiled,
    Folder(i64),
}

fn sanitize_flat_folder_name(name: &str) -> Result<String> {
    let cleaned = name
        .replace(['/', '\\'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if cleaned.is_empty() {
        return Err(anyhow!("folder name cannot be empty"));
    }
    if cleaned.chars().count() > MAX_FOLDER_OR_TEMPLATE_NAME_CHARS {
        return Err(anyhow!(
            "folder name cannot exceed {MAX_FOLDER_OR_TEMPLATE_NAME_CHARS} characters"
        ));
    }
    Ok(cleaned)
}

fn sanitize_template_name(name: &str) -> Result<String> {
    let cleaned = name
        .replace(['/', '\\'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if cleaned.is_empty() {
        return Err(anyhow!("template name cannot be empty"));
    }
    if cleaned.chars().count() > MAX_FOLDER_OR_TEMPLATE_NAME_CHARS {
        return Err(anyhow!(
            "template name cannot exceed {MAX_FOLDER_OR_TEMPLATE_NAME_CHARS} characters"
        ));
    }
    Ok(cleaned)
}

/// `me` or `others`. The column stays text; only these two values are written.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum MeetingChannel {
    Me,
    Others,
}

impl MeetingChannel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Me => "me",
            Self::Others => "others",
        }
    }

    pub fn from_label(label: &str) -> Option<Self> {
        match label {
            "me" => Some(Self::Me),
            "others" => Some(Self::Others),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MeetingSegment {
    pub id: i64,
    pub meeting_id: i64,
    pub start_ms: i64,
    pub end_ms: i64,
    pub channel: String,
    pub text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Meeting {
    pub id: i64,
    pub started_at: i64,
    pub ended_at: Option<i64>,
    pub title: String,
    pub status: String,
    pub model_id: String,
    pub saved: i64,
}

/// One cited note line of a meeting.
///
/// `kind` is the note kind, `text` the line itself, `owner` an optional
/// person the note is attributed to, and `citations` the segment ids the
/// line is grounded in.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoredNote {
    pub kind: String,
    pub text: String,
    pub owner: Option<String>,
    pub citations: Vec<i64>,
}

/// Map one `meetings` row; shared by every `Meeting` query.
fn meeting_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Meeting> {
    Ok(Meeting {
        id: row.get(0)?,
        started_at: row.get(1)?,
        ended_at: row.get(2)?,
        title: row.get(3)?,
        status: row.get(4)?,
        model_id: row.get(5)?,
        saved: row.get(6)?,
    })
}

/// Escape `%`, `_` and `\` so the query is a plain substring, not a pattern.
fn like_pattern(query: &str) -> String {
    let mut out = String::with_capacity(query.len() + 2);
    out.push('%');
    for c in query.chars() {
        if c == '%' || c == '_' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('%');
    out
}

/// What [`MeetingsStore::delete_meeting`] managed to remove.
///
/// `Deleted` means every row and the meeting's audio directory are gone.
/// `DeletedAudioLeft` means the rows are gone but `dir` is still on disk, with
/// `error` saying why. The row deletion is final either way, so the caller must
/// tell the user about the leftover audio instead of retrying blindly.
#[cfg_attr(not(test), allow(dead_code))]
#[derive(Debug, PartialEq, Eq)]
pub enum DeleteOutcome {
    Deleted,
    DeletedAudioLeft { dir: PathBuf, error: String },
}

#[derive(Clone)]
pub struct MeetingsStore {
    db_path: PathBuf,
}

impl MeetingsStore {
    /// Open `{app_data_dir}/meetings/meetings.db`, migrate, and enable WAL.
    ///
    /// Does not sweep `recording` rows; call [`recover_unfinished`](Self::recover_unfinished)
    /// once on app startup so reopening the store during a live meeting keeps it recording.
    pub fn open(app_data_dir: &Path) -> Result<Self> {
        let meetings_dir = app_data_dir.join("meetings");
        fs::create_dir_all(&meetings_dir)?;
        let store = Self {
            db_path: meetings_dir.join("meetings.db"),
        };
        store.init()?;
        Ok(store)
    }

    /// Same as [`open`](Self::open), with the portable-aware app data dir.
    /// The meeting controller calls this; this PR only builds the store.
    #[allow(dead_code)]
    pub fn open_app(app: &AppHandle) -> Result<Self> {
        Self::open(&crate::portable::app_data_dir(app)?)
    }

    pub fn db_path(&self) -> &Path {
        &self.db_path
    }

    pub fn start_meeting(&self, title: &str, model_id: &str) -> Result<i64> {
        let conn = self.connection()?;
        let started_at = Utc::now().timestamp();
        conn.execute(
            "INSERT INTO meetings (started_at, title, status, model_id)
             VALUES (?1, ?2, 'recording', ?3)",
            params![started_at, title, model_id],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn meeting_count(&self) -> Result<i64> {
        let conn = self.connection()?;
        Ok(conn.query_row("SELECT COUNT(*) FROM meetings", [], |row| row.get(0))?)
    }

    /// One finished chunk, one transaction. Times are milliseconds from the
    /// meeting start. `channel` is only `me` or `others`.
    pub fn insert_segment(
        &self,
        meeting_id: i64,
        start_ms: i64,
        end_ms: i64,
        channel: MeetingChannel,
        text: &str,
    ) -> Result<i64> {
        self.insert_chunk(
            meeting_id,
            start_ms,
            end_ms,
            channel,
            text,
            TRANSCRIPTION_SUCCEEDED,
        )
    }

    pub(crate) fn insert_failed_segment(
        &self,
        meeting_id: i64,
        start_ms: i64,
        end_ms: i64,
        channel: MeetingChannel,
    ) -> Result<i64> {
        self.insert_chunk(
            meeting_id,
            start_ms,
            end_ms,
            channel,
            "",
            TRANSCRIPTION_FAILED,
        )
    }

    fn insert_chunk(
        &self,
        meeting_id: i64,
        start_ms: i64,
        end_ms: i64,
        channel: MeetingChannel,
        text: &str,
        transcription_outcome: i64,
    ) -> Result<i64> {
        let mut conn = self.connection()?;
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO meeting_segments (meeting_id, start_ms, end_ms, channel, text)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![meeting_id, start_ms, end_ms, channel.as_str(), text],
        )?;
        let id = tx.last_insert_rowid();
        tx.execute(
            RECORD_TRANSCRIPTION_OUTCOME,
            [transcription_outcome, meeting_id],
        )?;
        tx.commit()?;
        Ok(id)
    }

    pub(crate) fn record_discarded_successful_chunk(&self, meeting_id: i64) -> Result<()> {
        self.connection()?.execute(
            RECORD_TRANSCRIPTION_OUTCOME,
            [TRANSCRIPTION_SUCCEEDED, meeting_id],
        )?;
        Ok(())
    }

    pub(crate) fn all_chunks_failed(&self, meeting_id: i64) -> Result<bool> {
        let conn = self.connection()?;
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM meetings WHERE id = ?1 AND transcription_state = ?2)",
            [meeting_id, TRANSCRIPTION_FAILED],
            |row| row.get(0),
        )?)
    }

    /// Remove transcript rows by ID without touching audio files on disk (used when
    /// retroactive bleed suppression identifies an earlier `Me` echo line).
    pub fn delete_segment_rows(&self, meeting_id: i64, ids: &[i64]) -> Result<usize> {
        if ids.is_empty() {
            return Ok(0);
        }
        let mut conn = self.connection()?;
        let tx = conn.transaction()?;
        let mut removed = 0usize;
        {
            let mut stmt =
                tx.prepare("DELETE FROM meeting_segments WHERE meeting_id = ?1 AND id = ?2")?;
            for &seg_id in ids {
                removed += stmt.execute(params![meeting_id, seg_id])?;
            }
        }
        tx.commit()?;
        Ok(removed)
    }

    pub fn segments(&self, meeting_id: i64) -> Result<Vec<MeetingSegment>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, meeting_id, start_ms, end_ms, channel, text
             FROM meeting_segments
             WHERE meeting_id = ?1
             ORDER BY start_ms, id",
        )?;
        let rows = stmt.query_map(params![meeting_id], |row| {
            Ok(MeetingSegment {
                id: row.get(0)?,
                meeting_id: row.get(1)?,
                start_ms: row.get(2)?,
                end_ms: row.get(3)?,
                channel: row.get(4)?,
                text: row.get(5)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|err| anyhow!(err))
    }

    pub fn meeting(&self, id: i64) -> Result<Meeting> {
        let conn = self.connection()?;
        conn.query_row(
            "SELECT id, started_at, ended_at, title, status, model_id, saved
             FROM meetings WHERE id = ?1",
            params![id],
            meeting_from_row,
        )
        .map_err(|e| anyhow!("meeting {id}: {e}"))
    }

    /// Every meeting, newest first.
    pub fn list_meetings(&self) -> Result<Vec<Meeting>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, started_at, ended_at, title, status, model_id, saved
             FROM meetings
             WHERE id NOT IN (SELECT meeting_id FROM meeting_trash)
             ORDER BY started_at DESC, id DESC",
        )?;
        let rows = stmt.query_map([], meeting_from_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Meetings with `query` in the title, any segment, or any note text or owner; blank lists all.
    pub fn search_meetings(&self, query: &str) -> Result<Vec<Meeting>> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return self.list_meetings();
        }
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT m.id, m.started_at, m.ended_at, m.title, m.status, m.model_id, m.saved
             FROM meetings m
             WHERE m.id NOT IN (SELECT meeting_id FROM meeting_trash)
               AND (m.title LIKE ?1 ESCAPE '\\'
                OR EXISTS (SELECT 1 FROM meeting_segments s
                           WHERE s.meeting_id = m.id AND s.text LIKE ?1 ESCAPE '\\')
                OR EXISTS (SELECT 1 FROM meeting_notes n
                           WHERE n.meeting_id = m.id
                             AND (n.text LIKE ?1 ESCAPE '\\'
                                  OR n.owner LIKE ?1 ESCAPE '\\')))
             ORDER BY m.started_at DESC, m.id DESC",
        )?;
        let rows = stmt.query_map(params![like_pattern(trimmed)], meeting_from_row)?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Replace every note of `meeting_id` with `notes`, in one transaction.
    ///
    /// `position` is the index of the note in `notes`. `citations` is stored
    /// as a JSON array of segment ids. On error nothing is written.
    pub fn save_notes(&self, meeting_id: i64, notes: &[StoredNote]) -> Result<()> {
        let mut conn = self.connection()?;
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM meeting_notes WHERE meeting_id = ?1",
            params![meeting_id],
        )?;
        {
            let mut stmt = tx.prepare(
                "INSERT INTO meeting_notes
                 (meeting_id, kind, text, owner, citations, position)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            for (position, note) in notes.iter().enumerate() {
                let citations = serde_json::to_string(&note.citations)?;
                stmt.execute(params![
                    meeting_id,
                    &note.kind,
                    &note.text,
                    note.owner.as_deref(),
                    citations,
                    position as i64
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Every note of `meeting_id`, ordered by `position` ascending.
    pub fn notes(&self, meeting_id: i64) -> Result<Vec<StoredNote>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT kind, text, owner, citations FROM meeting_notes
             WHERE meeting_id = ?1 ORDER BY position",
        )?;
        let rows = stmt.query_map(params![meeting_id], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
                row.get::<_, String>(3)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (kind, text, owner, citations) = row?;
            let citations = serde_json::from_str(&citations)
                .with_context(|| format!("meeting {meeting_id}: invalid citations JSON"))?;
            out.push(StoredNote {
                kind,
                text,
                owner,
                citations,
            });
        }
        Ok(out)
    }

    /// Append one notepad point at `at_ms` and return the new row id.
    pub fn add_notepad_point(&self, meeting_id: i64, at_ms: i64, text: &str) -> Result<i64> {
        let conn = self.connection()?;
        conn.execute(
            "INSERT INTO meeting_notepad (meeting_id, at_ms, text) VALUES (?1, ?2, ?3)",
            params![meeting_id, at_ms, text],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Replace all notepad points of `meeting_id` with multiple `(at_ms, text)` rows in one transaction.
    pub fn replace_notepad_points(&self, meeting_id: i64, points: &[(i64, String)]) -> Result<()> {
        let mut conn = self.connection()?;
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM meeting_notepad WHERE meeting_id = ?1",
            params![meeting_id],
        )?;
        for (at_ms, text) in points {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                continue;
            }
            tx.execute(
                "INSERT INTO meeting_notepad (meeting_id, at_ms, text) VALUES (?1, ?2, ?3)",
                params![meeting_id, at_ms, trimmed],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Rename `id` to a non-empty trimmed `title`. Returns the stored title.
    pub fn rename_meeting(&self, id: i64, title: &str) -> Result<String> {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return Err(anyhow!("meeting title cannot be empty"));
        }
        let conn = self.connection()?;
        let updated = conn.execute(
            "UPDATE meetings SET title = ?1 WHERE id = ?2",
            params![trimmed, id],
        )?;
        if updated == 0 {
            return Err(anyhow!("meeting {id} not found"));
        }
        Ok(trimmed.to_string())
    }

    /// Update the persisted lifecycle status of `id` (e.g. `notes_ready`, `notes_failed`).
    pub fn set_status(&self, id: i64, status: &str) -> Result<()> {
        let conn = self.connection()?;
        let updated = conn.execute(
            "UPDATE meetings SET status = ?1 WHERE id = ?2",
            params![status, id],
        )?;
        if updated == 0 {
            return Err(anyhow!("meeting {id} not found"));
        }
        Ok(())
    }

    /// Notepad points of `meeting_id` as `(at_ms, text)`, ordered by `at_ms`
    /// ascending and then by row id ascending.
    pub fn notepad(&self, meeting_id: i64) -> Result<Vec<(i64, String)>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT at_ms, text FROM meeting_notepad
             WHERE meeting_id = ?1 ORDER BY at_ms, id",
        )?;
        let rows = stmt.query_map(params![meeting_id], |row| Ok((row.get(0)?, row.get(1)?)))?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Delete `id` completely: rows first in one transaction, files after the commit.
    ///
    /// The transaction removes the meeting's segments, notes, notepad points and
    /// the meeting row. A missing meeting row rolls back and returns an error, so
    /// nothing changes. There is no foreign key, so every table is cleared here
    /// by hand.
    ///
    /// The audio directory `{meetings dir}/<id>` is removed with
    /// `fs::remove_dir_all` only after the commit: a file error cannot be rolled
    /// back, and rows that disagree with the files on disk are worse than audio
    /// that lingers while the rows are already gone. A missing directory counts as
    /// success. Any other file failure keeps the committed deletion, logs it, and
    /// returns [`DeleteOutcome::DeletedAudioLeft`] so the caller can report it;
    /// [`DeleteOutcome::Deleted`] is never returned while files remain. The only
    /// path touched is the directory named exactly by `id` inside the meetings
    /// dir; `meetings.db` and other meetings' dirs are never touched.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn delete_meeting(&self, id: i64) -> Result<DeleteOutcome> {
        let meetings_dir = self
            .db_path
            .parent()
            .ok_or_else(|| anyhow!("no meetings dir for {}", self.db_path.display()))?;
        let name = id.to_string();
        let dir = meetings_dir.join(&name);
        if dir.file_name().and_then(|n| n.to_str()) != Some(name.as_str()) {
            return Err(anyhow!("refusing to delete {}", dir.display()));
        }

        let mut conn = self.connection()?;
        let tx = conn.transaction()?;
        tx.execute(
            "DELETE FROM meeting_segments WHERE meeting_id = ?1",
            params![id],
        )?;
        tx.execute(
            "DELETE FROM meeting_notes WHERE meeting_id = ?1",
            params![id],
        )?;
        tx.execute(
            "DELETE FROM meeting_notepad WHERE meeting_id = ?1",
            params![id],
        )?;
        tx.execute(
            "DELETE FROM meeting_trash WHERE meeting_id = ?1",
            params![id],
        )?;
        tx.execute(
            "DELETE FROM meeting_imports WHERE meeting_id = ?1",
            params![id],
        )?;
        tx.execute(
            "DELETE FROM meeting_speaker_names WHERE meeting_id = ?1",
            params![id],
        )?;
        tx.execute(
            "DELETE FROM meeting_left_out WHERE meeting_id = ?1",
            params![id],
        )?;
        if tx.execute("DELETE FROM meetings WHERE id = ?1", params![id])? == 0 {
            tx.rollback()?;
            return Err(anyhow!("meeting {id} not found"));
        }
        tx.commit()?;
        self.checkpoint_and_vacuum_secure_or_defer("delete_meeting");

        match fs::remove_dir_all(&dir) {
            Ok(()) => Ok(DeleteOutcome::Deleted),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(DeleteOutcome::Deleted),
            Err(e) => {
                let error = e.to_string();
                log::warn!(
                    "meeting {id}: rows deleted but {} was left on disk: {error}",
                    dir.display()
                );
                Ok(DeleteOutcome::DeletedAudioLeft { dir, error })
            }
        }
    }

    /// Permanently delete `id` (rows + audio) and securely zero freed DB pages.
    pub fn delete_meeting_forever(&self, id: i64) -> Result<DeleteOutcome> {
        self.delete_meeting(id)
    }

    /// Force WAL truncation and vacuum with `secure_delete = ON` so deleted text
    /// cannot linger in `meetings.db`, `-wal`, or free pages.
    ///
    /// Returns an error if `VACUUM` fails or either `wal_checkpoint(TRUNCATE)`
    /// reports `busy != 0`.
    pub fn checkpoint_and_vacuum_secure(&self) -> Result<()> {
        let conn = self.connection()?;
        conn.execute_batch("PRAGMA secure_delete = ON;")?;
        wal_checkpoint_truncate(&conn)?;
        conn.execute_batch("VACUUM;")?;
        wal_checkpoint_truncate(&conn)?;
        Ok(())
    }

    fn pending_clean_key(&self) -> PathBuf {
        fs::canonicalize(&self.db_path).unwrap_or_else(|_| self.db_path.clone())
    }

    /// True when a previous secure clean on this database did not finish and
    /// is queued for background retry.
    pub fn is_secure_clean_pending(&self) -> bool {
        let guard = pending_secure_clean_set()
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.contains(&self.pending_clean_key())
    }

    /// Run `checkpoint_and_vacuum_secure`; on error log without meeting content
    /// and mark a retry pending while keeping the completed delete successful.
    pub fn checkpoint_and_vacuum_secure_or_defer(&self, context: &str) {
        match self.checkpoint_and_vacuum_secure() {
            Ok(()) => {
                let mut guard = pending_secure_clean_set()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                guard.remove(&self.pending_clean_key());
            }
            Err(err) => {
                let mut guard = pending_secure_clean_set()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                guard.insert(self.pending_clean_key());
                log::warn!("meetings secure clean deferred after {context}: {err}");
            }
        }
    }

    /// Retry a pending secure clean once. Returns `Ok(true)` if a pending clean
    /// ran and completed, `Ok(false)` if none was pending, or `Err` (re-setting
    /// the pending flag) if it still could not finish.
    pub fn run_pending_secure_clean(&self) -> Result<bool> {
        let key = self.pending_clean_key();
        let was_pending = {
            let mut guard = pending_secure_clean_set()
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            guard.remove(&key)
        };
        if !was_pending {
            return Ok(false);
        }
        match self.checkpoint_and_vacuum_secure() {
            Ok(()) => Ok(true),
            Err(err) => {
                let mut guard = pending_secure_clean_set()
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                guard.insert(key);
                Err(err)
            }
        }
    }

    /// Append PCM. On a write error the writer is stopped, this meeting is
    /// finalised with what was already written, and the error is returned.
    pub fn append_pcm(&self, meeting_id: i64, wav: &mut AppendWav, samples: &[i16]) -> Result<()> {
        if let Err(e) = wav.append(samples) {
            if let Err(fin) = self.finalise_recording(meeting_id) {
                return Err(anyhow!("{e:#}; failed to finalise the meeting: {fin:#}"));
            }
            return Err(e);
        }
        Ok(())
    }

    /// Remove only `{meetings dir}/<id>` audio files while keeping database rows.
    pub fn delete_meeting_audio(&self, id: i64) -> Result<()> {
        let meetings_dir = self
            .db_path
            .parent()
            .ok_or_else(|| anyhow!("no meetings dir for {}", self.db_path.display()))?;
        let name = id.to_string();
        let dir = meetings_dir.join(&name);
        if dir.file_name().and_then(|n| n.to_str()) != Some(name.as_str()) {
            return Err(anyhow!("refusing to delete {}", dir.display()));
        }
        match fs::remove_dir_all(&dir) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(anyhow!("remove {}: {e}", dir.display())),
        }
    }

    pub fn create_folder(&self, name: &str) -> Result<i64> {
        let cleaned = sanitize_flat_folder_name(name)?;
        let conn = self.connection()?;
        let dup: i64 = conn.query_row(
            "SELECT COUNT(*) FROM meeting_folders WHERE LOWER(name) = LOWER(?1)",
            params![&cleaned],
            |r| r.get(0),
        )?;
        if dup > 0 {
            return Err(anyhow!("a folder named '{cleaned}' already exists"));
        }
        conn.execute(
            "INSERT INTO meeting_folders (name, created_at) VALUES (?1, ?2)",
            params![cleaned, Utc::now().timestamp()],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn rename_folder(&self, id: i64, name: &str) -> Result<()> {
        let cleaned = sanitize_flat_folder_name(name)?;
        let conn = self.connection()?;
        let dup: i64 = conn.query_row(
            "SELECT COUNT(*) FROM meeting_folders WHERE LOWER(name) = LOWER(?1) AND id != ?2",
            params![&cleaned, id],
            |r| r.get(0),
        )?;
        if dup > 0 {
            return Err(anyhow!("a folder named '{cleaned}' already exists"));
        }
        if conn.execute(
            "UPDATE meeting_folders SET name = ?1 WHERE id = ?2",
            params![cleaned, id],
        )? == 0
        {
            return Err(anyhow!("folder {id} not found"));
        }
        Ok(())
    }

    pub fn list_folders(&self) -> Result<Vec<MeetingFolder>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, name, created_at, last_template_id FROM meeting_folders ORDER BY name ASC, id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(MeetingFolder {
                id: r.get(0)?,
                name: r.get(1)?,
                created_at: r.get(2)?,
                last_template_id: r.get(3)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| anyhow!(e))
    }

    pub fn set_folder_last_template(&self, folder_id: i64, template_id: Option<i64>) -> Result<()> {
        let conn = self.connection()?;
        if conn.execute(
            "UPDATE meeting_folders SET last_template_id = ?1 WHERE id = ?2",
            params![template_id, folder_id],
        )? == 0
        {
            return Err(anyhow!("folder {folder_id} not found"));
        }
        Ok(())
    }

    pub fn set_meeting_template(&self, meeting_id: i64, template_id: Option<i64>) -> Result<()> {
        let conn = self.connection()?;
        if conn.execute(
            "UPDATE meetings SET template_id = ?1 WHERE id = ?2",
            params![template_id, meeting_id],
        )? == 0
        {
            return Err(anyhow!("meeting {meeting_id} not found"));
        }
        Ok(())
    }

    pub fn meeting_template_body(&self, meeting_id: i64) -> Result<Option<String>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT t.body FROM meetings m
             JOIN meeting_templates t ON t.id = m.template_id
             WHERE m.id = ?1",
        )?;
        let mut rows = stmt.query(params![meeting_id])?;
        if let Some(row) = rows.next()? {
            return Ok(Some(row.get(0)?));
        }
        Ok(None)
    }

    pub fn delete_folder(&self, id: i64) -> Result<()> {
        let mut conn = self.connection()?;
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE meetings SET folder_id = NULL WHERE folder_id = ?1",
            params![id],
        )?;
        if tx.execute("DELETE FROM meeting_folders WHERE id = ?1", params![id])? == 0 {
            tx.rollback()?;
            return Err(anyhow!("folder {id} not found"));
        }
        tx.commit()?;
        Ok(())
    }

    pub fn move_meetings_to_folder(&self, ids: &[i64], folder_id: Option<i64>) -> Result<()> {
        let mut conn = self.connection()?;
        let tx = conn.transaction()?;
        if let Some(fid) = folder_id {
            let exists: i64 = tx.query_row(
                "SELECT COUNT(*) FROM meeting_folders WHERE id = ?1",
                params![fid],
                |r| r.get(0),
            )?;
            if exists == 0 {
                return Err(anyhow!("folder {fid} not found"));
            }
        }
        for &mid in ids {
            tx.execute(
                "UPDATE meetings SET folder_id = ?1 WHERE id = ?2",
                params![folder_id, mid],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn meeting_folder_id(&self, id: i64) -> Result<Option<i64>> {
        let conn = self.connection()?;
        Ok(conn.query_row(
            "SELECT folder_id FROM meetings WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )?)
    }

    pub fn list_meetings_in_folder(&self, filter: FolderFilter) -> Result<Vec<Meeting>> {
        let all = self.list_meetings()?;
        self.filter_by_folder(all, filter)
    }

    pub fn search_meetings_in_folder(
        &self,
        query: &str,
        filter: FolderFilter,
    ) -> Result<Vec<Meeting>> {
        let matched = self.search_meetings(query)?;
        self.filter_by_folder(matched, filter)
    }

    fn filter_by_folder(&self, rows: Vec<Meeting>, filter: FolderFilter) -> Result<Vec<Meeting>> {
        if filter == FolderFilter::All {
            return Ok(rows);
        }
        let mut out = Vec::new();
        for m in rows {
            let fid = self.meeting_folder_id(m.id)?;
            let keep = match filter {
                FolderFilter::All => true,
                FolderFilter::Unfiled => fid.is_none(),
                FolderFilter::Folder(target) => fid == Some(target),
            };
            if keep {
                out.push(m);
            }
        }
        Ok(out)
    }

    pub fn meeting_markdown_file(&self, id: i64) -> Result<Option<String>> {
        let conn = self.connection()?;
        Ok(conn.query_row(
            "SELECT markdown_file FROM meetings WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )?)
    }

    pub fn set_meeting_markdown_file(&self, id: i64, file_name: Option<&str>) -> Result<()> {
        let conn = self.connection()?;
        conn.execute(
            "UPDATE meetings SET markdown_file = ?1 WHERE id = ?2",
            params![file_name, id],
        )?;
        Ok(())
    }

    pub fn meeting_attendees(&self, id: i64) -> Result<Vec<String>> {
        let conn = self.connection()?;
        let raw: Option<String> = conn.query_row(
            "SELECT attendees FROM meetings WHERE id = ?1",
            params![id],
            |r| r.get(0),
        )?;
        let Some(json) = raw else {
            return Ok(Vec::new());
        };
        let parsed: Vec<String> = serde_json::from_str(&json).unwrap_or_default();
        Ok(parsed
            .into_iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect())
    }

    pub fn mark_system_audio_silent(&self, meeting_id: i64) -> Result<()> {
        let conn = self.connection()?;
        conn.execute(
            "UPDATE meetings SET system_audio_silent = 1 WHERE id = ?1",
            params![meeting_id],
        )?;
        Ok(())
    }

    pub fn system_audio_silent(&self, meeting_id: i64) -> Result<bool> {
        let conn = self.connection()?;
        let flag: i64 = conn.query_row(
            "SELECT system_audio_silent FROM meetings WHERE id = ?1",
            params![meeting_id],
            |r| r.get(0),
        )?;
        Ok(flag != 0)
    }

    pub fn set_meeting_attendees(&self, id: i64, attendees: &[String]) -> Result<()> {
        let conn = self.connection()?;
        let clean: Vec<String> = attendees
            .iter()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let json: Option<String> = if clean.is_empty() {
            None
        } else {
            Some(serde_json::to_string(&clean)?)
        };
        conn.execute(
            "UPDATE meetings SET attendees = ?1 WHERE id = ?2",
            params![json, id],
        )?;
        Ok(())
    }

    pub fn create_template(&self, name: &str, body: &str) -> Result<i64> {
        let cleaned = sanitize_template_name(name)?;
        let conn = self.connection()?;
        let dup: i64 = conn.query_row(
            "SELECT COUNT(*) FROM meeting_templates WHERE LOWER(name) = LOWER(?1)",
            params![&cleaned],
            |r| r.get(0),
        )?;
        if dup > 0 {
            return Err(anyhow!("a template named '{cleaned}' already exists"));
        }
        conn.execute(
            "INSERT INTO meeting_templates (name, body, created_at) VALUES (?1, ?2, ?3)",
            params![cleaned, body, Utc::now().timestamp()],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn update_template(&self, id: i64, name: &str, body: &str) -> Result<()> {
        let cleaned = sanitize_template_name(name)?;
        let conn = self.connection()?;
        let dup: i64 = conn.query_row(
            "SELECT COUNT(*) FROM meeting_templates WHERE LOWER(name) = LOWER(?1) AND id != ?2",
            params![&cleaned, id],
            |r| r.get(0),
        )?;
        if dup > 0 {
            return Err(anyhow!("a template named '{cleaned}' already exists"));
        }
        if conn.execute(
            "UPDATE meeting_templates SET name = ?1, body = ?2 WHERE id = ?3",
            params![cleaned, body, id],
        )? == 0
        {
            return Err(anyhow!("template {id} not found"));
        }
        Ok(())
    }

    /// Seed the three stock note templates once when the table is empty and not yet seeded.
    /// Returns `true` if stock templates were inserted on this call.
    pub fn seed_stock_templates_once(&self, already_seeded: bool) -> Result<bool> {
        if already_seeded {
            return Ok(false);
        }
        let existing = self.list_templates()?;
        if !existing.is_empty() {
            return Ok(false);
        }
        let stock = [
            (
                "One-to-one",
                "# Updates\n# Decisions\n# Action items\n# Open questions\n",
            ),
            (
                "Customer call",
                "# Their needs\n# Decisions\n# Action items\n# Follow-ups\n",
            ),
            (
                "Interview",
                "# Background\n# Strengths\n# Concerns\n# Next steps\n",
            ),
        ];
        for (name, body) in stock {
            let _ = self.create_template(name, body)?;
        }
        Ok(true)
    }

    pub fn list_templates(&self) -> Result<Vec<MeetingTemplate>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT id, name, body, created_at FROM meeting_templates ORDER BY name ASC, id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(MeetingTemplate {
                id: r.get(0)?,
                name: r.get(1)?,
                body: r.get(2)?,
                created_at: r.get(3)?,
            })
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()
            .map_err(|e| anyhow!(e))
    }

    pub fn delete_template(&self, id: i64) -> Result<()> {
        let conn = self.connection()?;
        conn.execute(
            "UPDATE meetings SET template_id = NULL WHERE template_id = ?1",
            params![id],
        )?;
        conn.execute(
            "UPDATE meeting_folders SET last_template_id = NULL WHERE last_template_id = ?1",
            params![id],
        )?;
        if conn.execute("DELETE FROM meeting_templates WHERE id = ?1", params![id])? == 0 {
            return Err(anyhow!("template {id} not found"));
        }
        Ok(())
    }

    fn sweep_migration_backups_at(db_path: &Path, now: std::time::SystemTime) {
        let Some(parent) = db_path.parent() else {
            return;
        };
        let base_name = db_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("meetings.db");
        let Ok(entries) = fs::read_dir(parent) else {
            return;
        };
        let max_age = Duration::from_secs(BACKUP_RETENTION_DAYS * 86_400);
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else { continue };
            if ft.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            let age = fs::symlink_metadata(entry.path())
                .and_then(|m| m.modified())
                .ok()
                .and_then(|m| now.duration_since(m).ok());
            if is_backup_tmp_name(base_name, name_str) {
                // Only a temp copy older than an hour is a crash leftover; a newer one may be in flight.
                if age.is_some_and(|a| a > Duration::from_secs(3_600)) {
                    let _ = fs::remove_file(entry.path());
                }
            } else if ft.is_file() && is_migration_backup_name(base_name, name_str) {
                if age.is_some_and(|a| a > max_age) {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }

    pub fn remove_migration_backups(&self) -> Result<usize> {
        let Some(parent) = self.db_path.parent() else {
            return Ok(0);
        };
        let base_name = self
            .db_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("meetings.db");
        let entries = match fs::read_dir(parent) {
            Ok(it) => it,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e.into()),
        };
        let mut removed = 0usize;
        let mut first_err: Option<anyhow::Error> = None;
        for entry in entries {
            let entry = match entry {
                Ok(e) => e,
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e.into());
                    }
                    continue;
                }
            };
            let file_type = match entry.file_type() {
                Ok(ft) => ft,
                Err(e) => {
                    if first_err.is_none() {
                        first_err = Some(e.into());
                    }
                    continue;
                }
            };
            if file_type.is_dir() {
                continue;
            }
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            if is_migration_backup_name(base_name, name_str)
                || is_backup_tmp_name(base_name, name_str)
            {
                match fs::remove_file(entry.path()) {
                    Ok(()) => removed += 1,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => {
                        if first_err.is_none() {
                            first_err = Some(e.into());
                        }
                    }
                }
            }
        }
        if let Some(err) = first_err {
            return Err(err);
        }
        Ok(removed)
    }

    fn precreate_backup_tmp(tmp_path: &Path) -> Result<fs::File> {
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        Ok(opts.open(tmp_path)?)
    }

    fn vacuum_and_sync_backup_tmp(
        conn: &Connection,
        tmp_path: &Path,
        tmp_file: &fs::File,
    ) -> Result<()> {
        let tmp_str = tmp_path
            .to_str()
            .ok_or_else(|| anyhow!("non-UTF-8 backup path {}", tmp_path.display()))?;
        conn.execute("VACUUM INTO ?1", params![tmp_str])?;
        tmp_file.sync_all()?;
        Ok(())
    }

    fn verify_backup_tmp(tmp_path: &Path, expected_version: i64) -> Result<()> {
        let meta = fs::symlink_metadata(tmp_path).context("stat backup temp file")?;
        if !meta.file_type().is_file() || meta.len() == 0 {
            anyhow::bail!("backup temp file is empty or not a regular file");
        }
        // SQLITE_OPEN_NOFOLLOW rejects a symlink anywhere in the path (macOS temp dirs
        // sit under /var -> /private/var), so canonicalize the parent directory and let
        // NOFOLLOW guard the temp file itself.
        let dir = tmp_path
            .parent()
            .context("backup temp path has no directory")?;
        let name = tmp_path
            .file_name()
            .context("backup temp path has no file name")?;
        let resolved = fs::canonicalize(dir)
            .context("resolve backup directory")?
            .join(name);
        let mut uri = tauri::Url::from_file_path(&resolved)
            .map_err(|()| anyhow!("invalid backup temp path: {}", resolved.display()))?;
        // Immutable read-only open prevents SQLite from creating sidecars or mutating the copy.
        uri.set_query(Some("immutable=1"));
        let backup = Connection::open_with_flags(
            uri.as_str(),
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NOFOLLOW
                | OpenFlags::SQLITE_OPEN_URI,
        )
        .context("open backup temp copy read-only")?;
        let mut stmt = backup
            .prepare("PRAGMA quick_check")
            .context("prepare backup quick_check")?;
        let checks: Vec<String> = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .context("run backup quick_check")?
            .collect::<std::result::Result<_, _>>()
            .context("read backup quick_check result")?;
        if checks.len() != 1 || checks[0] != "ok" {
            anyhow::bail!("backup failed quick_check: {}", checks.join("; "));
        }
        let version: i64 = backup
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .context("read backup user_version")?;
        if version != expected_version {
            anyhow::bail!(
                "backup user_version {version} does not match source version {expected_version}"
            );
        }
        Ok(())
    }

    fn sync_backup_dir(parent: &Path) -> Result<()> {
        #[cfg(unix)]
        {
            fs::File::open(parent)
                .with_context(|| format!("open backup directory {}", parent.display()))?
                .sync_all()
                .with_context(|| format!("sync backup directory {}", parent.display()))?;
        }
        #[cfg(not(unix))]
        {
            let _ = parent;
        }
        Ok(())
    }

    fn publish_backup_tmp(tmp_path: &Path, dest_path: &Path) -> Result<()> {
        fs::hard_link(tmp_path, dest_path)?;
        fs::remove_file(tmp_path)?;
        Ok(())
    }

    fn backup_before_migration(
        conn: &Connection,
        db_path: &Path,
        current_version: i64,
        target_version: i64,
    ) -> Result<PathBuf> {
        Self::backup_before_migration_with(
            conn,
            db_path,
            current_version,
            target_version,
            Self::vacuum_and_sync_backup_tmp,
            Self::sync_backup_dir,
        )
    }

    fn backup_before_migration_with<W, S>(
        conn: &Connection,
        db_path: &Path,
        current_version: i64,
        target_version: i64,
        write_tmp: W,
        sync_dir: S,
    ) -> Result<PathBuf>
    where
        W: FnOnce(&Connection, &Path, &fs::File) -> Result<()>,
        S: FnOnce(&Path) -> Result<()>,
    {
        static BACKUP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let parent = db_path
            .parent()
            .ok_or_else(|| anyhow!("no parent dir for {}", db_path.display()))?;
        let base_name = db_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("meetings.db");
        let dest_path = parent.join(format!("{base_name}.pre-v{target_version}.bak"));
        // A previous attempt may have backed up an older snapshot of this same version.
        let replace = match fs::symlink_metadata(&dest_path) {
            Ok(meta) if meta.file_type().is_file() => true,
            Ok(_) => {
                let err = anyhow!(
                    "existing backup path is not a regular file: {}",
                    dest_path.display()
                );
                log::error!(
                    "meetings: pre-migration backup of {} (v{current_version} -> v{target_version}) failed: {err:#}",
                    db_path.display()
                );
                return Err(err);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => {
                let err = anyhow::Error::new(e);
                log::error!(
                    "meetings: pre-migration backup of {} (v{current_version} -> v{target_version}) failed: {err:#}",
                    db_path.display()
                );
                return Err(err);
            }
        };
        let seq = BACKUP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = parent.join(format!(
            ".{base_name}.pre-v{target_version}.{}.{seq}.bak.tmp",
            std::process::id()
        ));
        let step_res: Result<()> = (|| {
            let tmp_file = Self::precreate_backup_tmp(&tmp_path)?;
            write_tmp(conn, &tmp_path, &tmp_file)?;
            drop(tmp_file);
            Self::verify_backup_tmp(&tmp_path, current_version)?;
            if replace {
                fs::rename(&tmp_path, &dest_path)?;
            } else {
                Self::publish_backup_tmp(&tmp_path, &dest_path)?;
            }
            sync_dir(parent)?;
            Ok(())
        })();
        if let Err(err) = step_res {
            let _ = fs::remove_file(&tmp_path);
            log::error!(
                "meetings: pre-migration backup of {} (v{current_version} -> v{target_version}) failed: {err:#}",
                db_path.display()
            );
            return Err(err);
        }
        info!(
            "created pre-migration meetings backup {} (v{current_version} -> v{target_version})",
            dest_path.display()
        );
        Ok(dest_path)
    }

    fn init(&self) -> Result<()> {
        Self::sweep_migration_backups_at(&self.db_path, std::time::SystemTime::now());
        let mut conn = Connection::open(&self.db_path)?;
        conn.busy_timeout(Duration::from_secs(1))?;
        let _ = conn.execute_batch("PRAGMA secure_delete = ON;");
        let current_version: i64 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .context("read meetings.db user_version")?;
        let target_version = MIGRATIONS.len() as i64;
        if current_version > 0 && current_version < target_version {
            Self::backup_before_migration(&conn, &self.db_path, current_version, target_version)?;
        }
        let migrations = Migrations::new(MIGRATIONS.to_vec());
        #[cfg(debug_assertions)]
        migrations.validate().expect("invalid meetings migrations");
        migrations.to_latest(&mut conn)?;
        // WAL is persistent in the file. Set it on create (and on every open,
        // which is a no-op once it is wal). history.db is a different file.
        let mode: String =
            conn.pragma_update_and_check(None, "journal_mode", "WAL", |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            anyhow::bail!("meetings.db journal mode is {mode}, expected wal");
        }
        Ok(())
    }

    pub(crate) fn connection(&self) -> Result<Connection> {
        let conn = Connection::open(&self.db_path)?;
        conn.busy_timeout(Duration::from_secs(1))?;
        let _ = conn.execute_batch("PRAGMA secure_delete = ON;");
        Ok(conn)
    }

    /// Recover any meeting left `recording` with a null `ended_at` after a crash.
    /// Call once per app run at startup, never while a meeting can be live.
    /// Keep the audio files and do not invent the missing audio tail.
    pub fn recover_unfinished(&self) -> Result<usize> {
        let conn = self.connection()?;
        // end_ms is a millisecond offset from started_at (seconds). Integer division
        // floors it, so the end never runs past the saved audio.
        let n = conn.execute(
            "UPDATE meetings
             SET ended_at = started_at + COALESCE((
                     SELECT MAX(end_ms) FROM meeting_segments WHERE meeting_id = meetings.id
                 ), 0) / 1000,
                 status = 'transcript_ready'
             WHERE status = 'recording' AND ended_at IS NULL",
            [],
        )?;
        if n > 0 {
            info!("recovered {n} unfinished meeting row(s); audio files kept");
        }
        Ok(n)
    }

    fn finalise_recording(&self, meeting_id: i64) -> Result<()> {
        self.finalise(meeting_id, false)
    }

    /// Set `ended_at` and `transcript_ready`. Sleep appends the Mac-slept line
    /// to the title. A row that is already final is left as it is.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn finalise(&self, meeting_id: i64, slept: bool) -> Result<()> {
        let conn = self.connection()?;
        let now = Utc::now().timestamp();
        if slept {
            conn.execute(
                "UPDATE meetings
                 SET ended_at = ?1, status = 'transcript_ready',
                     title = title || ' — Mac slept'
                 WHERE id = ?2 AND status = 'recording' AND ended_at IS NULL",
                params![now, meeting_id],
            )?;
        } else {
            conn.execute(
                "UPDATE meetings
                 SET ended_at = ?1, status = 'transcript_ready'
                 WHERE id = ?2 AND status = 'recording' AND ended_at IS NULL",
                params![now, meeting_id],
            )?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_toolkit::read_wav_samples;
    use rusqlite::Connection;
    use rusqlite_migration::{Migrations, M};
    use std::fs::File;
    use std::io::{Seek, SeekFrom, Write};

    fn pcm(n: usize) -> Vec<i16> {
        (0..n).map(|i| ((i * 17) % 2001) as i16 - 1000).collect()
    }

    fn assert_roundtrip(got: &[f32], samples: &[i16]) {
        assert_eq!(got.len(), samples.len());
        for (got, sample) in got.iter().zip(samples) {
            let expect = *sample as f32 / i16::MAX as f32;
            assert!((got - expect).abs() < 1e-6, "{got} vs {expect}");
        }
    }

    #[test]
    fn append_wav_readable_after_drop() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mic.wav");
        let samples = pcm(16_000 * 3);
        {
            let mut wav = AppendWav::create(&path).unwrap();
            wav.append(&samples).unwrap();
            wav.flush().unwrap();
            // Drop without a hound-style finalize. The flush is the durable point.
        }
        let got = read_wav_samples(&path).unwrap();
        assert_roundtrip(&got, &samples);
    }

    #[test]
    fn torn_header_is_repaired_on_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mic.wav");
        let samples = pcm(1234);
        {
            let mut wav = AppendWav::create(&path).unwrap();
            wav.append(&samples).unwrap();
            wav.flush().unwrap();
        }
        // Crash after the PCM hit disk and before the size patch: sizes say empty.
        {
            let mut file = File::options().write(true).open(&path).unwrap();
            file.seek(SeekFrom::Start(4)).unwrap();
            file.write_all(&36u32.to_le_bytes()).unwrap();
            file.seek(SeekFrom::Start(40)).unwrap();
            file.write_all(&0u32.to_le_bytes()).unwrap();
        }
        let stale = read_wav_samples(&path).unwrap();
        assert!(stale.is_empty(), "stale header must not expose the tail");

        {
            let _wav = AppendWav::open(&path).unwrap();
        }
        let got = read_wav_samples(&path).unwrap();
        assert_roundtrip(&got, &samples);

        let bytes = fs::read(&path).unwrap();
        let data_size = u32::from_le_bytes(bytes[40..44].try_into().unwrap());
        let riff_size = u32::from_le_bytes(bytes[4..8].try_into().unwrap());
        assert_eq!(data_size as usize, samples.len() * 2);
        assert_eq!(riff_size, 36 + data_size);
        assert_eq!(bytes.len() as u64, 44 + u64::from(data_size));
    }

    /// `M::up("...")` string literals from history.rs. HistoryManager::new needs
    /// an AppHandle, and history.rs stays untouched, so the test applies that
    /// same SQL through rusqlite_migration.
    fn history_migration_sql(src: &'static str) -> Vec<&'static str> {
        let mut out = Vec::new();
        let mut rest = src;
        while let Some(i) = rest.find("M::up(") {
            let trimmed = rest[i + "M::up(".len()..].trim_start();
            assert!(
                trimmed.starts_with('"'),
                "history migration is not a string literal"
            );
            let body = &trimmed[1..];
            let bytes = body.as_bytes();
            let mut end = 0;
            while end < bytes.len() {
                if bytes[end] == b'\\' {
                    end += 2;
                    continue;
                }
                if bytes[end] == b'"' {
                    break;
                }
                end += 1;
            }
            out.push(&body[..end]);
            rest = &body[end..];
        }
        out
    }

    #[test]
    fn upgrades_synthetic_0110_history_and_meetings_databases() {
        let dir = tempfile::tempdir().unwrap();

        let history_path = dir.path().join("history.db");
        let sqls = history_migration_sql(include_str!("history.rs"));
        assert_eq!(sqls.len(), 6);
        {
            let mut conn = Connection::open(&history_path).unwrap();
            let v0110 = Migrations::new(sqls[..4].iter().copied().map(M::up).collect());
            v0110.to_latest(&mut conn).unwrap();
            let v_before: i32 = conn
                .pragma_query_value(None, "user_version", |r| r.get(0))
                .unwrap();
            assert_eq!(v_before, 4);
            conn.execute(
                "INSERT INTO transcription_history (file_name, timestamp, saved, title, transcription_text, post_processed_text, post_process_prompt, post_process_requested)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                params!["take-0110-a.wav", 1_760_000_001_i64, true, "Take A", "hello world", Some("Hello world."), None::<String>, true],
            ).unwrap();
            conn.execute(
                "INSERT INTO transcription_history (file_name, timestamp, saved, title, transcription_text)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                params!["take-0110-b.wav", 1_760_000_002_i64, false, "Take B", "second take"],
            ).unwrap();
        }
        {
            let mut conn = Connection::open(&history_path).unwrap();
            let v_latest = Migrations::new(sqls.into_iter().map(M::up).collect());
            v_latest.to_latest(&mut conn).unwrap();
            let v_after: i32 = conn
                .pragma_query_value(None, "user_version", |r| r.get(0))
                .unwrap();
            assert_eq!(v_after, 6);
            let rows: Vec<(String, Option<String>, Option<String>)> = conn
                .prepare("SELECT transcription_text, app_name, detected_language FROM transcription_history ORDER BY id ASC")
                .unwrap()
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap();
            assert_eq!(
                rows,
                vec![
                    ("hello world".to_string(), None, None),
                    ("second take".to_string(), None, None),
                ]
            );
            conn.execute(
                "INSERT INTO transcription_history (file_name, timestamp, saved, title, transcription_text, app_name, detected_language)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params!["take-v6.wav", 1_760_000_003_i64, false, "Mail", "upgraded row", "Mail", "en"],
            ).unwrap();
        }

        let meetings_dir = dir.path().join("meetings");
        fs::create_dir_all(&meetings_dir).unwrap();
        let meetings_path = meetings_dir.join("meetings.db");
        {
            let mut conn = Connection::open(&meetings_path).unwrap();
            let v0110_m = Migrations::new(vec![
                M::up(
                    "CREATE TABLE meetings (
                        id INTEGER PRIMARY KEY,
                        started_at INTEGER NOT NULL,
                        ended_at INTEGER,
                        title TEXT NOT NULL,
                        status TEXT NOT NULL,
                        model_id TEXT NOT NULL,
                        saved INTEGER NOT NULL DEFAULT 0
                    );
                    CREATE TABLE meeting_segments (
                        id INTEGER PRIMARY KEY,
                        meeting_id INTEGER NOT NULL,
                        start_ms INTEGER NOT NULL,
                        end_ms INTEGER NOT NULL,
                        channel TEXT NOT NULL,
                        text TEXT NOT NULL
                    );",
                ),
                M::up(
                    "CREATE TABLE meeting_notes (
                        id INTEGER PRIMARY KEY,
                        meeting_id INTEGER NOT NULL,
                        kind TEXT NOT NULL,
                        text TEXT NOT NULL,
                        owner TEXT,
                        citations TEXT NOT NULL,
                        position INTEGER NOT NULL
                    );
                    CREATE INDEX meeting_notes_meeting ON meeting_notes(meeting_id, position);
                    CREATE TABLE meeting_notepad (
                        id INTEGER PRIMARY KEY,
                        meeting_id INTEGER NOT NULL,
                        at_ms INTEGER NOT NULL,
                        text TEXT NOT NULL
                    );
                    CREATE INDEX meeting_notepad_meeting ON meeting_notepad(meeting_id, at_ms);",
                ),
            ]);
            v0110_m.to_latest(&mut conn).unwrap();
            let mv_before: i32 = conn
                .pragma_query_value(None, "user_version", |r| r.get(0))
                .unwrap();
            assert_eq!(mv_before, 2);
            conn.execute(
                "INSERT INTO meetings (id, started_at, ended_at, title, status, model_id, saved)
                 VALUES (1, 1760001000, 1760002800, '0.11.0 Sync', 'notes_ready', 'parakeet', 1)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO meeting_segments (meeting_id, start_ms, end_ms, channel, text)
                 VALUES (1, 1000, 4000, 'me', 'Shipped 0.11.0 cleanly.')",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO meeting_notes (meeting_id, kind, text, owner, citations, position)
                 VALUES (1, 'decisions', 'Keep prior rows intact.', 'Me', '[1]', 0)",
                [],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO meeting_notepad (meeting_id, at_ms, text)
                 VALUES (1, 1500, 'check upgrade')",
                [],
            )
            .unwrap();
        }
        let store = MeetingsStore::open(dir.path()).unwrap();
        let conn = Connection::open(store.db_path()).unwrap();
        let mv_after: i32 = conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(mv_after as usize, MIGRATIONS.len());
        assert_eq!(store.meeting(1).unwrap().title, "0.11.0 Sync");
        assert_eq!(store.segments(1).unwrap().len(), 1);
        assert_eq!(store.notes(1).unwrap().len(), 1);
        assert_eq!(store.notepad(1).unwrap().len(), 1);
        let fid = store.create_folder("Product").unwrap();
        assert!(fid > 0);
        assert_eq!(store.list_folders().unwrap()[0].name, "Product");
        conn.execute(
            "INSERT INTO meeting_trash (meeting_id, deleted_at) VALUES (99, 1760003000)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO meeting_imports (source_hash, meeting_id, folder, source_relpath, raw_text, imported_at)
             VALUES ('sha256-test', 1, 'Imported', 'sync.md', '# Sync', 1760003001)",
            [],
        ).unwrap();
    }

    #[test]
    fn history_db_version_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let history_path = dir.path().join("history.db");
        {
            let mut conn = Connection::open(&history_path).unwrap();
            let sqls = history_migration_sql(include_str!("history.rs"));
            assert_eq!(sqls.len(), 6, "history.rs migration list changed");
            assert!(sqls[0].contains("transcription_history"));
            let migrations = Migrations::new(sqls.into_iter().map(M::up).collect());
            migrations.to_latest(&mut conn).unwrap();
            let version: i32 = conn
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .unwrap();
            assert_eq!(version, 6);
        }
        let before = fs::read(&history_path).unwrap();

        let store = MeetingsStore::open(dir.path()).unwrap();
        assert_eq!(
            store.db_path(),
            dir.path().join("meetings").join("meetings.db")
        );

        assert_eq!(fs::read(&history_path).unwrap(), before);
        let history = Connection::open(&history_path).unwrap();
        let version: i32 = history
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 6);
        let meetings_in_history: i64 = history
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'meetings'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(meetings_in_history, 0);

        let meetings = Connection::open(store.db_path()).unwrap();
        let meetings_version: i32 = meetings
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(meetings_version as usize, MIGRATIONS.len());
        let mode: String = meetings
            .pragma_query_value(None, "journal_mode", |row| row.get(0))
            .unwrap();
        assert_eq!(mode.to_ascii_lowercase(), "wal");
    }

    #[test]
    fn write_error_finalises_not_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let id = store.start_meeting("Standup", "model").unwrap();
        let path = dir.path().join("meetings").join("mic.wav");
        {
            let mut wav = AppendWav::create(&path).unwrap();
            wav.flush().unwrap();
        }
        // Read-only fd: the header is already consistent, so open does not
        // write, and the next append fails.
        let mut wav = AppendWav::from_file(File::open(&path).unwrap()).unwrap();
        let err = store.append_pcm(id, &mut wav, &[1, -2, 3, 4]);
        assert!(err.is_err(), "write error reported as success: {err:?}");
        assert!(wav.is_stopped());
        let row = store.meeting(id).unwrap();
        assert_eq!(row.status, "transcript_ready");
        assert!(row.ended_at.is_some());
        assert!(path.exists());

        let err2 = store.append_pcm(id, &mut wav, &[5]);
        let message = err2
            .expect_err("stopped writer reported success")
            .to_string();
        assert!(
            message.contains("stopped"),
            "later append was not refused: {message}"
        );
        let row = store.meeting(id).unwrap();
        assert_eq!(row.status, "transcript_ready");
    }

    #[test]
    fn reopening_store_keeps_live_recording_meeting() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let id = store.start_meeting("Live standup", "model").unwrap();
        let started = store.meeting(id).unwrap();
        assert_eq!(started.status, "recording");
        assert!(started.ended_at.is_none());

        // Commands reopen the store while the meeting is still recording.
        let reopened = MeetingsStore::open(dir.path()).unwrap();
        let still_live = reopened.meeting(id).unwrap();
        assert_eq!(still_live.status, "recording");
        assert!(still_live.ended_at.is_none());
    }

    #[test]
    fn recovery_uses_each_meetings_last_segment_or_start_and_skips_finished_rows() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        store
            .connection()
            .unwrap()
            .execute(
                "INSERT INTO meetings (id, started_at, ended_at, title, status, model_id) VALUES
                 (1, 100, NULL, 'Interrupted', 'recording', 'model'),
                 (2, 200, NULL, 'Empty', 'recording', 'model'),
                 (3, 300,  360, 'Finished', 'transcript_ready', 'model')",
                [],
            )
            .unwrap();
        // Write the latest segment first. The finished meeting has a longer one.
        store
            .insert_segment(1, 2_000, 5_900, MeetingChannel::Others, "later")
            .unwrap();
        store
            .insert_segment(1, 0, 2_000, MeetingChannel::Me, "earlier")
            .unwrap();
        store
            .insert_segment(3, 0, 45_000, MeetingChannel::Me, "other")
            .unwrap();
        let finished = store.meeting(3).unwrap();

        assert_eq!(store.recover_unfinished().unwrap(), 2);
        for (id, end) in [(1, 105), (2, 200)] {
            let row = store.meeting(id).unwrap();
            assert_eq!(row.ended_at, Some(end));
            assert_eq!(row.status, "transcript_ready");
        }
        assert_eq!(store.meeting(3).unwrap(), finished);
    }

    #[test]
    fn unfinished_meeting_row_recovers_on_startup_sweep() {
        let dir = tempfile::tempdir().unwrap();
        let id = {
            let store = MeetingsStore::open(dir.path()).unwrap();
            let id = store.start_meeting("Standup", "model").unwrap();
            let row = store.meeting(id).unwrap();
            assert_eq!(row.status, "recording");
            assert!(row.ended_at.is_none());
            let meeting_dir = dir.path().join("meetings").join(id.to_string());
            fs::create_dir_all(&meeting_dir).unwrap();
            fs::write(meeting_dir.join("mic.wav"), b"mic-audio").unwrap();
            fs::write(meeting_dir.join("system.wav"), b"system-audio").unwrap();
            id
        };

        let store = MeetingsStore::open(dir.path()).unwrap();
        assert_eq!(store.recover_unfinished().unwrap(), 1);
        let row = store.meeting(id).unwrap();
        assert_eq!(row.status, "transcript_ready");
        assert!(row.ended_at.is_some());
        assert_eq!(row.title, "Standup");
        assert_eq!(row.model_id, "model");
        assert_eq!(row.saved, 0);
        let meeting_dir = dir.path().join("meetings").join(id.to_string());
        assert_eq!(fs::read(meeting_dir.join("mic.wav")).unwrap(), b"mic-audio");
        assert_eq!(
            fs::read(meeting_dir.join("system.wav")).unwrap(),
            b"system-audio"
        );

        let ended = row.ended_at;
        drop(store);
        let store = MeetingsStore::open(dir.path()).unwrap();
        assert_eq!(store.recover_unfinished().unwrap(), 0);
        let again = store.meeting(id).unwrap();
        assert_eq!(again.status, "transcript_ready");
        assert_eq!(again.ended_at, ended);
    }

    fn note(kind: &str, text: &str, owner: Option<&str>, citations: Vec<i64>) -> StoredNote {
        StoredNote {
            kind: kind.to_string(),
            text: text.to_string(),
            owner: owner.map(str::to_string),
            citations,
        }
    }

    #[test]
    fn notes_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let id = store.start_meeting("Planning", "model").unwrap();
        let first = note("decision", "Ship on Friday", Some("Priya"), vec![1, 3]);
        let second = note("action", "Book the room", None, vec![2]);
        store
            .save_notes(id, &[first.clone(), second.clone()])
            .unwrap();
        assert_eq!(store.notes(id).unwrap(), vec![first, second]);
    }

    #[test]
    fn save_notes_replaces_and_is_per_meeting() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let a = store.start_meeting("A", "model").unwrap();
        let b = store.start_meeting("B", "model").unwrap();
        let a1 = note("decision", "A one", None, vec![1]);
        let a2 = note("action", "A two", None, vec![2]);
        let b1 = note("decision", "B one", None, vec![3]);
        store.save_notes(a, &[a1, a2]).unwrap();
        store.save_notes(b, &[b1.clone()]).unwrap();

        let replacement = note("risk", "A only", Some("Sam"), vec![4]);
        store.save_notes(a, &[replacement.clone()]).unwrap();
        assert_eq!(store.notes(a).unwrap(), vec![replacement]);
        assert_eq!(store.notes(b).unwrap(), vec![b1]);
    }

    #[test]
    fn notepad_points_ordered() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let id = store.start_meeting("Standup", "model").unwrap();
        store.add_notepad_point(id, 5000, "b").unwrap();
        store.add_notepad_point(id, 1000, "a").unwrap();
        store.add_notepad_point(id, 5000, "c").unwrap();
        assert_eq!(
            store.notepad(id).unwrap(),
            vec![
                (1000, "a".to_string()),
                (5000, "b".to_string()),
                (5000, "c".to_string()),
            ]
        );
    }

    #[test]
    fn version_1_db_upgrades_to_2() {
        let dir = tempfile::tempdir().unwrap();
        let meetings_dir = dir.path().join("meetings");
        fs::create_dir_all(&meetings_dir).unwrap();
        let path = meetings_dir.join("meetings.db");
        {
            let mut conn = Connection::open(&path).unwrap();
            let migrations = Migrations::new(vec![MIGRATIONS[0].clone()]);
            migrations.to_latest(&mut conn).unwrap();
            conn.execute(
                "INSERT INTO meetings
                 (id, started_at, ended_at, title, status, model_id, saved)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![
                    1i64,
                    1_700_000_000i64,
                    1_700_000_100i64,
                    "Old",
                    "transcript_ready",
                    "m",
                    0
                ],
            )
            .unwrap();
        }

        let store = MeetingsStore::open(dir.path()).unwrap();
        let conn = Connection::open(store.db_path()).unwrap();
        let version: i32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version as usize, MIGRATIONS.len());
        let row = store.meeting(1).unwrap();
        assert_eq!(row.title, "Old");
    }

    fn audio_dir(app_dir: &Path, id: i64) -> PathBuf {
        app_dir.join("meetings").join(id.to_string())
    }

    fn child_rows(store: &MeetingsStore, table: &str, id: i64) -> i64 {
        store
            .connection()
            .unwrap()
            .query_row(
                &format!("SELECT COUNT(*) FROM {table} WHERE meeting_id = ?1"),
                params![id],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn meeting_rows(store: &MeetingsStore, id: i64) -> i64 {
        store
            .connection()
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM meetings WHERE id = ?1",
                params![id],
                |row| row.get(0),
            )
            .unwrap()
    }

    /// A meeting with one segment, one note, one notepad point and both WAVs.
    fn full_meeting(store: &MeetingsStore, app_dir: &Path, title: &str) -> i64 {
        let id = store.start_meeting(title, "model").unwrap();
        store
            .connection()
            .unwrap()
            .execute(
                "INSERT INTO meeting_segments (meeting_id, start_ms, end_ms, channel, text)
                 VALUES (?1, 0, 1000, 'mic', ?2)",
                params![id, format!("{title} line")],
            )
            .unwrap();
        store
            .save_notes(id, &[note("decision", "ship", None, vec![1])])
            .unwrap();
        store.add_notepad_point(id, 1000, "point").unwrap();
        let audio = audio_dir(app_dir, id);
        fs::create_dir_all(&audio).unwrap();
        fs::write(audio.join("mic.wav"), b"mic").unwrap();
        fs::write(audio.join("system.wav"), b"system").unwrap();
        id
    }

    fn assert_full(store: &MeetingsStore, app_dir: &Path, id: i64) {
        assert_eq!(meeting_rows(store, id), 1, "meeting {id} row missing");
        assert_eq!(child_rows(store, "meeting_segments", id), 1);
        assert_eq!(child_rows(store, "meeting_notes", id), 1);
        assert_eq!(child_rows(store, "meeting_notepad", id), 1);
        let audio = audio_dir(app_dir, id);
        assert_eq!(fs::read(audio.join("mic.wav")).unwrap(), b"mic");
        assert_eq!(fs::read(audio.join("system.wav")).unwrap(), b"system");
    }

    fn assert_gone(store: &MeetingsStore, app_dir: &Path, id: i64) {
        assert_eq!(meeting_rows(store, id), 0, "meeting {id} row survived");
        assert_eq!(child_rows(store, "meeting_segments", id), 0);
        assert_eq!(child_rows(store, "meeting_notes", id), 0);
        assert_eq!(child_rows(store, "meeting_notepad", id), 0);
        assert!(!audio_dir(app_dir, id).exists(), "audio dir survived");
    }

    #[test]
    fn delete_meeting_removes_rows_and_files_only_of_that_meeting() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let a = full_meeting(&store, dir.path(), "A");
        let b = full_meeting(&store, dir.path(), "B");

        assert_eq!(store.delete_meeting(a).unwrap(), DeleteOutcome::Deleted);

        assert_gone(&store, dir.path(), a);
        assert_full(&store, dir.path(), b);
        assert_eq!(store.notes(b).unwrap().len(), 1);
        assert_eq!(store.notepad(b).unwrap().len(), 1);
        assert!(store.meeting(b).is_ok());
        assert!(dir.path().join("meetings").join("meetings.db").exists());
    }

    #[test]
    fn delete_missing_meeting_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let b = full_meeting(&store, dir.path(), "B");

        let err = store
            .delete_meeting(b + 100)
            .expect_err("missing id deleted");
        assert!(
            err.to_string().contains("not found"),
            "unexpected error: {err}"
        );

        assert_full(&store, dir.path(), b);
    }

    #[test]
    fn delete_meeting_without_audio_dir_succeeds() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let id = full_meeting(&store, dir.path(), "A");
        fs::remove_dir_all(audio_dir(dir.path(), id)).unwrap();

        assert_eq!(store.delete_meeting(id).unwrap(), DeleteOutcome::Deleted);
        assert_gone(&store, dir.path(), id);
    }

    #[cfg(unix)]
    #[test]
    fn failed_audio_delete_reports_left_dir_and_keeps_rows_gone() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let id = full_meeting(&store, dir.path(), "A");
        let audio = audio_dir(dir.path(), id);
        fs::create_dir_all(audio.join("sub")).unwrap();
        fs::write(audio.join("sub").join("mic.wav"), b"mic").unwrap();
        // Unlinking inside the meeting dir needs write on that dir. 0o555 denies
        // it while the parent meetings dir stays writable, so remove_dir_all fails.
        fs::set_permissions(&audio, fs::Permissions::from_mode(0o555)).unwrap();

        let outcome = store.delete_meeting(id);

        // Restore before asserting: a failed assert must not block tempdir cleanup.
        fs::set_permissions(&audio, fs::Permissions::from_mode(0o755)).unwrap();

        match outcome.unwrap() {
            DeleteOutcome::DeletedAudioLeft { dir: left, error } => {
                assert_eq!(left, audio);
                assert!(!error.is_empty(), "no reason given for the leftover dir");
            }
            other => panic!("expected DeletedAudioLeft, got {other:?}"),
        }
        assert_eq!(meeting_rows(&store, id), 0);
        assert_eq!(child_rows(&store, "meeting_segments", id), 0);
        assert_eq!(child_rows(&store, "meeting_notes", id), 0);
        assert_eq!(child_rows(&store, "meeting_notepad", id), 0);
        assert!(audio.exists());
    }

    #[test]
    fn newer_db_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let meetings_dir = dir.path().join("meetings");
        fs::create_dir_all(&meetings_dir).unwrap();
        let path = meetings_dir.join("meetings.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.pragma_update(None, "user_version", (MIGRATIONS.len() + 1) as i64)
                .unwrap();
        }

        let result = MeetingsStore::open(dir.path());
        assert!(result.is_err(), "a newer meetings.db was accepted");
    }

    fn segment(store: &MeetingsStore, meeting_id: i64, text: &str) {
        store
            .connection()
            .unwrap()
            .execute(
                "INSERT INTO meeting_segments (meeting_id, start_ms, end_ms, channel, text)
                 VALUES (?1, 0, 0, 'mic', ?2)",
                params![meeting_id, text],
            )
            .unwrap();
    }

    fn ids(meetings: &[Meeting]) -> Vec<i64> {
        meetings.iter().map(|m| m.id).collect()
    }

    #[test]
    fn search_matches_transcript_segment() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let a = store.start_meeting("Standup", "model").unwrap();
        let b = store.start_meeting("Planning", "model").unwrap();
        segment(&store, a, "a zebra crossed the car park");
        segment(&store, b, "nothing unusual happened");
        assert_eq!(ids(&store.search_meetings("zebra").unwrap()), vec![a]);
    }

    #[test]
    fn search_matches_action_item_note() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let _ = store.start_meeting("Standup", "model").unwrap();
        let b = store.start_meeting("Planning", "model").unwrap();
        store
            .save_notes(b, &[note("action", "Email the zebra report", None, vec![])])
            .unwrap();
        assert_eq!(ids(&store.search_meetings("zebra").unwrap()), vec![b]);
    }

    #[test]
    fn blank_query_lists_all_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let a = store.start_meeting("Older", "model").unwrap();
        let b = store.start_meeting("Newer", "model").unwrap();
        assert_eq!(ids(&store.list_meetings().unwrap()), vec![b, a]);
        assert_eq!(ids(&store.search_meetings("").unwrap()), vec![b, a]);
        assert_eq!(ids(&store.search_meetings("   ").unwrap()), vec![b, a]);
    }

    #[test]
    fn search_is_case_insensitive() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let a = store.start_meeting("Standup", "model").unwrap();
        segment(&store, a, "Zebra crossing closed");
        assert_eq!(ids(&store.search_meetings("ZEBRA").unwrap()), vec![a]);
    }

    #[test]
    fn wildcards_are_literal() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let sale = store.start_meeting("50% off", "model").unwrap();
        let plain = store.start_meeting("5000", "model").unwrap();
        assert_eq!(ids(&store.search_meetings("50%").unwrap()), vec![sale]);
        assert_eq!(ids(&store.search_meetings("5000").unwrap()), vec![plain]);

        let snake = store.start_meeting("snake_case plan", "model").unwrap();
        let camel = store.start_meeting("snakeXcase plan", "model").unwrap();
        assert_eq!(
            ids(&store.search_meetings("snake_case").unwrap()),
            vec![snake]
        );
        assert_eq!(
            ids(&store.search_meetings("snakeXcase").unwrap()),
            vec![camel]
        );
    }

    #[test]
    fn meeting_matching_twice_appears_once() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let first = store.start_meeting("Zebra review", "model").unwrap();
        let second = store.start_meeting("Standup", "model").unwrap();
        segment(&store, first, "the zebra is back");
        segment(&store, first, "another zebra line");
        segment(&store, second, "zebra again");
        assert_eq!(
            ids(&store.search_meetings("zebra").unwrap()),
            vec![second, first]
        );
    }

    #[test]
    fn segments_ordered_by_start_ms_then_id() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let id = store.start_meeting("Standup", "model").unwrap();
        store
            .insert_segment(id, 2000, 3000, MeetingChannel::Others, "later")
            .unwrap();
        store
            .insert_segment(id, 500, 1500, MeetingChannel::Me, "first-at-500")
            .unwrap();
        store
            .insert_segment(id, 500, 1200, MeetingChannel::Others, "second-at-500")
            .unwrap();

        let rows = store.segments(id).unwrap();
        let summary: Vec<(i64, &str, &str)> = rows
            .iter()
            .map(|r| (r.start_ms, r.channel.as_str(), r.text.as_str()))
            .collect();
        assert_eq!(
            summary,
            vec![
                (500, "me", "first-at-500"),
                (500, "others", "second-at-500"),
                (2000, "others", "later"),
            ]
        );
    }

    #[test]
    fn rename_meeting_status_and_replace_notepad_points_persist() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let id = store.start_meeting("Meeting", "model").unwrap();

        assert!(store.rename_meeting(id, "   ").is_err());
        let renamed = store.rename_meeting(id, "  Release planning  ").unwrap();
        assert_eq!(renamed, "Release planning");
        assert_eq!(store.meeting(id).unwrap().title, "Release planning");

        store.set_status(id, "notes_failed").unwrap();
        assert_eq!(store.meeting(id).unwrap().status, "notes_failed");

        store
            .replace_notepad_points(
                id,
                &[
                    (1_000, "First point".to_string()),
                    (2_500, "   ".to_string()),
                    (4_000, "Second point".to_string()),
                ],
            )
            .unwrap();
        assert_eq!(
            store.notepad(id).unwrap(),
            vec![
                (1_000, "First point".to_string()),
                (4_000, "Second point".to_string()),
            ]
        );
    }

    #[test]
    fn ac_b19o_previous_version_db_upgrades_and_defaults_system_audio_silent_false() {
        let dir = tempfile::tempdir().unwrap();
        let meetings_dir = dir.path().join("meetings");
        fs::create_dir_all(&meetings_dir).unwrap();
        let path = meetings_dir.join("meetings.db");
        {
            let mut conn = Connection::open(&path).unwrap();
            let prev_migrations = Migrations::new(MIGRATIONS[..6].to_vec());
            prev_migrations.to_latest(&mut conn).unwrap();
            let v_before: i32 = conn
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .unwrap();
            assert_eq!(v_before, 6);
            conn.execute(
                "INSERT INTO meetings (id, started_at, ended_at, title, status, model_id, saved)
                 VALUES (1, 1760001000, 1760002800, 'Pre-X3k Sync', 'transcript_ready', 'parakeet', 0)",
                [],
            )
            .unwrap();
        }

        let store = MeetingsStore::open(dir.path()).unwrap();
        let conn = Connection::open(store.db_path()).unwrap();
        let v_after: i32 = conn
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(v_after as usize, MIGRATIONS.len());
        assert!(
            !store.system_audio_silent(1).unwrap(),
            "upgraded meeting must default system_audio_silent to false"
        );
        let raw_flag: i64 = conn
            .query_row(
                "SELECT system_audio_silent FROM meetings WHERE id = 1",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(raw_flag, 0);
    }

    #[test]
    fn secure_clean_reports_busy_wal_checkpoint_and_clears_after_reader_drops() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let id = store.start_meeting("Sync", "parakeet").unwrap();
        store
            .insert_segment(id, 0, 1_000, MeetingChannel::Me, "Line one.")
            .unwrap();

        // Hold an active read transaction on a second connection so WAL truncation is busy.
        let reader = Connection::open(store.db_path()).unwrap();
        reader.execute_batch("BEGIN DEFERRED;").unwrap();
        let count: i64 = reader
            .query_row("SELECT COUNT(*) FROM meetings", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);

        // Write another frame so the WAL has data beyond the reader snapshot.
        store
            .insert_segment(id, 1_000, 2_000, MeetingChannel::Others, "Line two.")
            .unwrap();

        assert!(
            store.checkpoint_and_vacuum_secure().is_err(),
            "checkpoint_and_vacuum_secure must return Err while a reader holds the WAL"
        );

        drop(reader);

        store
            .checkpoint_and_vacuum_secure()
            .expect("checkpoint_and_vacuum_secure must succeed once the reader drops");
        let wal_path = store.db_path().with_file_name("meetings.db-wal");
        let wal_len = fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
        assert_eq!(wal_len, 0, "meetings.db-wal must be 0 bytes after clean");
    }

    #[test]
    fn failed_secure_clean_sets_pending_flag_and_retry_clears_it() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let id = store.start_meeting("Cleanup", "parakeet").unwrap();
        store
            .insert_segment(id, 0, 1_000, MeetingChannel::Me, "Line to remove.")
            .unwrap();
        assert!(!store.is_secure_clean_pending());

        // Hold an active read transaction on a second connection across the delete.
        let reader = Connection::open(store.db_path()).unwrap();
        reader.execute_batch("BEGIN DEFERRED;").unwrap();
        let count: i64 = reader
            .query_row("SELECT COUNT(*) FROM meetings", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 1);

        // Delete succeeds because rows are gone, while deferred clean sets the pending flag.
        let outcome = store.delete_meeting(id).unwrap();
        assert_eq!(outcome, DeleteOutcome::Deleted);
        assert!(
            store.is_secure_clean_pending(),
            "failed clean must set the pending flag"
        );

        // Retrying while the reader is still held fails and keeps the flag set.
        assert!(store.run_pending_secure_clean().is_err());
        assert!(
            store.is_secure_clean_pending(),
            "pending flag must stay set when retry fails"
        );

        drop(reader);

        // Once the reader drops, the pending runner succeeds, clears the flag, and zeroes WAL.
        assert_eq!(store.run_pending_secure_clean().unwrap(), true);
        assert!(
            !store.is_secure_clean_pending(),
            "pending flag must clear after clean succeeds"
        );
        let wal_path = store.db_path().with_file_name("meetings.db-wal");
        let wal_len = fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
        assert_eq!(wal_len, 0, "meetings.db-wal must be 0 bytes after retry");
        assert_eq!(store.run_pending_secure_clean().unwrap(), false);
    }

    #[test]
    fn daily_trash_purge_interval_stays_24h_across_10m_wakes() {
        assert_eq!(SECURE_CLEAN_RETRY_INTERVAL, Duration::from_secs(10 * 60));
        assert_eq!(
            DAILY_TRASH_PURGE_INTERVAL,
            Duration::from_secs(24 * 60 * 60)
        );
        assert!(!should_run_daily_purge(Duration::from_secs(10 * 60)));
        assert!(!should_run_daily_purge(Duration::from_secs(
            24 * 60 * 60 - 1
        )));
        assert!(should_run_daily_purge(Duration::from_secs(24 * 60 * 60)));
    }

    #[test]
    fn delete_segment_rows_scopes_to_meeting_and_preserves_other_rows() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let m1 = store.start_meeting("M1", "parakeet").unwrap();
        let m2 = store.start_meeting("M2", "parakeet").unwrap();

        let s1 = store
            .insert_segment(m1, 0, 1_000, MeetingChannel::Others, "hello")
            .unwrap();
        let s2 = store
            .insert_segment(m1, 100, 1_100, MeetingChannel::Me, "hello")
            .unwrap();
        let s3 = store
            .insert_segment(m2, 0, 1_000, MeetingChannel::Me, "keep me")
            .unwrap();

        assert_eq!(store.delete_segment_rows(m1, &[]).unwrap(), 0);
        // Attempting to delete m2's segment via m1 must not remove it.
        assert_eq!(store.delete_segment_rows(m1, &[s2, s3]).unwrap(), 1);

        let m1_segs = store.segments(m1).unwrap();
        assert_eq!(m1_segs.len(), 1);
        assert_eq!(m1_segs[0].id, s1);

        let m2_segs = store.segments(m2).unwrap();
        assert_eq!(m2_segs.len(), 1);
        assert_eq!(m2_segs[0].id, s3);
    }

    #[test]
    fn migration_8_keeps_v7_rows_writes_verified_backup_and_aborts_if_backup_fails() {
        let dir = tempfile::tempdir().unwrap();
        let meetings_dir = dir.path().join("meetings");
        fs::create_dir_all(&meetings_dir).unwrap();
        let db_path = meetings_dir.join("meetings.db");
        {
            let mut conn = Connection::open(&db_path).unwrap();
            let v7 = Migrations::new(MIGRATIONS[..7].to_vec());
            v7.to_latest(&mut conn).unwrap();
            let _: String = conn
                .pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get(0))
                .unwrap();
            conn.execute_batch(
                "INSERT INTO meeting_folders (id, name, created_at) VALUES (1, 'Product', 1700000000);
                 INSERT INTO meetings (id, started_at, ended_at, title, status, model_id, saved, folder_id, attendees)
                 VALUES (1, 1700000100, 1700001900, 'Alpha sync', 'notes_ready', 'parakeet', 1, 1, '[\"Alex\",\"Sam\"]'),
                        (2, 1700002000, NULL, 'Unfinished call', 'recording', 'parakeet', 0, NULL, NULL),
                        (3, 1700003000, 1700003600, 'Trashed sync', 'transcript_ready', 'parakeet', 0, NULL, NULL);
                 INSERT INTO meeting_segments (id, meeting_id, start_ms, end_ms, channel, text, speaker_label)
                 VALUES (10, 1, 0, 2000, 'me', 'Line one', 'me'),
                        (11, 2, 0, 1000, 'others', 'Live line', 'others'),
                        (12, 3, 0, 1500, 'me', 'Trashed line', 'me');
                 INSERT INTO meeting_notes (id, meeting_id, kind, text, owner, citations, position)
                 VALUES (20, 1, 'decision', 'Ship v8', 'Alex', '[10]', 0);
                 INSERT INTO meeting_notepad (id, meeting_id, at_ms, text)
                 VALUES (30, 1, 500, 'Check backup');
                 INSERT INTO meeting_trash (meeting_id, deleted_at) VALUES (3, 1700004000);",
            )
            .unwrap();
        }

        // First prove the data-loss rule on a sibling copy: when backup fails, migration 8 never runs.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let fail_dir = tempfile::tempdir().unwrap();
            let fail_mdir = fail_dir.path().join("meetings");
            fs::create_dir_all(&fail_mdir).unwrap();
            let fail_db = fail_mdir.join("meetings.db");
            fs::copy(&db_path, &fail_db).unwrap();
            fs::set_permissions(&fail_mdir, fs::Permissions::from_mode(0o555)).unwrap();
            let open_res = MeetingsStore::open(fail_dir.path());
            fs::set_permissions(&fail_mdir, fs::Permissions::from_mode(0o700)).unwrap();
            assert!(
                open_res.is_err(),
                "migration must refuse to run when pre-migration backup cannot be written"
            );
            let check_conn = Connection::open(&fail_db).unwrap();
            let uv: i64 = check_conn
                .pragma_query_value(None, "user_version", |r| r.get(0))
                .unwrap();
            assert_eq!(uv, 7, "failed backup must leave meetings.db at v7");
        }

        let store = MeetingsStore::open(dir.path()).unwrap();
        let bak_path = meetings_dir.join(format!("meetings.db.pre-v{}.bak", MIGRATIONS.len()));
        assert!(
            bak_path.is_file(),
            "pre-migration backup must exist beside meetings.db"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&bak_path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        let bak_conn = Connection::open(&bak_path).unwrap();
        let bak_integrity: String = bak_conn
            .pragma_query_value(None, "integrity_check", |r| r.get(0))
            .unwrap();
        assert_eq!(bak_integrity, "ok");
        let bak_uv: i64 = bak_conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(bak_uv, 7);

        let v8_conn = store.connection().unwrap();
        for table in [
            "meetings",
            "meeting_segments",
            "meeting_notes",
            "meeting_notepad",
            "meeting_folders",
            "meeting_trash",
        ] {
            let c_bak: i64 = bak_conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            let c_v8: i64 = v8_conn
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
                .unwrap();
            assert_eq!(c_v8, c_bak, "row count changed for {table}");
        }

        let (rev_counter, inst): (i64, String) = v8_conn
            .query_row(
                "SELECT rev, instance_id FROM meeting_rev WHERE id = 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(rev_counter, 1);
        assert_eq!(inst.len(), 32);
        let rows: Vec<(i64, i64, i64)> = v8_conn
            .prepare("SELECT id, rev, updated_at FROM meetings ORDER BY id ASC")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<rusqlite::Result<Vec<_>>>()
            .unwrap();
        assert_eq!(
            rows,
            vec![
                (1, 1, 1_700_001_900_000),
                (2, 0, 1_700_002_000_000),
                (3, 1, 1_700_003_600_000),
            ]
        );
    }

    #[test]
    fn migration_9_keeps_v8_rows_writes_verified_backup_and_aborts_if_backup_fails() {
        let dir = tempfile::tempdir().unwrap();
        let meetings_dir = dir.path().join("meetings");
        fs::create_dir_all(&meetings_dir).unwrap();
        let db_path = meetings_dir.join("meetings.db");
        {
            let mut conn = Connection::open(&db_path).unwrap();
            Migrations::new(MIGRATIONS[..8].to_vec())
                .to_latest(&mut conn)
                .unwrap();
            conn.execute_batch(
                "INSERT INTO meetings (id, started_at, ended_at, title, status, model_id)
                 VALUES (1, 1700000100, 1700001000, 'Finished fixture', 'notes_ready', 'parakeet'),
                        (2, 1700002000, NULL, 'Live fixture', 'recording', 'parakeet');
                 INSERT INTO meeting_segments (id, meeting_id, start_ms, end_ms, channel, text)
                 VALUES (10, 1, 0, 1000, 'me', 'Fixture speech'),
                        (11, 2, 0, 2000, 'others', '');",
            )
            .unwrap();
        }

        let version = |conn: &Connection| {
            conn.pragma_query_value(None, "user_version", |row| row.get::<_, i64>(0))
                .unwrap()
        };
        let rows = |conn: &Connection, sql: &str, columns: usize| {
            conn.prepare(sql)
                .unwrap()
                .query_map([], |row| {
                    (0..columns)
                        .map(|index| row.get::<_, rusqlite::types::Value>(index))
                        .collect::<rusqlite::Result<Vec<_>>>()
                })
                .unwrap()
                .collect::<rusqlite::Result<Vec<_>>>()
                .unwrap()
        };
        let fixture_rows = |conn: &Connection| {
            (
                rows(conn, "SELECT id, started_at, ended_at, title, status, model_id, saved, rev, updated_at FROM meetings ORDER BY id", 9),
                rows(conn, "SELECT id, meeting_id, start_ms, end_ms, channel, text FROM meeting_segments ORDER BY id", 6),
            )
        };
        let original = Connection::open(&db_path).unwrap();
        let expected = fixture_rows(&original);
        assert_eq!((expected.0.len(), expected.1.len()), (2, 2));
        drop(original);

        let bak_path = meetings_dir.join("meetings.db.pre-v9.bak");
        // A nonregular backup target is refused even under a privileged test runner.
        fs::create_dir(&bak_path).unwrap();
        let err = MeetingsStore::open(dir.path())
            .err()
            .expect("a blocked backup must abort migration 9");
        assert!(err
            .to_string()
            .contains("existing backup path is not a regular file"));
        let original = Connection::open(&db_path).unwrap();
        assert_eq!(version(&original), 8);
        assert!(original
            .prepare("SELECT transcription_state FROM meetings")
            .is_err());
        assert_eq!(fixture_rows(&original), expected);
        drop(original);
        fs::rename(&bak_path, meetings_dir.join("blocked-fixture-backup")).unwrap();

        let store = MeetingsStore::open(dir.path()).unwrap();
        let upgraded = store.connection().unwrap();
        assert_eq!(version(&upgraded), 9);
        assert_eq!(fixture_rows(&upgraded), expected);
        for id in [1, 2] {
            let state: i64 = upgraded
                .query_row(
                    "SELECT transcription_state FROM meetings WHERE id = ?1",
                    [id],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(state, 0);
            assert!(!store.all_chunks_failed(id).unwrap());
        }

        assert!(bak_path.is_file());
        let backup =
            Connection::open_with_flags(&bak_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        let integrity: String = backup
            .pragma_query_value(None, "integrity_check", |row| row.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
        assert_eq!(version(&backup), 8);
        assert_eq!(fixture_rows(&backup), expected);
    }

    #[test]
    fn migration_9_transcription_success_wins_and_failed_update_rolls_back_segment() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let fail_then_success = store.start_meeting("Failure first", "parakeet").unwrap();
        let success_then_fail = store.start_meeting("Success first", "parakeet").unwrap();
        let failed_only = store.start_meeting("Failure only", "parakeet").unwrap();
        let fail =
            |id, start| store.insert_failed_segment(id, start, start + 1000, MeetingChannel::Me);
        let succeed = |id, start| {
            store.insert_segment(
                id,
                start,
                start + 1000,
                MeetingChannel::Me,
                "Fixture speech",
            )
        };
        let conn = store.connection().unwrap();
        let state = |id: i64| -> i64 {
            conn.query_row(
                "SELECT transcription_state FROM meetings WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .unwrap()
        };

        fail(fail_then_success, 0).unwrap();
        assert_eq!(state(fail_then_success), 1);
        succeed(fail_then_success, 1000).unwrap();
        assert_eq!(state(fail_then_success), 2);
        assert!(!store.all_chunks_failed(fail_then_success).unwrap());

        succeed(success_then_fail, 0).unwrap();
        fail(success_then_fail, 1000).unwrap();
        assert_eq!(state(success_then_fail), 2);
        assert!(!store.all_chunks_failed(success_then_fail).unwrap());

        fail(failed_only, 0).unwrap();
        assert_eq!(state(failed_only), 1);
        assert!(store.all_chunks_failed(failed_only).unwrap());
        let before = store.segments(failed_only).unwrap();
        assert_eq!(before.len(), 1);
        conn.execute_batch(
            "CREATE TRIGGER reject_transcription_update BEFORE UPDATE OF transcription_state ON meetings
             BEGIN SELECT RAISE(ABORT, 'fixture outcome update refused'); END;",
        )
        .unwrap();
        let err = succeed(failed_only, 1000).unwrap_err();
        assert!(err.to_string().contains("fixture outcome update refused"));
        assert_eq!(state(failed_only), 1);
        assert_eq!(store.segments(failed_only).unwrap(), before);
    }

    #[test]
    fn s2_v7_migrations_refuse_v8_database_leaving_bytes_identical() {
        use sha2::{Digest, Sha256};

        let dir = tempfile::tempdir().unwrap();
        {
            let store = MeetingsStore::open(dir.path()).unwrap();
            let id = store.start_meeting("Recorded on v8", "parakeet").unwrap();
            store
                .insert_segment(id, 0, 1_500, MeetingChannel::Me, "Segment text")
                .unwrap();
            store.finalise(id, false).unwrap();
            store.checkpoint_and_vacuum_secure().unwrap();
        }
        let v8_src = dir.path().join("meetings/meetings.db");
        let copy_dir = tempfile::tempdir().unwrap();
        let copy_db = copy_dir.path().join("meetings.db");
        fs::copy(&v8_src, &copy_db).unwrap();

        let sha_before = format!("{:x}", Sha256::digest(fs::read(&copy_db).unwrap()));
        let err = {
            let mut conn = Connection::open(&copy_db).unwrap();
            conn.busy_timeout(Duration::from_secs(1)).unwrap();
            let _ = conn.execute_batch("PRAGMA secure_delete = ON;");
            let v7 = Migrations::new(MIGRATIONS[..7].to_vec());
            v7.to_latest(&mut conn)
                .expect_err("v7 migrations must refuse a v8 database")
        };
        let sha_after = format!("{:x}", Sha256::digest(fs::read(&copy_db).unwrap()));
        println!(
            "S2_V7_ON_V8_PROOF: err={err:?} sha256_before={sha_before} sha256_after={sha_after}"
        );
        assert!(
            format!("{err:?}").contains("DatabaseTooFarAhead"),
            "unexpected error: {err:?}"
        );
        assert_eq!(
            sha_after, sha_before,
            "v8 database bytes must stay identical"
        );
        assert!(!copy_dir.path().join("meetings.db-wal").exists());
    }

    fn backup_fixture(path: &Path, version: i64, marker: &str) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.pragma_update(None, "user_version", version).unwrap();
        conn.execute("CREATE TABLE fixture (marker TEXT NOT NULL)", [])
            .unwrap();
        conn.execute("INSERT INTO fixture VALUES (?1)", [marker])
            .unwrap();
        conn
    }

    fn assert_backup_replaced(dir: &Path, backup: &Path) {
        let db = dir.join("meetings.db");
        let conn = backup_fixture(&db, 8, "current database");
        assert_eq!(
            MeetingsStore::backup_before_migration(&conn, &db, 8, 9).unwrap(),
            backup
        );
        let copy = Connection::open_with_flags(backup, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
        let status: String = copy
            .pragma_query_value(None, "quick_check", |row| row.get(0))
            .expect("replacement must be a valid SQLite backup");
        assert_eq!(status, "ok");
        let version: i64 = copy
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 8);
        let marker: String = copy
            .query_row("SELECT marker FROM fixture", [], |row| row.get(0))
            .unwrap();
        assert_eq!(marker, "current database");
    }

    #[test]
    fn backup_replaces_valid_older_copy_with_fresh_one() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("meetings.db");
        let mut conn = Connection::open(&db).unwrap();
        Migrations::new(MIGRATIONS[..7].to_vec())
            .to_latest(&mut conn)
            .unwrap();
        let backup = MeetingsStore::backup_before_migration(&conn, &db, 7, 8).unwrap();

        conn.execute(
            "INSERT INTO meetings (id, started_at, title, status, model_id)
             VALUES (1, 1700000100, 'Recorded after first backup', 'notes_ready', 'fixture')",
            [],
        )
        .unwrap();

        assert_eq!(
            MeetingsStore::backup_before_migration(&conn, &db, 7, 8).unwrap(),
            backup
        );
        let copy = Connection::open_with_flags(&backup, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
        let title: String = copy
            .query_row("SELECT title FROM meetings WHERE id = 1", [], |row| {
                row.get(0)
            })
            .expect("fresh backup must include the meeting recorded after the first backup");
        assert_eq!(title, "Recorded after first backup");
    }

    #[test]
    fn backup_replaces_empty_copy() {
        let dir = tempfile::tempdir().unwrap();
        let backup = dir.path().join("meetings.db.pre-v9.bak");
        drop(File::create(&backup).unwrap());

        assert_backup_replaced(dir.path(), &backup);
    }

    #[test]
    fn backup_reuse_replaces_truncated_copy() {
        let dir = tempfile::tempdir().unwrap();
        let backup = dir.path().join("meetings.db.pre-v9.bak");
        drop(backup_fixture(&backup, 8, "truncated backup"));
        File::options()
            .write(true)
            .open(&backup)
            .unwrap()
            .set_len(100)
            .unwrap();

        assert_backup_replaced(dir.path(), &backup);
    }

    #[test]
    fn backup_reuse_replaces_wrong_version_without_writing_inspected_copy() {
        use std::io::Read;

        let dir = tempfile::tempdir().unwrap();
        let backup = dir.path().join("meetings.db.pre-v9.bak");
        drop(backup_fixture(&backup, 7, "wrong-version backup"));
        let before = fs::read(&backup).unwrap();
        // Keep the original inode after publication so we can detect an in-place write.
        let mut inspected = File::open(&backup).unwrap();

        assert_backup_replaced(dir.path(), &backup);
        let mut after = Vec::new();
        inspected.read_to_end(&mut after).unwrap();
        assert_eq!(after, before);
    }

    #[test]
    fn backup_reuse_replaces_non_sqlite_copy() {
        let dir = tempfile::tempdir().unwrap();
        let backup = dir.path().join("meetings.db.pre-v9.bak");
        fs::write(&backup, b"not a database").unwrap();

        assert_backup_replaced(dir.path(), &backup);
    }

    #[test]
    fn backup_reuse_rejects_directory() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("meetings.db");
        let conn = backup_fixture(&db, 8, "current database");
        let backup = dir.path().join("meetings.db.pre-v9.bak");
        fs::create_dir(&backup).unwrap();

        assert!(MeetingsStore::backup_before_migration(&conn, &db, 8, 9).is_err());
        assert!(backup.is_dir());
    }

    #[test]
    fn backup_rejects_corrupt_or_wrong_version_temp_copy_before_publishing() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("meetings.db");
        let conn = backup_fixture(&db, 8, "current database");
        let dest = dir.path().join("meetings.db.pre-v9.bak");

        // Corrupt / bad-bytes temp copy must be rejected before publish and removed.
        let err = MeetingsStore::backup_before_migration_with(
            &conn,
            &db,
            8,
            9,
            |_c, tmp_path, _f| {
                fs::write(tmp_path, b"corrupt-not-sqlite\x00\xff")?;
                Ok(())
            },
            |_| Ok(()),
        )
        .unwrap_err();
        assert!(
            !err.to_string().is_empty(),
            "corrupt temp backup must return an error"
        );
        assert!(
            !dest.exists(),
            "corrupt temp backup must never be published to dest"
        );
        assert!(
            fs::read_dir(dir.path())
                .unwrap()
                .filter_map(|e| e.ok())
                .all(|e| !e.file_name().to_string_lossy().ends_with(".bak.tmp")),
            "failed temp backup must be cleaned up"
        );

        // A valid SQLite file with wrong user_version must also be rejected before publish.
        assert!(MeetingsStore::backup_before_migration_with(
            &conn,
            &db,
            8,
            9,
            |_c, tmp_path, _f| {
                drop(backup_fixture(tmp_path, 7, "wrong version"));
                Ok(())
            },
            |_| Ok(()),
        )
        .is_err());
        assert!(!dest.exists());
    }

    #[test]
    fn backup_syncs_parent_dir_after_publish_and_propagates_sync_error() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("meetings.db");
        let conn = backup_fixture(&db, 8, "current database");
        let dest = dir.path().join("meetings.db.pre-v9.bak");

        let mut synced_after_publish = false;
        let published = MeetingsStore::backup_before_migration_with(
            &conn,
            &db,
            8,
            9,
            MeetingsStore::vacuum_and_sync_backup_tmp,
            |parent| {
                assert_eq!(parent, dir.path());
                assert!(
                    dest.exists(),
                    "parent directory sync must run after backup is published"
                );
                synced_after_publish = true;
                Ok(())
            },
        )
        .unwrap();
        assert_eq!(published, dest);
        assert!(
            synced_after_publish,
            "parent directory must be synced after publishing a fresh backup"
        );

        // Replacement path must also sync parent dir and propagate sync failures.
        let mut replace_sync_called = false;
        let sync_err = MeetingsStore::backup_before_migration_with(
            &conn,
            &db,
            8,
            9,
            MeetingsStore::vacuum_and_sync_backup_tmp,
            |_parent| {
                replace_sync_called = true;
                Err(anyhow!("simulated dir sync failure"))
            },
        )
        .unwrap_err();
        assert!(replace_sync_called);
        assert!(sync_err.to_string().contains("simulated dir sync failure"));

        // Direct check on real sync_backup_dir: succeeds on real dir, errors on missing dir (Unix).
        MeetingsStore::sync_backup_dir(dir.path()).unwrap();
        #[cfg(unix)]
        assert!(MeetingsStore::sync_backup_dir(&dir.path().join("missing-folder")).is_err());
    }

    #[test]
    fn backup_lifecycle_0600_replace_stale_tmp_and_14_day_sweep() {
        assert_eq!(BACKUP_RETENTION_DAYS, 14);
        let dir = tempfile::tempdir().unwrap();
        let mdir = dir.path().join("meetings");
        fs::create_dir_all(&mdir).unwrap();
        let db_path = mdir.join("meetings.db");
        let target_version = MIGRATIONS.len();
        let backup_name = format!("meetings.db.pre-v{target_version}.bak");
        {
            let mut conn = Connection::open(&db_path).unwrap();
            Migrations::new(MIGRATIONS[..7].to_vec())
                .to_latest(&mut conn)
                .unwrap();
            conn.execute(
                "INSERT INTO meetings (id, started_at, ended_at, title, status, model_id, saved)
                 VALUES (1, 1700000100, 1700000700, 'Step check', 'notes_ready', 'parakeet', 0)",
                [],
            )
            .unwrap();

            // F2 step-by-step 0600 check: precreated empty tmp -> vacuum+sync tmp -> hard-linked final .bak.
            let step_tmp = mdir.join(format!(".meetings.db.pre-v{target_version}.step.bak.tmp"));
            let step_dest = mdir.join(&backup_name);
            let tmp_f = MeetingsStore::precreate_backup_tmp(&step_tmp).unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    fs::symlink_metadata(&step_tmp)
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o600
                );
            }
            MeetingsStore::vacuum_and_sync_backup_tmp(&conn, &step_tmp, &tmp_f).unwrap();
            drop(tmp_f);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    fs::symlink_metadata(&step_tmp)
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o600
                );
            }
            MeetingsStore::publish_backup_tmp(&step_tmp, &step_dest).unwrap();
            assert!(!step_tmp.exists());
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    fs::symlink_metadata(&step_dest)
                        .unwrap()
                        .permissions()
                        .mode()
                        & 0o777,
                    0o600
                );
            }
        }

        // Seed a stale .bak.tmp, an expired backup, a recent backup, and the backup to replace.
        let stale_tmp = mdir.join(format!(
            ".meetings.db.pre-v{target_version}.99999.0.bak.tmp"
        ));
        fs::write(&stale_tmp, b"partial-crash").unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&stale_tmp)
            .unwrap()
            .set_modified(std::time::SystemTime::now() - Duration::from_secs(2 * 3_600))
            .unwrap();
        let old_15d = mdir.join("meetings.db.pre-v6.bak");
        let fresh_13d = mdir.join("meetings.db.pre-v7.bak");
        fs::write(&old_15d, b"old-backup").unwrap();
        fs::write(&fresh_13d, b"recent-backup").unwrap();
        let now = std::time::SystemTime::now();
        fs::OpenOptions::new()
            .write(true)
            .open(&old_15d)
            .unwrap()
            .set_modified(now - Duration::from_secs(15 * 86_400))
            .unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&fresh_13d)
            .unwrap()
            .set_modified(now - Duration::from_secs(13 * 86_400))
            .unwrap();

        let migration_backup = mdir.join(&backup_name);
        fs::OpenOptions::new()
            .write(true)
            .open(&migration_backup)
            .unwrap()
            .set_modified(now - Duration::from_secs(86_400))
            .unwrap();
        let mtime_before = fs::symlink_metadata(&migration_backup)
            .unwrap()
            .modified()
            .unwrap();
        #[cfg(unix)]
        let ino_before = {
            use std::os::unix::fs::MetadataExt;
            fs::symlink_metadata(&migration_backup).unwrap().ino()
        };

        let _store = MeetingsStore::open(dir.path()).unwrap();
        assert!(
            !stale_tmp.exists(),
            "stale .bak.tmp must be swept at startup"
        );
        assert!(
            !old_15d.exists(),
            "15-day-old .bak must be removed at startup"
        );
        assert!(
            fresh_13d.is_file(),
            "13-day-old .bak must be kept at startup"
        );
        let replaced = fs::symlink_metadata(&migration_backup).unwrap();
        assert!(
            replaced.modified().unwrap() > mtime_before,
            "{backup_name} must have a fresh mtime"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::{MetadataExt, PermissionsExt};
            assert_ne!(
                replaced.ino(),
                ino_before,
                "{backup_name} must be replaced rather than rewritten in place"
            );
            assert_eq!(replaced.permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn condition1_live_recording_segment_inserts_succeed_fast_and_markdown_file_is_ignored() {
        assert!(
            !format!("{:?}", MIGRATIONS[8])
                .to_ascii_uppercase()
                .contains("CREATE TRIGGER"),
            "migration 9 gained a trigger; the condition1 baseline would mis-measure migration 8"
        );
        let n_inserts = 200usize;
        let run_bench = |store: &MeetingsStore, live_id: i64| -> (Duration, f64) {
            // Warm WAL/page cache with one segment, then measure 200 recording inserts.
            store
                .insert_segment(live_id, 0, 500, MeetingChannel::Me, "Warmup")
                .unwrap();
            let t0 = std::time::Instant::now();
            for i in 1..=n_inserts {
                let s_ms = (i as i64) * 1_000;
                store
                    .insert_segment(
                        live_id,
                        s_ms,
                        s_ms + 900,
                        if i % 2 == 0 {
                            MeetingChannel::Me
                        } else {
                            MeetingChannel::Others
                        },
                        "Live spoken line during active recording",
                    )
                    .unwrap();
            }
            let elapsed = t0.elapsed();
            let us = elapsed.as_secs_f64() * 1_000_000.0 / (n_inserts as f64);
            (elapsed, us)
        };

        // Include migration 9 for segment writes while excluding migration 8's triggers.
        let v7_dir = tempfile::tempdir().unwrap();
        let v7_db = v7_dir.path().join("meetings.db");
        {
            let mut conn = Connection::open(&v7_db).unwrap();
            Migrations::new(
                MIGRATIONS[..7]
                    .iter()
                    .cloned()
                    .chain(std::iter::once(MIGRATIONS[8].clone()))
                    .collect(),
            )
            .to_latest(&mut conn)
            .unwrap();
            let _: String = conn
                .pragma_update_and_check(None, "journal_mode", "WAL", |r| r.get(0))
                .unwrap();
            conn.execute_batch("PRAGMA recursive_triggers = ON;")
                .unwrap();
        }
        let v7_store = MeetingsStore { db_path: v7_db };
        let v7_live = v7_store
            .start_meeting("Live v7 baseline", "parakeet")
            .unwrap();
        let (v7_elapsed, v7_us) = run_bench(&v7_store, v7_live);
        assert_eq!(v7_store.segments(v7_live).unwrap().len(), n_inserts + 1);

        // 2. v8 with Migration 8 triggers installed:
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        {
            let conn = store.connection().unwrap();
            conn.execute_batch("PRAGMA recursive_triggers = ON;")
                .unwrap();
        }
        let live_id = store.start_meeting("Live call", "parakeet").unwrap();
        let (v8_elapsed, v8_us) = run_bench(&store, live_id);
        let delta_us = v8_us - v7_us;
        println!(
            "CONDITION1_V7_BASELINE: {n_inserts} inserts in {:?} ({v7_us:.1} us/insert)",
            v7_elapsed
        );
        println!(
            "CONDITION1_RECORDING_INSERT_COST: {n_inserts} inserts in {:?} ({v8_us:.1} us/insert, delta_vs_v7={delta_us:+.1} us/insert)",
            v8_elapsed
        );
        assert_eq!(store.segments(live_id).unwrap().len(), n_inserts + 1);

        let conn = store.connection().unwrap();
        conn.execute_batch("PRAGMA recursive_triggers = ON;")
            .unwrap();
        let (rev_during_rec, live_row_rev): (i64, i64) = conn
            .query_row(
                "SELECT (SELECT rev FROM meeting_rev WHERE id = 1), rev FROM meetings WHERE id = ?1",
                params![live_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!((rev_during_rec, live_row_rev), (0, 0));

        // Finalising enters the feed once; markdown_file and no-op updates never bump rev.
        store.finalise(live_id, false).unwrap();
        let rev_after_fin: i64 = conn
            .query_row("SELECT rev FROM meeting_rev WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rev_after_fin, 1);

        store
            .set_meeting_markdown_file(live_id, Some("2026-12-02-live-call.md"))
            .unwrap();
        conn.execute(
            "UPDATE meetings SET title = title WHERE id = ?1",
            params![live_id],
        )
        .unwrap();
        let rev_after_noop: i64 = conn
            .query_row("SELECT rev FROM meeting_rev WHERE id = 1", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            rev_after_noop, 1,
            "markdown_file and no-op updates must not bump meeting_rev"
        );
    }
}

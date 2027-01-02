//! Local-only meeting notes pipeline: rolling pieces during a meeting,
//! after-Stop note generation, title writing, audio retention cleanup,
//! Markdown folder sync, startup recovery of interrupted jobs, and snapshot
//! construction.
//!
//! All generation runs exclusively on-device using the local clean-up model;
//! this module performs no network requests and touches no cloud providers.

#![cfg(feature = "meetings")]

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

#[cfg(any(test, not(target_os = "macos")))]
use anyhow::anyhow;
use anyhow::Result;
use chrono::{DateTime, Local, TimeZone};
use serde::{Deserialize, Serialize};
use specta::Type;
use tauri::{AppHandle, Emitter, Manager};

use crate::managers::audio::AudioRecordingManager;
use crate::managers::meetings::{MeetingSegment, MeetingsStore, StoredNote};
use crate::managers::model::ModelManager;
use crate::meeting_controller::{
    OPEN_CONSENT_EVENT, SEGMENTS_REMOVED_EVENT, SEGMENT_EVENT, STATE_EVENT,
};
use crate::meeting_feed::pending_chunk_count;
use crate::meeting_notes::{build_notes_prompt, parse_notes_reply, NoteKind, PromptSegment};
use crate::meeting_notes_merge::merge_pieces;
use crate::meeting_notes_pieces::{
    estimate_tokens, is_one_shot, piece_budget, plan_pieces, SEGMENT_TAG_TOKENS,
};
use crate::meeting_notes_runner::{
    log_notes_stage, DeadlineNotes, NotesGenerator, NotesTimedOut, DEFAULT_LOCAL_NOTES_N_CTX,
    NOTEPAD_KIND,
};
use crate::meeting_notes_v42::{
    generate_left_out_reasons, load_left_out_spans, parse_template_headings,
    run_notes_with_quality_and_words_with_progress, save_left_out_spans,
};
use crate::meeting_retention::{maybe_remove_audio_after_notes, sync_meeting_markdown_file};
use crate::settings::{self, LOCAL_LLM_DEFAULT_MODEL_ID, LOCAL_LLM_PROVIDER_ID};

/// Canonical event names shared with the frontend (`src/components/meetings/meetingEvents.ts`).
pub const MEETING_SEGMENT_EVENT: &str = SEGMENT_EVENT;
pub const MEETING_SEGMENTS_REMOVED_EVENT: &str = SEGMENTS_REMOVED_EVENT;
pub const MEETING_STATE_EVENT: &str = STATE_EVENT;
pub const MEETINGS_OFFER_EVENT: &str = "meetings-offer";
pub const MEETINGS_OPEN_CONSENT_EVENT: &str = OPEN_CONSENT_EVENT;
pub const MEETING_NOTES_PROGRESS_EVENT: &str = "meeting-notes-progress";
pub const MEETING_NOTES_SO_FAR_EVENT: &str = "meeting-notes-so-far";
pub const MEETING_NOTES_READY_EVENT: &str = "meeting-notes-ready";
pub const MEETING_NOTES_FAILED_EVENT: &str = "meeting-notes-failed";
pub const MEETING_NOTES_FALLBACK_EVENT: &str = "meeting-notes-fallback";
pub const MEETING_SPEAKERS_READY_EVENT: &str = "meeting-speakers-ready";
pub const MEETING_EXTRAS_READY_EVENT: &str = "meeting-extras-ready";

/// Minimum new spoken span (5 minutes) required before mapping a rolling piece.
pub const ROLLING_MIN_NEW_SPAN_MS: i64 = 300_000;
/// Polling interval for the rolling notes ticker while recording.
pub const ROLLING_TICK_SECS: u64 = 60;
/// Yield threshold: skip rolling tick if more than 2 audio chunks wait in the queue.
pub const ROLLING_MAX_PENDING_CHUNKS: usize = 2;
/// Maximum runtime allowed for an in-flight rolling piece once dictation starts.
pub const ROLLING_DICTATION_CUT_SECS: u64 = 30;
/// Default throughput estimate (tokens/second) before any piece has been timed.
pub const DEFAULT_TOKENS_PER_SEC: f64 = 20.0;
/// Maximum word count for a model-written meeting title.
pub const MAX_AUTO_TITLE_WORDS: usize = 6;
/// Minimum 3+-letter word overlap fraction for `from_notepad = true`.
pub const NOTEPAD_OVERLAP_RATIO: f64 = 0.60;

/// Machine-readable reason when meeting notes could not be generated.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum NotesFailReason {
    NoModel,
    Unavailable,
    Interrupted,
    Failed,
    TimedOut,
    TranscriptionFailed,
}

impl NotesFailReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoModel => "no_model",
            Self::Unavailable => "unavailable",
            Self::Interrupted => "interrupted",
            Self::Failed => "failed",
            Self::TimedOut => "timed_out",
            Self::TranscriptionFailed => "transcription_failed",
        }
    }
}

/// Wire payload for `meeting-notes-progress`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct NotesProgressPayload {
    pub meeting_id: i64,
    pub phase: String,
    pub elapsed_secs: u64,
    pub estimate_secs: Option<u64>,
    pub progress_label: String,
    pub calls_done: u32,
    pub calls_total: u32,
}

/// Wire payload for `meeting-notes-so-far`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct NotesSoFarPayload {
    pub meeting_id: i64,
    pub lines: Vec<PipelineNoteLine>,
}

/// Wire payload for `meeting-notes-ready`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct NotesReadyPayload {
    pub meeting_id: i64,
    pub time_to_notes_secs: u64,
    pub title: String,
}

/// Wire payload for `meeting-notes-failed`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct NotesFailedPayload {
    pub meeting_id: i64,
    pub reason: String,
}

/// Wire payload for `meeting-speakers-ready` (emitted only when `speaker-split` runs).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct SpeakersReadyPayload {
    pub meeting_id: i64,
    pub speaker_count: usize,
}

/// Wire payload for `meeting-extras-ready` (left-out reasons, retention, Markdown, to-dos, Ask index).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct ExtrasReadyPayload {
    pub meeting_id: i64,
    pub left_out_count: usize,
}

/// One persisted left-out span returned inside `PipelineNotesSnapshot` (`AC-X26`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct LeftOutRecordDto {
    pub start_ms: i64,
    pub end_ms: i64,
    pub category: String,
    pub topic: String,
    pub reason: String,
    pub segment_ids: Vec<i64>,
}

/// One cited note line in snapshots and live rolling updates.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct PipelineNoteLine {
    pub kind: String,
    pub text: String,
    pub owner: Option<String>,
    pub start_ms: Option<i64>,
    pub from_notepad: bool,
}

/// Snapshot returned to meeting views, matching `MeetingNotesSnapshotDto`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct PipelineNotesSnapshot {
    pub meeting_id: i64,
    #[serde(default)]
    pub notes_without_transcript: bool,
    pub state: String,
    pub progress_label: Option<String>,
    pub progress_step: Option<u32>,
    pub progress_total: Option<u32>,
    pub elapsed_secs: u64,
    pub estimate_secs: Option<u64>,
    pub time_to_notes_secs: Option<u64>,
    pub failure_reason: Option<String>,
    pub notepad_text: String,
    pub lines: Vec<PipelineNoteLine>,
    pub oversized_count: usize,
    pub left_out: Vec<LeftOutRecordDto>,
}

/// Extension hooks reserved for calendar title / speaker labels / left-out spans.
/// Each hook is a no-op when `None`.
#[derive(Clone, Debug, Default)]
pub struct AfterStopHooks {
    pub calendar_title: Option<String>,
}

/// Runtime options passed into the after-Stop notes pipeline.
#[derive(Clone, Debug, Default)]
pub struct AfterStopConfig {
    pub delete_audio_after_notes: bool,
    pub save_notes_as_markdown: bool,
    pub notes_markdown_folder: Option<PathBuf>,
    pub custom_words: Vec<String>,
    pub template_body: Option<String>,
    pub hooks: AfterStopHooks,
}

/// Outcome of a single after-Stop run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AfterStopOutcome {
    /// Zero non-empty transcript segments; status stays `transcript_ready`.
    Empty,
    /// Notes generated, persisted, titled, retention-applied, and synced.
    Ready {
        title: String,
        notes_count: usize,
        used_rolling_pieces: bool,
        markdown_path: Option<PathBuf>,
        time_to_notes_secs: u64,
    },
    /// Notes failed; status set to `notes_failed`, transcript/notepad/audio kept.
    Failed { reason: NotesFailReason },
}

/// Mapped rolling piece entry: `((kind, owner), text, cited_segment_ids)`.
pub type MappedPieceLine = ((NoteKind, Option<String>), String, Vec<i64>);

/// Per-meeting in-memory pipeline state.
#[derive(Clone, Debug)]
pub struct JobState {
    pub pieces: Vec<Vec<MappedPieceLine>>,
    pub last_segment_id: i64,
    pub last_segment_end_ms: i64,
    pub running: bool,
    pub renamed: bool,
    pub cancel: Arc<AtomicBool>,
    pub phase: String,
    pub elapsed_secs: u64,
    pub estimate_secs: Option<u64>,
    pub calls_done: u32,
    pub calls_total: u32,
    pub time_to_notes_secs: Option<u64>,
    pub last_failure_reason: Option<NotesFailReason>,
    pub so_far_lines: Vec<PipelineNoteLine>,
    pub measured_tok_per_sec: f64,
}

impl Default for JobState {
    fn default() -> Self {
        Self {
            pieces: Vec::new(),
            last_segment_id: 0,
            last_segment_end_ms: 0,
            running: false,
            renamed: false,
            cancel: Arc::new(AtomicBool::new(false)),
            phase: "idle".to_string(),
            elapsed_secs: 0,
            estimate_secs: None,
            calls_done: 0,
            calls_total: 0,
            time_to_notes_secs: None,
            last_failure_reason: None,
            so_far_lines: Vec::new(),
            measured_tok_per_sec: DEFAULT_TOKENS_PER_SEC,
        }
    }
}

/// Managed Tauri state holding per-meeting pipeline jobs and rolling tickers.
#[derive(Default)]
pub struct MeetingPipelineState {
    jobs: Mutex<HashMap<i64, JobState>>,
    rolling_cancel: Mutex<HashMap<i64, Arc<AtomicBool>>>,
}

impl MeetingPipelineState {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock_jobs(&self) -> std::sync::MutexGuard<'_, HashMap<i64, JobState>> {
        self.jobs.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn lock_rolling(&self) -> std::sync::MutexGuard<'_, HashMap<i64, Arc<AtomicBool>>> {
        self.rolling_cancel
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Atomically claim the after-Stop job slot for `meeting_id`.
    /// Returns `false` if a job is already running for that meeting.
    pub fn try_begin_job(&self, meeting_id: i64, estimate_secs: Option<u64>) -> bool {
        let mut jobs = self.lock_jobs();
        let entry = jobs.entry(meeting_id).or_default();
        if entry.running {
            return false;
        }
        entry.running = true;
        entry.cancel.store(false, Ordering::Relaxed);
        entry.phase = "finishing".to_string();
        entry.elapsed_secs = 0;
        entry.estimate_secs = estimate_secs;
        entry.calls_done = 0;
        entry.calls_total = 1;
        entry.last_failure_reason = None;
        true
    }

    pub fn update_progress(
        &self,
        meeting_id: i64,
        elapsed_secs: u64,
        estimate_secs: Option<u64>,
        calls_done: u32,
        calls_total: u32,
    ) {
        let mut jobs = self.lock_jobs();
        let entry = jobs.entry(meeting_id).or_default();
        entry.elapsed_secs = elapsed_secs;
        if estimate_secs.is_some() {
            entry.estimate_secs = estimate_secs;
        }
        entry.calls_done = calls_done;
        entry.calls_total = calls_total.max(1);
    }

    pub fn finish_job_ready(&self, meeting_id: i64, time_to_notes_secs: u64) {
        let mut jobs = self.lock_jobs();
        let entry = jobs.entry(meeting_id).or_default();
        entry.running = false;
        entry.phase = "ready".to_string();
        entry.elapsed_secs = time_to_notes_secs;
        entry.time_to_notes_secs = Some(time_to_notes_secs);
        entry.last_failure_reason = None;
    }

    pub fn finish_job_failed(&self, meeting_id: i64, reason: NotesFailReason) {
        let mut jobs = self.lock_jobs();
        let entry = jobs.entry(meeting_id).or_default();
        entry.running = false;
        entry.phase = "failed".to_string();
        entry.last_failure_reason = Some(reason);
    }

    pub fn finish_job_empty(&self, meeting_id: i64) {
        let mut jobs = self.lock_jobs();
        let entry = jobs.entry(meeting_id).or_default();
        entry.running = false;
        entry.phase = "idle".to_string();
        entry.last_failure_reason = None;
    }

    pub fn mark_renamed(&self, meeting_id: i64) {
        let mut jobs = self.lock_jobs();
        jobs.entry(meeting_id).or_default().renamed = true;
    }

    pub fn is_renamed(&self, meeting_id: i64) -> bool {
        self.lock_jobs()
            .get(&meeting_id)
            .map(|j| j.renamed)
            .unwrap_or(false)
    }

    pub fn is_running(&self, meeting_id: i64) -> bool {
        self.lock_jobs()
            .get(&meeting_id)
            .map(|j| j.running)
            .unwrap_or(false)
    }

    pub fn snapshot_job(&self, meeting_id: i64) -> Option<JobState> {
        self.lock_jobs().get(&meeting_id).cloned()
    }

    pub fn register_rolling(&self, meeting_id: i64) -> Arc<AtomicBool> {
        let cancel = Arc::new(AtomicBool::new(false));
        let mut rolling = self.lock_rolling();
        if let Some(prev) = rolling.insert(meeting_id, Arc::clone(&cancel)) {
            prev.store(true, Ordering::Relaxed);
        }
        cancel
    }

    pub fn stop_rolling(&self, meeting_id: i64) {
        if let Some(cancel) = self.lock_rolling().remove(&meeting_id) {
            cancel.store(true, Ordering::Relaxed);
        }
    }
}

/// Format countdown/count-up label for the finishing-notes progress bar.
/// Counts down to 0 while `elapsed_secs <= estimate_secs`, then counts up past the estimate.
pub fn format_finishing_label(elapsed_secs: u64, estimate_secs: Option<u64>) -> String {
    match estimate_secs {
        Some(est) if est > 0 && elapsed_secs <= est => {
            let remaining = est.saturating_sub(elapsed_secs);
            format!("Finishing notes: {remaining} s")
        }
        _ => format!("Finishing notes: {elapsed_secs} s"),
    }
}

/// Estimate after-Stop generation seconds from unmapped transcript tokens and measured tok/s.
pub fn estimate_seconds_remaining(tokens_left: usize, tok_per_sec: f64) -> u64 {
    let rate = if tok_per_sec.is_finite() && tok_per_sec >= 1.0 {
        tok_per_sec
    } else {
        DEFAULT_TOKENS_PER_SEC
    };
    let reply_budget = 256.0;
    let prompt_overhead = (tokens_left as f64) / (rate * 6.0);
    let secs = (reply_budget / rate + prompt_overhead).ceil() as u64;
    secs.max(1)
}

/// Normalize stored note kinds to singular (`summary`, `decision`, `action`, `question`).
pub fn normalize_note_kind(kind: &str) -> &str {
    match kind {
        "summary" => "summary",
        "decision" | "decisions" => "decision",
        "action" | "actions" => "action",
        "question" | "questions" => "question",
        other => other,
    }
}

fn kind_to_singular(kind: NoteKind) -> &'static str {
    match kind {
        NoteKind::Summary => "summary",
        NoteKind::Decision => "decision",
        NoteKind::Action => "action",
        NoteKind::Question => "question",
    }
}

fn significant_words(text: &str) -> HashSet<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .map(|w| w.to_lowercase())
        .filter(|w| w.chars().count() >= 3)
        .collect()
}

/// True when at least 60% of any notepad point's 3+-letter words appear in `line_text`.
pub fn matches_notepad_point(line_text: &str, notepad_points: &[String]) -> bool {
    let line_words = significant_words(line_text);
    if line_words.is_empty() {
        return false;
    }
    for point in notepad_points {
        let point_words = significant_words(point);
        if point_words.is_empty() {
            continue;
        }
        let hits = point_words
            .iter()
            .filter(|w| line_words.contains(*w))
            .count();
        if (hits as f64) / (point_words.len() as f64) >= NOTEPAD_OVERLAP_RATIO {
            return true;
        }
    }
    false
}

/// Split stored notepad rows into individual points, remaining backward-compatible
/// with legacy single-row `at_ms = 0` newline-delimited storage.
pub fn read_notepad_points(store: &MeetingsStore, meeting_id: i64) -> Result<Vec<(i64, String)>> {
    let rows = store.notepad(meeting_id)?;
    let mut out = Vec::new();
    for (at_ms, raw) in rows {
        if raw.contains('\n') {
            for (idx, line) in raw.lines().enumerate() {
                let trimmed = line.trim();
                if !trimmed.is_empty() {
                    out.push((at_ms.saturating_add(idx as i64), trimmed.to_string()));
                }
            }
        } else {
            let trimmed = raw.trim();
            if !trimmed.is_empty() {
                out.push((at_ms, trimmed.to_string()));
            }
        }
    }
    Ok(out)
}

/// Save notepad text as one row per non-empty point with monotonically rising `at_ms`.
pub fn save_meeting_notepad_points(
    store: &MeetingsStore,
    meeting_id: i64,
    text: &str,
    base_ms: i64,
) -> Result<()> {
    let existing = read_notepad_points(store, meeting_id).unwrap_or_default();
    let existing_by_text: HashMap<String, i64> = existing
        .into_iter()
        .map(|(ms, t)| (t.to_lowercase(), ms))
        .collect();

    let mut next_ms = base_ms.max(0);
    let mut points: Vec<(i64, String)> = Vec::new();
    for raw_line in text.lines() {
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let assigned = existing_by_text
            .get(&trimmed.to_lowercase())
            .copied()
            .filter(|&ms| points.last().map(|(prev, _)| ms > *prev).unwrap_or(true))
            .unwrap_or_else(|| {
                let candidate = match points.last() {
                    Some((prev, _)) if next_ms <= *prev => prev.saturating_add(1),
                    _ => next_ms,
                };
                next_ms = candidate.saturating_add(1);
                candidate
            });
        points.push((assigned, trimmed.to_string()));
    }
    store.replace_notepad_points(meeting_id, &points)
}

/// Rename a meeting and record that the user chose its title so auto-title never overwrites it.
pub fn rename_meeting_title(
    store: &MeetingsStore,
    pipeline: Option<&MeetingPipelineState>,
    meeting_id: i64,
    title: &str,
) -> Result<String> {
    let stored = store.rename_meeting(meeting_id, title)?;
    if let Some(state) = pipeline {
        state.mark_renamed(meeting_id);
    }
    Ok(stored)
}

/// Build the snapshot returned by `meeting_notes_snapshot` (grounded timestamps,
/// singular kinds, 60% notepad overlap badge, and live job progress/failure state).
pub fn build_meeting_notes_snapshot(
    store: &MeetingsStore,
    pipeline: Option<&MeetingPipelineState>,
    meeting_id: i64,
) -> Result<PipelineNotesSnapshot> {
    let meeting = store.meeting(meeting_id)?;
    let segments = store.segments(meeting_id)?;
    let notes = store.notes(meeting_id)?;
    let notepad_rows = read_notepad_points(store, meeting_id)?;
    let notepad_points: Vec<String> = notepad_rows.into_iter().map(|(_, t)| t).collect();
    let notepad_text = notepad_points.join("\n");

    let seg_start_by_id: HashMap<i64, i64> = segments.iter().map(|s| (s.id, s.start_ms)).collect();
    // Retention leaves the stored citation IDs intact. A finished meeting with
    // no transcript can still show its saved text, but has no jump targets.
    let notes_without_transcript = segments.is_empty()
        && meeting.ended_at.is_some()
        && matches!(
            meeting.status.as_str(),
            "notes_ready" | "transcript_ready" | "notes_failed" | "ended" | "stopped"
        )
        && notes.iter().any(|note| !note.citations.is_empty());
    let job = pipeline.and_then(|p| p.snapshot_job(meeting_id));

    let mut dropped_uncited = 0usize;
    let mut lines: Vec<PipelineNoteLine> = Vec::new();
    for note in notes {
        if note.kind == NOTEPAD_KIND {
            continue;
        }
        let first_valid_start = note
            .citations
            .iter()
            .find_map(|cid| seg_start_by_id.get(cid).copied());
        if first_valid_start.is_none() && (!notes_without_transcript || note.citations.is_empty()) {
            dropped_uncited += 1;
            continue;
        }
        let from_notepad = matches_notepad_point(&note.text, &notepad_points);
        lines.push(PipelineNoteLine {
            kind: normalize_note_kind(&note.kind).to_string(),
            text: note.text,
            owner: note.owner,
            start_ms: first_valid_start,
            from_notepad,
        });
    }

    // While recording (before final notes exist), expose rolling "Notes so far" lines.
    if lines.is_empty() && meeting.status == "recording" {
        if let Some(ref j) = job {
            if !j.so_far_lines.is_empty() {
                lines = j.so_far_lines.clone();
            }
        }
    }

    let is_running = job.as_ref().map(|j| j.running).unwrap_or(false);
    let state = if is_running {
        "running".to_string()
    } else if notes_without_transcript && !lines.is_empty() {
        // A failed retry can leave the earlier notes intact.
        "ready".to_string()
    } else if meeting.status == "notes_failed"
        || job
            .as_ref()
            .is_some_and(|j| j.last_failure_reason.is_some())
    {
        "failed".to_string()
    } else if meeting.status == "notes_ready" || !lines.is_empty() {
        "ready".to_string()
    } else {
        "idle".to_string()
    };

    let failure_reason = if state == "failed" {
        let reason = match job.as_ref().and_then(|j| j.last_failure_reason) {
            Some(reason) => reason,
            None if store.all_chunks_failed(meeting_id)? => NotesFailReason::TranscriptionFailed,
            None => NotesFailReason::Failed,
        };
        Some(reason.as_str().to_string())
    } else {
        None
    };

    let (
        progress_label,
        progress_step,
        progress_total,
        elapsed_secs,
        estimate_secs,
        time_to_notes_secs,
    ) = if let Some(j) = job {
        let label = if j.running {
            Some(format_finishing_label(j.elapsed_secs, j.estimate_secs))
        } else {
            None
        };
        let step = if j.running {
            Some(j.calls_done.max(1))
        } else {
            None
        };
        let total = if j.running {
            Some(j.calls_total.max(1))
        } else {
            None
        };
        (
            label,
            step,
            total,
            j.elapsed_secs,
            j.estimate_secs,
            j.time_to_notes_secs,
        )
    } else {
        (None, None, None, 0, None, None)
    };

    let left_out: Vec<LeftOutRecordDto> = load_left_out_spans(store, meeting_id)
        .unwrap_or_default()
        .into_iter()
        .map(|rec| LeftOutRecordDto {
            start_ms: rec.start_ms,
            end_ms: rec.end_ms,
            category: rec.kind,
            topic: rec.topic,
            reason: rec.reason,
            segment_ids: rec.segment_ids,
        })
        .collect();

    Ok(PipelineNotesSnapshot {
        meeting_id,
        notes_without_transcript,
        state,
        progress_label,
        progress_step,
        progress_total,
        elapsed_secs,
        estimate_secs,
        time_to_notes_secs,
        failure_reason,
        notepad_text,
        lines,
        oversized_count: dropped_uncited,
        left_out,
    })
}

/// Startup sweep: any stopped meeting stuck at `transcript_ready` with spoken segments,
/// no saved notes, and no running job is marked `notes_failed` (`interrupted`) so it
/// surfaces a Retry button.
pub fn sweep_interrupted_meetings(
    store: &MeetingsStore,
    pipeline: &MeetingPipelineState,
) -> Result<Vec<i64>> {
    let mut swept = Vec::new();
    for meeting in store.list_meetings()? {
        if meeting.status != "transcript_ready" {
            continue;
        }
        if pipeline.is_running(meeting.id) {
            continue;
        }
        let has_spoken_segments = store
            .segments(meeting.id)?
            .iter()
            .any(|s| !s.text.trim().is_empty());
        if !has_spoken_segments {
            continue;
        }
        if !store.notes(meeting.id)?.is_empty() {
            continue;
        }
        store.set_status(meeting.id, "notes_failed")?;
        pipeline.finish_job_failed(meeting.id, NotesFailReason::Interrupted);
        swept.push(meeting.id);
    }
    Ok(swept)
}

/// Build a fallback title formatted as `"Meeting · <date time>"` in the given time zone.
pub fn fallback_meeting_title_in_tz<Tz: TimeZone>(started_at: i64, tz: &Tz) -> String
where
    Tz::Offset: std::fmt::Display,
{
    DateTime::from_timestamp(started_at, 0)
        .map(|dt| {
            let zoned = dt.with_timezone(tz);
            format!("Meeting · {}", zoned.format("%b %-d %H:%M"))
        })
        .unwrap_or_else(|| "Meeting".to_string())
}

/// Build a fallback title formatted as `"Meeting · <local date time>"`.
pub fn fallback_meeting_title(started_at: i64) -> String {
    fallback_meeting_title_in_tz(started_at, &Local)
}

/// Returns true if a title is generic (e.g. `"Meeting"`, `"Untitled"`) or expresses only a
/// recording duration (e.g. `"1 minute"`, `"< 1 min"`, `"30 seconds"`, `"01:25"`, `"1 min call"`).
pub fn is_generic_or_duration_title(title: &str) -> bool {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return true;
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "meeting"
            | "meetings"
            | "the meeting"
            | "a meeting"
            | "untitled"
            | "untitled meeting"
            | "new meeting"
            | "meeting notes"
            | "notes"
            | "transcript"
            | "call"
            | "audio"
            | "recording"
            | "summary"
            | "meeting — mac slept"
    ) || lower.starts_with("meeting · ")
    {
        return true;
    }
    is_duration_only_title(&lower)
}

fn is_duration_only_title(lower: &str) -> bool {
    let mut s = lower.trim();
    for prefix in [
        "less than ",
        "under ",
        "about ",
        "around ",
        "nearly ",
        "over ",
        "<=",
        "≤",
        "<",
        "~",
    ] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim_start();
        }
    }
    let tokens: Vec<String> = s
        .split(|c: char| c.is_whitespace() || matches!(c, '-' | '–' | '—' | ','))
        .map(|tok| tok.trim_matches(|c: char| matches!(c, '.' | ':' | ';' | '(' | ')' | '·')))
        .filter(|tok| !tok.is_empty())
        .map(str::to_string)
        .collect();
    if tokens.is_empty() {
        return false;
    }

    let mut saw_duration_signal = false;
    for tok in &tokens {
        if is_clock_token(tok) || is_compact_duration_token(tok) || is_duration_unit_word(tok) {
            saw_duration_signal = true;
            continue;
        }
        if is_number_token(tok)
            || matches!(
                tok.as_str(),
                "a" | "an"
                    | "and"
                    | "of"
                    | "the"
                    | "meeting"
                    | "call"
                    | "recording"
                    | "session"
                    | "note"
                    | "notes"
                    | "length"
                    | "duration"
            )
        {
            continue;
        }
        return false;
    }
    saw_duration_signal
}

fn is_clock_token(tok: &str) -> bool {
    let parts: Vec<&str> = tok.split(':').collect();
    (parts.len() == 2 || parts.len() == 3)
        && parts.iter().all(|part| {
            !part.is_empty() && part.len() <= 2 && part.bytes().all(|b| b.is_ascii_digit())
        })
}

fn is_compact_duration_token(tok: &str) -> bool {
    let split = tok
        .bytes()
        .position(|b| !b.is_ascii_digit() && b != b'.')
        .unwrap_or(tok.len());
    if split == 0 || split == tok.len() {
        return false;
    }
    let num = &tok[..split];
    let unit = &tok[split..];
    num.bytes().any(|b| b.is_ascii_digit()) && is_duration_unit_word(unit)
}

fn is_duration_unit_word(tok: &str) -> bool {
    matches!(
        tok,
        "s" | "sec"
            | "secs"
            | "second"
            | "seconds"
            | "m"
            | "min"
            | "mins"
            | "minute"
            | "minutes"
            | "h"
            | "hr"
            | "hrs"
            | "hour"
            | "hours"
    )
}

fn is_number_token(tok: &str) -> bool {
    if tok
        .bytes()
        .all(|b| b.is_ascii_digit() || b == b'.' || b == b'/')
        && tok.bytes().any(|b| b.is_ascii_digit())
    {
        return true;
    }
    matches!(
        tok,
        "zero"
            | "one"
            | "two"
            | "three"
            | "four"
            | "five"
            | "six"
            | "seven"
            | "eight"
            | "nine"
            | "ten"
            | "eleven"
            | "twelve"
            | "thirteen"
            | "fourteen"
            | "fifteen"
            | "twenty"
            | "thirty"
            | "forty"
            | "fifty"
            | "sixty"
            | "half"
            | "quarter"
    )
}

/// Clean an untrusted model-written title into 1..=6 plain words, or `None` if unusable.
pub fn sanitize_generated_title(raw: &str) -> Option<String> {
    let first_line = raw.lines().map(str::trim).find(|line| !line.is_empty())?;
    let stripped = first_line
        .trim_start_matches("TITLE:")
        .trim_start_matches("Title:")
        .trim_start_matches("title:")
        .trim()
        .trim_matches(|c: char| matches!(c, '"' | '\'' | '`' | '#' | '*' | '-' | '•' | '.'))
        .trim();
    let words: Vec<&str> = stripped
        .split_whitespace()
        .filter(|w| !w.is_empty())
        .take(MAX_AUTO_TITLE_WORDS)
        .collect();
    if words.is_empty() {
        return None;
    }
    let cleaned = words
        .join(" ")
        .trim_end_matches(['.', ':', ';', ','])
        .to_string();
    if cleaned.is_empty() || is_generic_or_duration_title(&cleaned) {
        return None;
    }
    Some(cleaned)
}

fn is_default_meeting_title(title: &str) -> bool {
    let trimmed = title.trim();
    trimmed.is_empty()
        || trimmed == "Meeting"
        || trimmed == "Meeting — Mac slept"
        || trimmed.starts_with("Meeting · ")
}

fn apply_fallback_title_if_default(
    store: &MeetingsStore,
    pipeline: &MeetingPipelineState,
    meeting_id: i64,
) {
    if pipeline.is_renamed(meeting_id) {
        return;
    }
    if let Ok(meeting) = store.meeting(meeting_id) {
        let trimmed = meeting.title.trim();
        if trimmed.is_empty() || trimmed == "Meeting" {
            let fallback = fallback_meeting_title(meeting.started_at);
            let _ = store.rename_meeting(meeting_id, &fallback);
        }
    }
}

fn generate_short_title<G: NotesGenerator>(
    notes: &[StoredNote],
    generator: &mut G,
) -> Option<String> {
    let summary_lines: Vec<String> = notes
        .iter()
        .filter(|n| n.kind != NOTEPAD_KIND)
        .take(8)
        .map(|n| format!("- {}", n.text))
        .collect();
    if summary_lines.is_empty() {
        return None;
    }
    let prompt = format!(
        "Write a short title of 2 to 6 words for this meeting based only on these notes.\n\
         Reply with the title alone and no quotes or punctuation.\n\n{}\n",
        summary_lines.join("\n")
    );
    let reply = generator.generate(&prompt).ok()?;
    sanitize_generated_title(&reply)
}

fn prompt_segments(raw: &[MeetingSegment]) -> Vec<PromptSegment> {
    raw.iter()
        .filter(|s| !s.text.trim().is_empty())
        .map(|s| PromptSegment {
            id: s.id,
            channel: s.channel.clone(),
            text: s.text.clone(),
        })
        .collect()
}

/// Evaluate one rolling-notes tick during a recording meeting.
///
/// Yields (returns `Ok(None)`) when:
/// - dictation is active,
/// - more than `ROLLING_MAX_PENDING_CHUNKS` audio chunks are queued,
/// - the transcript still fits in one-shot context (`is_one_shot`), or
/// - fewer than `ROLLING_MIN_NEW_SPAN_MS` (5 minutes) of new talk arrived since the last piece.
pub fn rolling_tick_once<G: NotesGenerator>(
    store: &MeetingsStore,
    pipeline: &MeetingPipelineState,
    meeting_id: i64,
    dictation_active: bool,
    queued_chunks: usize,
    generator: &mut G,
) -> Result<Option<NotesSoFarPayload>> {
    if dictation_active || queued_chunks > ROLLING_MAX_PENDING_CHUNKS {
        return Ok(None);
    }

    let mut raw_segments = store.segments(meeting_id)?;
    raw_segments.sort_by_key(|s| (s.start_ms, s.id));
    let spoken: Vec<MeetingSegment> = raw_segments
        .into_iter()
        .filter(|s| !s.text.trim().is_empty())
        .collect();
    if spoken.is_empty() {
        return Ok(None);
    }

    let notepad_points: Vec<String> = read_notepad_points(store, meeting_id)?
        .into_iter()
        .map(|(_, t)| t)
        .collect();

    let n_ctx = generator.context_window()?;
    let prompt_tokens = estimate_tokens(&build_notes_prompt(&[], &[]));
    let notepad_tokens =
        estimate_tokens(&build_notes_prompt(&[], &notepad_points)).saturating_sub(prompt_tokens);
    let all_seg_tokens: Vec<usize> = spoken.iter().map(|s| estimate_tokens(&s.text)).collect();
    let all_pieces = plan_pieces(&all_seg_tokens, notepad_tokens, prompt_tokens, n_ctx);
    if is_one_shot(&all_pieces) {
        return Ok(None);
    }

    let (last_seg_id, last_end_ms) = {
        let jobs = pipeline.lock_jobs();
        jobs.get(&meeting_id)
            .map(|j| (j.last_segment_id, j.last_segment_end_ms))
            .unwrap_or((0, 0))
    };

    let new_segs: Vec<MeetingSegment> = spoken
        .iter()
        .filter(|s| s.id > last_seg_id)
        .cloned()
        .collect();
    let Some(latest_end_ms) = new_segs.iter().map(|s| s.end_ms).max() else {
        return Ok(None);
    };
    let span_start = if last_seg_id == 0 {
        new_segs.first().map(|s| s.start_ms).unwrap_or(0)
    } else {
        last_end_ms
    };
    if latest_end_ms.saturating_sub(span_start) < ROLLING_MIN_NEW_SPAN_MS {
        return Ok(None);
    }

    // Bound one rolling tick to a single piece that fits `n_ctx` so a long backlog
    // never exceeds the local model's context budget.
    let new_tokens: Vec<usize> = new_segs.iter().map(|s| estimate_tokens(&s.text)).collect();
    let budget = piece_budget(
        n_ctx,
        prompt_tokens.saturating_add(generator.extra_prompt_tokens()),
    )
    .saturating_sub(notepad_tokens);
    let Some(piece_range) = plan_pieces(
        &new_tokens,
        notepad_tokens,
        prompt_tokens.saturating_add(generator.extra_prompt_tokens()),
        n_ctx,
    )
    .into_iter()
    .find(|r| {
        new_tokens[r.clone()]
            .iter()
            .fold(0usize, |acc, n| acc.saturating_add(n + SEGMENT_TAG_TOKENS))
            <= budget
    }) else {
        return Ok(None);
    };
    let piece_segs = &new_segs[piece_range];

    let prompt_segs = prompt_segments(piece_segs);
    let prompt = build_notes_prompt(&prompt_segs, &notepad_points);
    let started = Instant::now();
    let reply = generator.generate(&prompt)?;
    let elapsed_s = started.elapsed().as_secs_f64().max(0.05);
    let reply_tokens = estimate_tokens(&reply).max(1) as f64;
    let tok_per_sec = (reply_tokens / elapsed_s).clamp(1.0, 200.0);

    let parsed: Vec<MappedPieceLine> = parse_notes_reply(&reply, &prompt_segs)
        .into_iter()
        .map(|l| ((l.kind, l.owner), l.text, l.citations))
        .collect();

    let max_new_id = piece_segs.iter().map(|s| s.id).max().unwrap_or(last_seg_id);
    let piece_end_ms = piece_segs
        .iter()
        .map(|s| s.end_ms)
        .max()
        .unwrap_or(last_end_ms);
    let seg_start_by_id: HashMap<i64, i64> = spoken.iter().map(|s| (s.id, s.start_ms)).collect();

    let so_far_lines: Vec<PipelineNoteLine> = {
        let mut jobs = pipeline.lock_jobs();
        let entry = jobs.entry(meeting_id).or_default();
        entry.pieces.push(parsed);
        entry.last_segment_id = max_new_id;
        entry.last_segment_end_ms = piece_end_ms;
        entry.measured_tok_per_sec = tok_per_sec;

        let merged = merge_pieces(entry.pieces.clone());
        let lines: Vec<PipelineNoteLine> = merged
            .into_iter()
            .filter_map(|((kind, owner), text, citations)| {
                let start_ms = citations
                    .iter()
                    .find_map(|cid| seg_start_by_id.get(cid).copied())?;
                Some(PipelineNoteLine {
                    kind: kind_to_singular(kind).to_string(),
                    text: text.clone(),
                    owner,
                    start_ms: Some(start_ms),
                    from_notepad: matches_notepad_point(&text, &notepad_points),
                })
            })
            .collect();
        entry.so_far_lines = lines.clone();
        lines
    };

    Ok(Some(NotesSoFarPayload {
        meeting_id,
        lines: so_far_lines,
    }))
}

/// Core testable after-Stop job.
///
/// Order (`AC-X21`):
/// 1. Empty transcript -> stay `transcript_ready` (`AfterStopOutcome::Empty`).
/// 2. Check generator availability -> if `Err(reason)` mark `notes_failed`, keep audio/transcript/notepad.
/// 3. One-shot when whole transcript fits (ignoring rolling pieces); otherwise map tail after
///    `last_segment_id` + `merge_pieces` + preserve dropped notepad points + mark `notes_ready`.
/// 4. Title: skip if renamed; else `hooks.calendar_title`; else local short title (2..=6 words);
///    else `"Meeting · <date time>"`.
/// 5. Emit `meeting-notes-ready` (via `on_notes_ready`) BEFORE background extras.
/// 6. Optional speaker split hook (only compiled under `#[cfg(feature = "speaker-split")]`),
///    running while `system.wav` is still on disk.
/// 7. Compute and persist `meeting_left_out` spans with numbered-excerpt-only reasons.
/// 8. Retention: delete audio ONLY after notes (and optional speaker split) succeed.
/// 9. Markdown file sync when `save_notes_as_markdown` is on and folder is set.
/// 10. Refresh cross-meeting to-dos and Ask index, then return `AfterStopOutcome::Ready`.
pub fn run_after_stop_with_generator<G, F>(
    store: &MeetingsStore,
    pipeline: &MeetingPipelineState,
    meeting_id: i64,
    config: &AfterStopConfig,
    generator_result: Result<G, NotesFailReason>,
    on_progress: F,
) -> Result<AfterStopOutcome>
where
    G: NotesGenerator,
    F: FnMut(NotesProgressPayload),
{
    run_after_stop_with_hooks(
        store,
        pipeline,
        meeting_id,
        config,
        generator_result,
        on_progress,
        |_, _| {},
        || Ok(0),
    )
}

#[allow(clippy::too_many_arguments)]
pub fn run_after_stop_with_hooks<G, F, R, S>(
    store: &MeetingsStore,
    pipeline: &MeetingPipelineState,
    meeting_id: i64,
    config: &AfterStopConfig,
    generator_result: Result<G, NotesFailReason>,
    on_progress: F,
    on_notes_ready: R,
    run_speakers: S,
) -> Result<AfterStopOutcome>
where
    G: NotesGenerator,
    F: FnMut(NotesProgressPayload),
    R: FnMut(&str, u64),
    S: FnMut() -> Result<usize>,
{
    run_after_stop_with_hooks_inner(
        store,
        pipeline,
        meeting_id,
        config,
        generator_result,
        on_progress,
        on_notes_ready,
        run_speakers,
        false,
    )
}

#[allow(clippy::too_many_arguments)]
fn run_after_stop_with_hooks_inner<G, F, R, S>(
    store: &MeetingsStore,
    pipeline: &MeetingPipelineState,
    meeting_id: i64,
    config: &AfterStopConfig,
    generator_result: Result<G, NotesFailReason>,
    on_progress: F,
    on_notes_ready: R,
    run_speakers: S,
    job_claimed: bool,
) -> Result<AfterStopOutcome>
where
    G: NotesGenerator,
    F: FnMut(NotesProgressPayload),
    R: FnMut(&str, u64),
    S: FnMut() -> Result<usize>,
{
    let job_started = Instant::now();
    // The dispatcher logs the lifetime of an already claimed job, including
    // failures before these steps start. Direct callers own their own stages.
    if !job_claimed {
        log_notes_stage(meeting_id, "job_start", job_started);
    }
    let result = run_after_stop_steps(
        store,
        pipeline,
        meeting_id,
        config,
        generator_result,
        on_progress,
        on_notes_ready,
        run_speakers,
        job_claimed,
        job_started,
    );
    if !job_claimed {
        let end_stage = match &result {
            Ok(AfterStopOutcome::Ready { .. }) => "job_end_ready",
            Ok(AfterStopOutcome::Empty) => "job_end_empty",
            Ok(AfterStopOutcome::Failed {
                reason: NotesFailReason::TimedOut,
            }) => "job_end_timed_out",
            _ => "job_end_failed",
        };
        log_notes_stage(meeting_id, end_stage, job_started);
    }
    result
}

#[allow(clippy::too_many_arguments)]
fn run_after_stop_steps<G, F, R, S>(
    store: &MeetingsStore,
    pipeline: &MeetingPipelineState,
    meeting_id: i64,
    config: &AfterStopConfig,
    generator_result: Result<G, NotesFailReason>,
    mut on_progress: F,
    mut on_notes_ready: R,
    mut run_speakers: S,
    job_claimed: bool,
    job_started: Instant,
) -> Result<AfterStopOutcome>
where
    G: NotesGenerator,
    F: FnMut(NotesProgressPayload),
    R: FnMut(&str, u64),
    S: FnMut() -> Result<usize>,
{
    let mut raw_segments = store.segments(meeting_id).inspect_err(|_| {
        log_notes_stage(meeting_id, "segments_read_failed", job_started);
    })?;
    raw_segments.sort_by_key(|s| (s.start_ms, s.id));
    let spoken: Vec<MeetingSegment> = raw_segments
        .into_iter()
        .filter(|s| !s.text.trim().is_empty())
        .collect();
    if spoken.is_empty() {
        apply_fallback_title_if_default(store, pipeline, meeting_id);
        let all_failed = store.all_chunks_failed(meeting_id).inspect_err(|_| {
            log_notes_stage(meeting_id, "chunk_status_read_failed", job_started);
        })?;
        if all_failed {
            let reason = NotesFailReason::TranscriptionFailed;
            return Ok(finish_notes_failure(
                store,
                pipeline,
                meeting_id,
                reason,
                job_started,
            ));
        }
        pipeline.finish_job_empty(meeting_id);
        return Ok(AfterStopOutcome::Empty);
    }

    let notepad_points: Vec<String> = read_notepad_points(store, meeting_id)
        .inspect_err(|_| log_notes_stage(meeting_id, "notepad_read_failed", job_started))?
        .into_iter()
        .map(|(_, t)| t)
        .collect();

    let (existing_pieces, last_seg_id, tok_per_sec) = {
        let jobs = pipeline.lock_jobs();
        jobs.get(&meeting_id)
            .map(|j| (j.pieces.clone(), j.last_segment_id, j.measured_tok_per_sec))
            .unwrap_or_else(|| (Vec::new(), 0, DEFAULT_TOKENS_PER_SEC))
    };

    let mut generator_result = generator_result
        .map(|generator| DeadlineNotes::new(generator).for_meeting(meeting_id, job_started));
    let n_ctx = match &mut generator_result {
        Ok(g) => match g.context_window() {
            Ok(v) => v,
            Err(err) => {
                apply_fallback_title_if_default(store, pipeline, meeting_id);
                return Ok(finish_failed_model_call(
                    store,
                    pipeline,
                    meeting_id,
                    &err,
                    "context_failed",
                    job_started,
                ));
            }
        },
        Err(_) => DEFAULT_LOCAL_NOTES_N_CTX,
    };
    let prompt_tokens = estimate_tokens(&build_notes_prompt(&[], &[]));
    let notepad_tokens =
        estimate_tokens(&build_notes_prompt(&[], &notepad_points)).saturating_sub(prompt_tokens);
    let all_seg_tokens: Vec<usize> = spoken.iter().map(|s| estimate_tokens(&s.text)).collect();
    let all_pieces = plan_pieces(&all_seg_tokens, notepad_tokens, prompt_tokens, n_ctx);
    let fits_one_shot = is_one_shot(&all_pieces);
    let has_custom_headings = config
        .template_body
        .as_deref()
        .is_some_and(|tpl| !parse_template_headings(tpl).is_empty());

    let tokens_left: usize = if fits_one_shot || existing_pieces.is_empty() {
        all_seg_tokens.iter().sum()
    } else {
        spoken
            .iter()
            .filter(|s| s.id > last_seg_id)
            .map(|s| estimate_tokens(&s.text))
            .sum()
    };
    let estimate_secs = Some(estimate_seconds_remaining(tokens_left, tok_per_sec));

    if job_claimed {
        pipeline.update_progress(meeting_id, 0, estimate_secs, 0, 1);
    } else if !pipeline.try_begin_job(meeting_id, estimate_secs) {
        return Ok(AfterStopOutcome::Empty);
    }

    let started = Instant::now();
    on_progress(NotesProgressPayload {
        meeting_id,
        phase: "finishing".to_string(),
        elapsed_secs: 0,
        estimate_secs,
        progress_label: format_finishing_label(0, estimate_secs),
        calls_done: 0,
        calls_total: if fits_one_shot {
            1
        } else {
            all_pieces.len().max(1) as u32
        },
    });

    let mut generator = match generator_result {
        Ok(g) => g,
        Err(reason) => {
            apply_fallback_title_if_default(store, pipeline, meeting_id);
            log_notes_stage(meeting_id, reason.as_str(), job_started);
            return Ok(finish_notes_failure(
                store,
                pipeline,
                meeting_id,
                reason,
                job_started,
            ));
        }
    };

    let used_rolling_pieces;
    let saved_notes: Vec<StoredNote>;
    let mut oversized_segments: Vec<i64> = Vec::new();

    if fits_one_shot || existing_pieces.is_empty() || has_custom_headings {
        used_rolling_pieces = false;
        let run = run_notes_with_quality_and_words_with_progress(
            store,
            meeting_id,
            config.template_body.as_deref(),
            &config.custom_words,
            &mut generator,
            &mut |prog| {
                pipeline.update_progress(
                    meeting_id,
                    prog.elapsed_secs,
                    estimate_secs,
                    prog.calls_done as u32,
                    prog.calls_total as u32,
                );
                on_progress(NotesProgressPayload {
                    meeting_id,
                    phase: "finishing".to_string(),
                    elapsed_secs: prog.elapsed_secs,
                    estimate_secs,
                    progress_label: format_finishing_label(prog.elapsed_secs, estimate_secs),
                    calls_done: prog.calls_done as u32,
                    calls_total: prog.calls_total as u32,
                });
            },
        );
        match run {
            Ok(report) => {
                oversized_segments = report.oversized_segments;
                saved_notes = store.notes(meeting_id).inspect_err(|_| {
                    log_notes_stage(meeting_id, "saved_notes_read_failed", job_started);
                })?;
            }
            Err(err) => {
                apply_fallback_title_if_default(store, pipeline, meeting_id);
                return Ok(finish_failed_model_call(
                    store,
                    pipeline,
                    meeting_id,
                    &err,
                    "generation_failed",
                    job_started,
                ));
            }
        }
    } else {
        used_rolling_pieces = true;
        let tail_segs: Vec<MeetingSegment> =
            spoken.into_iter().filter(|s| s.id > last_seg_id).collect();
        let mut combined_pieces = existing_pieces;

        if tail_segs.is_empty() {
            generator.set_job_piece_count(0);
        } else {
            let tail_prompt_segs = prompt_segments(&tail_segs);
            let tail_tokens: Vec<usize> = tail_prompt_segs
                .iter()
                .map(|s| estimate_tokens(&s.text))
                .collect();
            let tail_budget = piece_budget(n_ctx, prompt_tokens).saturating_sub(notepad_tokens);
            let tail_ranges: Vec<_> =
                plan_pieces(&tail_tokens, notepad_tokens, prompt_tokens, n_ctx)
                    .into_iter()
                    .filter(|r| {
                        tail_tokens[r.clone()]
                            .iter()
                            .fold(0usize, |acc, n| acc.saturating_add(n + SEGMENT_TAG_TOKENS))
                            <= tail_budget
                    })
                    .collect();

            generator.set_job_piece_count(tail_ranges.len());
            let total_calls = tail_ranges.len().max(1) as u32;
            for (idx, range) in tail_ranges.iter().enumerate() {
                let slice = &tail_prompt_segs[range.clone()];
                let mut prompt = build_notes_prompt(slice, &notepad_points);
                if !config.custom_words.is_empty() {
                    prompt.push_str("\nPreferred spelling of meeting terms and names: ");
                    prompt.push_str(&config.custom_words.join(", "));
                    prompt.push('\n');
                }
                if let Some(tpl) = config.template_body.as_deref() {
                    prompt.push_str(
                        "\nUser template instructions (keep strict [S<id>] citations; never invent decisions or owners):\n",
                    );
                    prompt.push_str(tpl.trim());
                    prompt.push('\n');
                }
                let reply = match generator.generate(&prompt) {
                    Ok(r) => r,
                    Err(err) => {
                        return Ok(finish_failed_model_call(
                            store,
                            pipeline,
                            meeting_id,
                            &err,
                            "tail_generation_failed",
                            job_started,
                        ));
                    }
                };
                let parsed: Vec<MappedPieceLine> = parse_notes_reply(&reply, slice)
                    .into_iter()
                    .map(|l| ((l.kind, l.owner), l.text, l.citations))
                    .collect();
                combined_pieces.push(parsed);

                let elapsed = started.elapsed().as_secs();
                pipeline.update_progress(
                    meeting_id,
                    elapsed,
                    estimate_secs,
                    (idx + 1) as u32,
                    total_calls,
                );
                on_progress(NotesProgressPayload {
                    meeting_id,
                    phase: "finishing".to_string(),
                    elapsed_secs: elapsed,
                    estimate_secs,
                    progress_label: format_finishing_label(elapsed, estimate_secs),
                    calls_done: (idx + 1) as u32,
                    calls_total: total_calls,
                });
            }
        }

        let mut merged_notes: Vec<StoredNote> = merge_pieces(combined_pieces)
            .into_iter()
            .map(|((kind, owner), text, citations)| StoredNote {
                kind: kind_to_singular(kind).to_string(),
                text,
                owner,
                citations,
            })
            .collect();

        for point in &notepad_points {
            if !point.trim().is_empty()
                && !merged_notes
                    .iter()
                    .any(|n| matches_notepad_point(&n.text, &[point.clone()]))
            {
                merged_notes.push(StoredNote {
                    kind: NOTEPAD_KIND.to_string(),
                    text: point.clone(),
                    owner: None,
                    citations: Vec::new(),
                });
            }
        }

        if store.save_notes(meeting_id, &merged_notes).is_err() {
            log_notes_stage(meeting_id, "notes_save_failed", job_started);
            return Ok(finish_notes_failure(
                store,
                pipeline,
                meeting_id,
                NotesFailReason::Failed,
                job_started,
            ));
        }
        if store.set_status(meeting_id, "notes_ready").is_err() {
            log_notes_stage(meeting_id, "ready_status_write_failed", job_started);
            return Ok(finish_notes_failure(
                store,
                pipeline,
                meeting_id,
                NotesFailReason::Failed,
                job_started,
            ));
        }
        saved_notes = merged_notes;
    }

    log_notes_stage(meeting_id, "notes_saved", job_started);
    // Step 4: Title (skip if already renamed by the user).
    let meeting = store.meeting(meeting_id).inspect_err(|_| {
        log_notes_stage(meeting_id, "meeting_read_failed", job_started);
    })?;
    let final_title =
        if pipeline.is_renamed(meeting_id) || !is_default_meeting_title(&meeting.title) {
            meeting.title.clone()
        } else if let Some(event_title) = config
            .hooks
            .calendar_title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            store
                .rename_meeting(meeting_id, event_title)
                .inspect_err(|_| log_notes_stage(meeting_id, "title_write_failed", job_started))
                .unwrap_or_else(|_| event_title.to_string())
        } else {
            let candidate = generate_short_title(&saved_notes, &mut generator)
                .unwrap_or_else(|| fallback_meeting_title(meeting.started_at));
            store
                .rename_meeting(meeting_id, &candidate)
                .inspect_err(|_| log_notes_stage(meeting_id, "title_write_failed", job_started))
                .unwrap_or(candidate)
        };

    log_notes_stage(meeting_id, "title_done", job_started);
    let time_to_notes_secs = started.elapsed().as_secs();
    pipeline.finish_job_ready(meeting_id, time_to_notes_secs);

    // Step 5: Notes & title are ready; surface them immediately before extras (`AC-X21`).
    on_notes_ready(&final_title, time_to_notes_secs);

    // Step 6: Optional speaker split runs BEFORE audio retention so `system.wav` still exists.
    if run_speakers().is_err() {
        log::warn!("meeting {meeting_id}: speaker split skipped");
    }

    // Step 7: Persist left-out spans with numbered-excerpt-only reasons (`AC-X26`, `AC-X27`).
    match generate_left_out_reasons(store, meeting_id, &oversized_segments, Some(&mut generator)) {
        Ok(records) => {
            if save_left_out_spans(store, meeting_id, &records).is_err() {
                log_notes_stage(meeting_id, "left_out_write_failed", job_started);
            }
        }
        Err(_) => log_notes_stage(meeting_id, "left_out_generation_failed", job_started),
    }

    // Step 8: Audio retention cleanup (ONLY after notes + optional speaker split succeed).
    maybe_remove_audio_after_notes(store, meeting_id, config.delete_audio_after_notes);

    // Step 9: Optional Markdown folder sync.
    let markdown_path = sync_meeting_markdown_file(
        store,
        meeting_id,
        config.save_notes_as_markdown,
        config.notes_markdown_folder.as_deref(),
    )
    .unwrap_or_else(|_| {
        log::warn!("meeting {meeting_id}: markdown sync skipped");
        None
    });

    // Step 10: Refresh cross-meeting to-dos and Ask index (best-effort).
    if let Some(app_data_dir) = store.db_path().parent().and_then(|p| p.parent()) {
        if let Ok(todo_store) = crate::meeting_todos::MeetingTodoStore::open(app_data_dir) {
            if todo_store.sync().is_err() {
                log::warn!("meeting {meeting_id}: todo sync skipped");
            }
        }
        if let Ok(ask_index) = crate::meeting_ask_index::MeetingAskIndex::open(app_data_dir) {
            if ask_index.sync().is_err() {
                log::warn!("meeting {meeting_id}: ask index sync skipped");
            }
        }
    }

    Ok(AfterStopOutcome::Ready {
        title: final_title,
        notes_count: saved_notes.len(),
        used_rolling_pieces,
        markdown_path,
        time_to_notes_secs,
    })
}

fn finish_failed_model_call(
    store: &MeetingsStore,
    pipeline: &MeetingPipelineState,
    meeting_id: i64,
    error: &anyhow::Error,
    error_stage: &'static str,
    started: Instant,
) -> AfterStopOutcome {
    let reason = if error.is::<NotesTimedOut>() {
        NotesFailReason::TimedOut
    } else {
        NotesFailReason::Failed
    };
    log_notes_stage(meeting_id, error_stage, started);
    finish_notes_failure(store, pipeline, meeting_id, reason, started)
}

fn finish_notes_failure(
    store: &MeetingsStore,
    pipeline: &MeetingPipelineState,
    meeting_id: i64,
    reason: NotesFailReason,
    started: Instant,
) -> AfterStopOutcome {
    if store.set_status(meeting_id, "notes_failed").is_err() {
        log_notes_stage(meeting_id, "failed_status_write_failed", started);
    }
    pipeline.finish_job_failed(meeting_id, reason);
    AfterStopOutcome::Failed { reason }
}

/// Tries a local-server notes generator first; if the server does not answer
/// (any non-timeout/non-cancel error), falls back to the in-app on-device model
/// and notifies once in a single line (log + optional callback).
pub(crate) struct FallbackNotesGenerator<P, F> {
    primary: P,
    fallback: Option<F>,
    fell_back: bool,
    notified: bool,
    on_fallback: Option<Box<dyn FnMut() + Send>>,
}

impl<P, F> FallbackNotesGenerator<P, F> {
    pub(crate) fn new(
        primary: P,
        fallback: Option<F>,
        on_fallback: Option<Box<dyn FnMut() + Send>>,
    ) -> Self {
        Self {
            primary,
            fallback,
            fell_back: false,
            notified: false,
            on_fallback,
        }
    }

    fn trigger_fallback(&mut self) {
        self.fell_back = true;
        if !self.notified {
            self.notified = true;
            log::warn!(
                "meeting notes: local server did not answer; falling back to on-device model"
            );
            if let Some(cb) = self.on_fallback.as_mut() {
                cb();
            }
        }
    }
}

impl<P: NotesGenerator, F: NotesGenerator> NotesGenerator for FallbackNotesGenerator<P, F> {
    fn call_timeout(&self) -> Duration {
        if self.fell_back {
            if let Some(f) = self.fallback.as_ref() {
                return f.call_timeout();
            }
        }
        let p = self.primary.call_timeout();
        self.fallback
            .as_ref()
            .map_or(p, |f| p.max(f.call_timeout()))
    }

    fn context_window(&mut self) -> Result<usize> {
        if self.fell_back {
            if let Some(f) = self.fallback.as_mut() {
                return f.context_window();
            }
        }
        match self.primary.context_window() {
            Ok(v) => Ok(v),
            Err(err)
                if !err.is::<crate::meeting_notes_runner::NotesTimedOut>()
                    && self.fallback.is_some() =>
            {
                self.trigger_fallback();
                self.fallback.as_mut().unwrap().context_window()
            }
            Err(err) => Err(err),
        }
    }

    fn context_window_with_deadline(
        &mut self,
        call: &crate::meeting_notes_runner::NotesCall,
    ) -> Result<usize> {
        if self.fell_back {
            if let Some(f) = self.fallback.as_mut() {
                return f.context_window_with_deadline(call);
            }
        }
        match self.primary.context_window_with_deadline(call) {
            Ok(v) => Ok(v),
            Err(err)
                if !err.is::<crate::meeting_notes_runner::NotesTimedOut>()
                    && !call.cancel.load(Ordering::Acquire)
                    && self.fallback.is_some() =>
            {
                self.trigger_fallback();
                self.fallback
                    .as_mut()
                    .unwrap()
                    .context_window_with_deadline(call)
            }
            Err(err) => Err(err),
        }
    }

    fn generate(&mut self, prompt: &str) -> Result<String> {
        if self.fell_back {
            if let Some(f) = self.fallback.as_mut() {
                return f.generate(prompt);
            }
        }
        match self.primary.generate(prompt) {
            Ok(text) => Ok(text),
            Err(err)
                if !err.is::<crate::meeting_notes_runner::NotesTimedOut>()
                    && self.fallback.is_some() =>
            {
                self.trigger_fallback();
                self.fallback.as_mut().unwrap().generate(prompt)
            }
            Err(err) => Err(err),
        }
    }

    fn generate_with_deadline(
        &mut self,
        prompt: &str,
        call: &crate::meeting_notes_runner::NotesCall,
    ) -> Result<String> {
        if self.fell_back {
            if let Some(f) = self.fallback.as_mut() {
                return f.generate_with_deadline(prompt, call);
            }
        }
        match self.primary.generate_with_deadline(prompt, call) {
            Ok(text) => Ok(text),
            Err(err)
                if !err.is::<crate::meeting_notes_runner::NotesTimedOut>()
                    && !call.cancel.load(Ordering::Acquire)
                    && self.fallback.is_some() =>
            {
                self.trigger_fallback();
                self.fallback
                    .as_mut()
                    .unwrap()
                    .generate_with_deadline(prompt, call)
            }
            Err(err) => Err(err),
        }
    }

    fn set_job_piece_count(&mut self, n: usize) {
        self.primary.set_job_piece_count(n);
        if let Some(f) = self.fallback.as_mut() {
            f.set_job_piece_count(n);
        }
    }

    fn extra_prompt_tokens(&self) -> usize {
        if self.fell_back {
            if let Some(f) = self.fallback.as_ref() {
                return f.extra_prompt_tokens();
            }
        }
        self.primary.extra_prompt_tokens()
    }
}

#[cfg(target_os = "macos")]
enum ResolvedNotesGenerator {
    OnDevice(crate::meeting_notes_runner::LocalLlmNotes),
    LocalServer(
        FallbackNotesGenerator<
            crate::llm_client::LocalServerNotes,
            crate::meeting_notes_runner::LocalLlmNotes,
        >,
    ),
}

#[cfg(target_os = "macos")]
macro_rules! fwd_notes {
    ($self:expr, $m:ident $(, $a:expr)*) => {
        match $self {
            Self::OnDevice(g) => g.$m($($a),*),
            Self::LocalServer(g) => g.$m($($a),*),
        }
    };
}

#[cfg(target_os = "macos")]
impl NotesGenerator for ResolvedNotesGenerator {
    fn generate(&mut self, p: &str) -> Result<String> {
        fwd_notes!(self, generate, p)
    }
    fn call_timeout(&self) -> Duration {
        fwd_notes!(self, call_timeout)
    }
    fn generate_with_deadline(
        &mut self,
        p: &str,
        c: &crate::meeting_notes_runner::NotesCall,
    ) -> Result<String> {
        fwd_notes!(self, generate_with_deadline, p, c)
    }
    fn context_window_with_deadline(
        &mut self,
        c: &crate::meeting_notes_runner::NotesCall,
    ) -> Result<usize> {
        fwd_notes!(self, context_window_with_deadline, c)
    }
    fn context_window(&mut self) -> Result<usize> {
        fwd_notes!(self, context_window)
    }
    fn set_job_piece_count(&mut self, n: usize) {
        fwd_notes!(self, set_job_piece_count, n)
    }
    fn extra_prompt_tokens(&self) -> usize {
        fwd_notes!(self, extra_prompt_tokens)
    }
}

#[cfg(target_os = "macos")]
fn resolve_on_device_notes_generator(
    app: &AppHandle,
    app_settings: &settings::AppSettings,
) -> Option<crate::meeting_notes_runner::LocalLlmNotes> {
    let model_id = app_settings
        .post_process_models
        .get(LOCAL_LLM_PROVIDER_ID)
        .map(String::as_str)
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(LOCAL_LLM_DEFAULT_MODEL_ID);
    let mm = app.try_state::<Arc<ModelManager>>()?;
    let model_path = mm
        .get_model_path(model_id)
        .or_else(|_| mm.get_model_path(LOCAL_LLM_DEFAULT_MODEL_ID))
        .ok()?;
    Some(crate::meeting_notes_runner::LocalLlmNotes::new(model_path))
}

/// Resolve the local notes generator on macOS: prefers a user-selected loopback
/// server chosen for meeting notes, with automatic fallback to the in-app
/// on-device GGUF whenever the server is unavailable or returns an error.
#[cfg(target_os = "macos")]
fn resolve_local_notes_generator(
    app: &AppHandle,
) -> Result<ResolvedNotesGenerator, NotesFailReason> {
    let app_settings = settings::get_settings(app);
    let on_device = resolve_on_device_notes_generator(app, &app_settings);
    if let Some((base_url, model)) = crate::local_server::selected_local_notes_server(&app_settings)
    {
        if let Ok(server) = crate::llm_client::LocalServerNotes::new(base_url, model) {
            let emit_app = app.clone();
            return Ok(ResolvedNotesGenerator::LocalServer(
                FallbackNotesGenerator::new(
                    server,
                    on_device,
                    Some(Box::new(move || {
                        let _ =
                            emit_app.emit(MEETING_NOTES_FALLBACK_EVENT, "local_server_unavailable");
                    })),
                ),
            ));
        }
    }
    on_device
        .map(ResolvedNotesGenerator::OnDevice)
        .ok_or(NotesFailReason::NoModel)
}

#[cfg(not(target_os = "macos"))]
struct UnavailableNotesGenerator;

#[cfg(not(target_os = "macos"))]
impl NotesGenerator for UnavailableNotesGenerator {
    fn generate(&mut self, _prompt: &str) -> Result<String> {
        Err(anyhow!("local notes model unavailable on this system"))
    }
}

#[cfg(not(target_os = "macos"))]
fn resolve_local_notes_generator(
    _app: &AppHandle,
) -> Result<UnavailableNotesGenerator, NotesFailReason> {
    Err(NotesFailReason::Unavailable)
}

fn config_from_settings(
    s: &settings::AppSettings,
    store: &MeetingsStore,
    meeting_id: i64,
) -> AfterStopConfig {
    let mut words = s.meeting_custom_words.clone();
    for w in &s.custom_words {
        if !words
            .iter()
            .any(|existing| existing.eq_ignore_ascii_case(w))
        {
            words.push(w.clone());
        }
    }
    let template_body = match store.meeting_template_body(meeting_id) {
        Ok(Some(body)) if !body.trim().is_empty() => Some(body),
        Ok(_) => None,
        Err(_) => {
            log::warn!("meeting {meeting_id}: template_read_failed");
            None
        }
    };
    AfterStopConfig {
        delete_audio_after_notes: s.delete_audio_after_notes,
        save_notes_as_markdown: s.save_notes_as_markdown,
        notes_markdown_folder: s.notes_markdown_folder.clone().map(PathBuf::from),
        custom_words: words,
        template_body,
        hooks: AfterStopHooks::default(),
    }
}

fn config_from_app(app: &AppHandle, store: &MeetingsStore, meeting_id: i64) -> AfterStopConfig {
    let s = settings::get_settings(app);
    config_from_settings(&s, store, meeting_id)
}

fn dictation_is_active(app: &AppHandle) -> bool {
    app.try_state::<Arc<AudioRecordingManager>>()
        .map(|am| am.is_recording())
        .unwrap_or(false)
}

/// Start the 60-second rolling-notes background ticker for a live recording meeting.
pub fn start_rolling_if_managed(app: &AppHandle, meeting_id: i64) {
    let Some(pipeline_state) = app.try_state::<Arc<MeetingPipelineState>>() else {
        return;
    };
    let pipeline = Arc::clone(pipeline_state.inner());
    let cancel = pipeline.register_rolling(meeting_id);
    let app_handle = app.clone();

    std::thread::spawn(move || {
        let mut waited_secs = 0u64;
        loop {
            std::thread::sleep(Duration::from_secs(1));
            if cancel.load(Ordering::Relaxed) {
                return;
            }
            waited_secs += 1;
            if waited_secs < ROLLING_TICK_SECS {
                continue;
            }
            waited_secs = 0;

            let Ok(store) = MeetingsStore::open_app(&app_handle) else {
                continue;
            };
            let Ok(mut generator) = resolve_local_notes_generator(&app_handle) else {
                continue;
            };
            let dictating = dictation_is_active(&app_handle);
            let queued = pending_chunk_count();
            match rolling_tick_once(
                &store,
                &pipeline,
                meeting_id,
                dictating,
                queued,
                &mut generator,
            ) {
                Ok(Some(payload)) => {
                    let _ = app_handle.emit(MEETING_NOTES_SO_FAR_EVENT, payload);
                }
                Ok(None) => {}
                Err(_) => {
                    log::warn!("meeting {meeting_id}: rolling piece skipped");
                }
            }
        }
    });
}

/// Run the worker shared by Stop and Retry. The progress ticker is joined before
/// any failed event is published, including when the store or generator panics.
fn run_after_stop_job(
    pipeline: &MeetingPipelineState,
    meeting_id: i64,
    open_store: impl Fn() -> Result<MeetingsStore>,
    run: impl FnOnce(&MeetingsStore) -> Result<AfterStopOutcome>,
    mut on_tick: impl FnMut(NotesProgressPayload) + Send,
    on_failed: impl FnOnce(NotesFailedPayload),
) -> Option<usize> {
    use std::panic::{catch_unwind, AssertUnwindSafe};
    use std::sync::mpsc::{channel, RecvTimeoutError};

    if !pipeline.try_begin_job(meeting_id, None) {
        return None;
    }

    let job_started = Instant::now();
    log_notes_stage(meeting_id, "job_start", job_started);
    let mut store = None;
    let outcome = std::thread::scope(|scope| {
        let (stop_ticker, ticker_stop) = channel::<()>();
        let ticker = std::thread::Builder::new().spawn_scoped(scope, move || {
            let started = Instant::now();
            while ticker_stop.recv_timeout(Duration::from_secs(1)) == Err(RecvTimeoutError::Timeout)
            {
                let Some(job) = pipeline.snapshot_job(meeting_id) else {
                    return;
                };
                if !job.running {
                    return;
                }
                let elapsed = started.elapsed().as_secs();
                pipeline.update_progress(
                    meeting_id,
                    elapsed,
                    job.estimate_secs,
                    job.calls_done,
                    job.calls_total,
                );
                on_tick(NotesProgressPayload {
                    meeting_id,
                    phase: "finishing".to_string(),
                    elapsed_secs: elapsed,
                    estimate_secs: job.estimate_secs,
                    progress_label: format_finishing_label(elapsed, job.estimate_secs),
                    calls_done: job.calls_done,
                    calls_total: job.calls_total.max(1),
                });
            }
        });

        let outcome = catch_unwind(AssertUnwindSafe(|| {
            let opened = open_store().map_err(|_| "store_open_failed")?;
            let opened = store.insert(opened);
            match run(opened).map_err(|_| "notes_job_failed")? {
                AfterStopOutcome::Empty => Ok((None, None)),
                AfterStopOutcome::Failed { reason } => Ok((None, Some(reason))),
                AfterStopOutcome::Ready { .. } => {
                    let left_out_count = load_left_out_spans(opened, meeting_id)
                        .map(|rows| rows.len())
                        .unwrap_or(0);
                    Ok((Some(left_out_count), None))
                }
            }
        }));
        drop(stop_ticker);
        if let Ok(ticker) = ticker {
            let _ = ticker.join();
        }
        outcome
    });

    let reason = match outcome {
        Ok(Ok((left_out_count, None))) => {
            let end_stage = if left_out_count.is_some() {
                "job_end_ready"
            } else {
                "job_end_empty"
            };
            log_notes_stage(meeting_id, end_stage, job_started);
            return left_out_count;
        }
        Ok(Ok((_, Some(reason)))) => reason,
        failure => {
            let code = match failure {
                Ok(Err(code)) => code,
                _ => "notes_job_panicked",
            };
            log::warn!("meeting {meeting_id}: {code}");
            // A transient open failure may have cleared. A still inaccessible
            // database cannot be changed, so the live snapshot uses job state.
            let persisted = catch_unwind(AssertUnwindSafe(|| {
                if store.is_none() {
                    store = open_store().ok();
                }
                store
                    .as_ref()
                    .is_some_and(|store| store.set_status(meeting_id, "notes_failed").is_ok())
            }))
            .unwrap_or(false);
            if !persisted {
                log::warn!("meeting {meeting_id}: notes_failure_status_not_saved");
            }
            pipeline.finish_job_failed(meeting_id, NotesFailReason::Failed);
            NotesFailReason::Failed
        }
    };

    let end_stage = if reason == NotesFailReason::TimedOut {
        "job_end_timed_out"
    } else {
        "job_end_failed"
    };
    log_notes_stage(meeting_id, end_stage, job_started);
    on_failed(NotesFailedPayload {
        meeting_id,
        reason: reason.as_str().to_string(),
    });
    None
}

/// Stop any active rolling ticker and spawn the after-Stop notes job (with a 1-second
/// progress emitter) if `MeetingPipelineState` is managed on `app`.
pub fn stop_rolling_and_run_after_stop(app: &AppHandle, meeting_id: i64) {
    let Some(pipeline_state) = app.try_state::<Arc<MeetingPipelineState>>() else {
        return;
    };
    let pipeline = Arc::clone(pipeline_state.inner());
    pipeline.stop_rolling(meeting_id);
    if pipeline.is_running(meeting_id) {
        return;
    }

    let app_handle = app.clone();
    std::thread::spawn(move || {
        let extras = run_after_stop_job(
            &pipeline,
            meeting_id,
            || MeetingsStore::open_app(&app_handle),
            |store| {
                let config = config_from_app(&app_handle, store, meeting_id);
                let generator = resolve_local_notes_generator(&app_handle);
                run_after_stop_with_hooks_inner(
                    store,
                    &pipeline,
                    meeting_id,
                    &config,
                    generator,
                    |payload| {
                        let _ = app_handle.emit(MEETING_NOTES_PROGRESS_EVENT, payload);
                    },
                    |title, time_to_notes_secs| {
                        let _ = app_handle.emit(
                            MEETING_NOTES_READY_EVENT,
                            NotesReadyPayload {
                                meeting_id,
                                time_to_notes_secs,
                                title: title.to_string(),
                            },
                        );
                    },
                    || maybe_run_speaker_split_for_app(&app_handle, meeting_id),
                    true,
                )
            },
            |payload| {
                let _ = app_handle.emit(MEETING_NOTES_PROGRESS_EVENT, payload);
            },
            |payload| {
                let _ = app_handle.emit(MEETING_NOTES_FAILED_EVENT, payload);
            },
        );

        if let Some(left_out_count) = extras {
            let _ = app_handle.emit(
                MEETING_EXTRAS_READY_EVENT,
                ExtrasReadyPayload {
                    meeting_id,
                    left_out_count,
                },
            );
        }
    });
}

#[cfg(feature = "speaker-split")]
fn maybe_run_speaker_split_for_app(app: &AppHandle, meeting_id: i64) -> Result<usize> {
    let Some(mm) = app.try_state::<Arc<ModelManager>>() else {
        return Ok(0);
    };
    let Ok(seg_path) = mm.get_model_path(ModelManager::PYANNOTE_SEGMENTATION_MODEL_ID) else {
        return Ok(0);
    };
    let Ok(emb_path) = mm.get_model_path(ModelManager::WESPEAKER_EMBEDDING_MODEL_ID) else {
        return Ok(0);
    };
    let dir = crate::portable::app_data_dir(app)?;
    let spans = crate::meeting_speakers::run_speaker_split_with_cap(
        &dir, meeting_id, &seg_path, &emb_path,
    )?;
    if !spans.is_empty() {
        let store = MeetingsStore::open(&dir)?;
        let count = crate::meeting_speakers::speaker_slots(&store, meeting_id)
            .map(|s| s.len())
            .unwrap_or(0);
        let _ = app.emit(
            MEETING_SPEAKERS_READY_EVENT,
            SpeakersReadyPayload {
                meeting_id,
                speaker_count: count,
            },
        );
        return Ok(count);
    }
    Ok(0)
}

#[cfg(not(feature = "speaker-split"))]
fn maybe_run_speaker_split_for_app(_app: &AppHandle, _meeting_id: i64) -> Result<usize> {
    Ok(0)
}

/// Startup helper called from `lib.rs` once `MeetingPipelineState` is managed.
pub fn sweep_interrupted_on_startup(app: &AppHandle) {
    let Some(pipeline) = app.try_state::<Arc<MeetingPipelineState>>() else {
        return;
    };
    let Ok(store) = MeetingsStore::open_app(app) else {
        return;
    };
    if sweep_interrupted_meetings(&store, pipeline.inner()).is_err() {
        log::warn!("meeting startup sweep failed");
    }
}

/// Trigger a real notes Retry and return the current snapshot immediately.
pub fn trigger_retry_meeting_notes(
    app: &AppHandle,
    meeting_id: i64,
) -> Result<PipelineNotesSnapshot, String> {
    let store = MeetingsStore::open_app(app).map_err(|e| e.to_string())?;
    stop_rolling_and_run_after_stop(app, meeting_id);
    let pipeline = app.try_state::<Arc<MeetingPipelineState>>();
    build_meeting_notes_snapshot(&store, pipeline.as_deref().map(Arc::as_ref), meeting_id)
        .map_err(|e| e.to_string())
}

#[tauri::command(async)]
#[specta::specta]
pub fn rename_meeting(app: AppHandle, meeting_id: i64, title: String) -> Result<String, String> {
    let store = MeetingsStore::open_app(&app).map_err(|e| e.to_string())?;
    let pipeline = app.try_state::<Arc<MeetingPipelineState>>();
    rename_meeting_title(
        &store,
        pipeline.as_deref().map(Arc::as_ref),
        meeting_id,
        &title,
    )
    .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managers::meetings::MeetingChannel;
    use std::fs;

    struct FakeGen {
        fail: bool,
        calls: usize,
        title_reply: String,
    }

    impl FakeGen {
        fn ok(title_reply: &str) -> Self {
            Self {
                fail: false,
                calls: 0,
                title_reply: title_reply.to_string(),
            }
        }
        fn failing() -> Self {
            Self {
                fail: true,
                calls: 0,
                title_reply: String::new(),
            }
        }
    }

    impl NotesGenerator for FakeGen {
        fn generate(&mut self, prompt: &str) -> Result<String> {
            self.calls += 1;
            if self.fail {
                return Err(anyhow!("synthetic generator failure"));
            }
            if prompt.starts_with("Write a short title") {
                return Ok(self.title_reply.clone());
            }
            let mut out = Vec::new();
            for line in prompt.lines() {
                if let Some((id_str, body)) =
                    line.strip_prefix("[S").and_then(|l| l.split_once("] "))
                {
                    if body.contains("Friday") {
                        out.push(format!(
                            "DECISION: Ship desktop release on Friday [S{id_str}]"
                        ));
                    } else if body.contains("budget") {
                        out.push(format!("ACTION: Me | Send the budget sheet [S{id_str}]"));
                    } else if body.contains("question") {
                        out.push(format!("QUESTION: Who owns the checklist? [S{id_str}]"));
                    } else if out.is_empty() {
                        out.push(format!("SUMMARY: Reviewed launch plan [S{id_str}]"));
                    }
                }
            }
            if out.is_empty() {
                if let Some((id_str, _)) = prompt
                    .lines()
                    .find_map(|l| l.strip_prefix("[S").and_then(|r| r.split_once("] ")))
                {
                    out.push(format!("SUMMARY: Covered team updates [S{id_str}]"));
                }
            }
            Ok(out.join("\n"))
        }
    }

    fn seed_meeting_with_audio(
        store: &MeetingsStore,
        root: &std::path::Path,
    ) -> (i64, Vec<i64>, PathBuf) {
        let id = store.start_meeting("Meeting", "parakeet").unwrap();
        let s1 = store
            .insert_segment(id, 5_000, 12_000, MeetingChannel::Me, "Ship on Friday.")
            .unwrap();
        let s2 = store
            .insert_segment(
                id,
                15_000,
                22_000,
                MeetingChannel::Others,
                "Me will send the budget sheet.",
            )
            .unwrap();
        let s3 = store
            .insert_segment(
                id,
                25_000,
                31_000,
                MeetingChannel::Others,
                "Open question: who owns the checklist?",
            )
            .unwrap();
        store.finalise(id, false).unwrap();
        let audio = root.join("meetings").join(id.to_string());
        fs::create_dir_all(&audio).unwrap();
        fs::write(audio.join("mic.wav"), b"mic").unwrap();
        fs::write(audio.join("system.wav"), b"sys").unwrap();
        (id, vec![s1, s2, s3], audio)
    }

    #[test]
    fn after_stop_panic_stops_progress_and_retry_completes() {
        struct PanicGen(std::sync::mpsc::Receiver<()>);

        impl NotesGenerator for PanicGen {
            fn generate(&mut self, _: &str) -> Result<String> {
                self.0.recv_timeout(Duration::from_secs(5)).unwrap();
                panic!("synthetic generator panic");
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let pipeline = MeetingPipelineState::new();
        let (id, _, audio) = seed_meeting_with_audio(&store, dir.path());
        let cfg = AfterStopConfig::default();
        let (tick_send, tick_recv) = std::sync::mpsc::channel();
        let ticked = AtomicBool::new(false);
        let ticker_seen = &ticked;
        let mut failed = Vec::new();

        assert_eq!(
            run_after_stop_job(
                &pipeline,
                id,
                || Ok(store.clone()),
                |store| {
                    run_after_stop_with_hooks_inner(
                        store,
                        &pipeline,
                        id,
                        &cfg,
                        Ok(PanicGen(tick_recv)),
                        |_| {},
                        |_, _| {},
                        || Ok(0),
                        true,
                    )
                },
                move |payload| {
                    assert_eq!(payload.meeting_id, id);
                    ticker_seen.store(true, Ordering::Relaxed);
                    let _ = tick_send.send(());
                },
                |event| failed.push(event),
            ),
            None
        );
        assert!(ticked.load(Ordering::Relaxed));
        assert_eq!(store.meeting(id).unwrap().status, "notes_failed");
        let snapshot = build_meeting_notes_snapshot(&store, Some(&pipeline), id).unwrap();
        assert_eq!(snapshot.state, "failed");
        assert_eq!(snapshot.failure_reason.as_deref(), Some("failed"));
        assert!(!pipeline.is_running(id));
        assert!(audio.exists());
        assert_eq!(
            failed,
            vec![NotesFailedPayload {
                meeting_id: id,
                reason: "failed".into(),
            }]
        );

        // Retry enters the same job dispatcher as the after-stop command.
        let mut ready = 0;
        let extras = run_after_stop_job(
            &pipeline,
            id,
            || Ok(store.clone()),
            |store| {
                run_after_stop_with_hooks_inner(
                    store,
                    &pipeline,
                    id,
                    &cfg,
                    Ok(FakeGen::ok("Retry Recovery")),
                    |_| {},
                    |_, _| ready += 1,
                    || Ok(0),
                    true,
                )
            },
            |_| {},
            |event| failed.push(event),
        );
        assert!(extras.is_some());
        assert_eq!(ready, 1);
        assert_eq!(failed.len(), 1);
        assert_eq!(store.meeting(id).unwrap().status, "notes_ready");
        let snapshot = build_meeting_notes_snapshot(&store, Some(&pipeline), id).unwrap();
        assert_eq!(snapshot.state, "ready");
        assert!(snapshot.failure_reason.is_none());
        assert!(!pipeline.is_running(id));
    }

    #[test]
    fn after_stop_store_open_error_releases_job_and_emits_failure() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let (id, _, _) = seed_meeting_with_audio(&store, dir.path());
        let unavailable = dir.path().join("not-a-directory");
        fs::write(&unavailable, b"fixture").unwrap();

        for recover_for_status_write in [false, true] {
            let pipeline = MeetingPipelineState::new();
            store.set_status(id, "transcript_ready").unwrap();
            let open_calls = std::cell::Cell::new(0);
            let mut failed = Vec::new();
            assert_eq!(
                run_after_stop_job(
                    &pipeline,
                    id,
                    || {
                        open_calls.set(open_calls.get() + 1);
                        if recover_for_status_write && open_calls.get() == 2 {
                            return Ok(store.clone());
                        }
                        MeetingsStore::open(&unavailable)
                    },
                    |_| panic!("notes work must not run when opening the store fails"),
                    |_| {},
                    |event| failed.push(event),
                ),
                None
            );
            assert_eq!(open_calls.get(), 2);
            assert!(!pipeline.is_running(id));
            let snapshot = build_meeting_notes_snapshot(&store, Some(&pipeline), id).unwrap();
            assert_eq!(snapshot.state, "failed");
            assert_eq!(snapshot.failure_reason.as_deref(), Some("failed"));
            assert_eq!(
                store.meeting(id).unwrap().status,
                if recover_for_status_write {
                    "notes_failed"
                } else {
                    "transcript_ready"
                }
            );
            assert_eq!(
                failed,
                vec![NotesFailedPayload {
                    meeting_id: id,
                    reason: "failed".into(),
                }]
            );
        }
    }

    #[test]
    fn after_stop_generates_notes_title_retention_and_markdown_file() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let pipeline = MeetingPipelineState::new();
        let (id, _segs, audio_dir) = seed_meeting_with_audio(&store, dir.path());
        save_meeting_notepad_points(
            &store,
            id,
            "Ship desktop release Friday\nCheck budget",
            1_000,
        )
        .unwrap();

        let md_dir = dir.path().join("notes-md");
        let cfg = AfterStopConfig {
            delete_audio_after_notes: true,
            save_notes_as_markdown: true,
            notes_markdown_folder: Some(md_dir.clone()),
            ..Default::default()
        };
        let mut progress_events = Vec::new();
        let outcome = run_after_stop_with_generator(
            &store,
            &pipeline,
            id,
            &cfg,
            Ok(FakeGen::ok("\"Desktop Release Launch Plan\"")),
            |ev| progress_events.push(ev),
        )
        .unwrap();

        assert!(!progress_events.is_empty());
        match outcome {
            AfterStopOutcome::Ready {
                title,
                markdown_path,
                used_rolling_pieces,
                ..
            } => {
                assert_eq!(title, "Desktop Release Launch Plan");
                assert!(!used_rolling_pieces);
                let md = markdown_path.expect("markdown written");
                assert!(md.starts_with(fs::canonicalize(&md_dir).unwrap()));
                assert!(fs::read_to_string(&md)
                    .unwrap()
                    .contains("Ship desktop release"));
            }
            other => panic!("unexpected outcome: {other:?}"),
        }
        assert_eq!(store.meeting(id).unwrap().status, "notes_ready");
        assert!(
            !audio_dir.exists(),
            "audio deleted only after notes succeed"
        );

        let snap = build_meeting_notes_snapshot(&store, Some(&pipeline), id).unwrap();
        assert_eq!(snap.state, "ready");
        assert!(snap
            .lines
            .iter()
            .any(|l| l.kind == "decision" && l.from_notepad));
        assert!(snap.lines.iter().any(|l| l.kind == "action"));
        assert!(snap.lines.iter().any(|l| l.kind == "question"));
    }

    struct DeadlineGen {
        block_title: bool,
        block_context: bool,
        good: FakeGen,
    }

    impl DeadlineGen {
        fn wait_for_cancel(call: &crate::meeting_notes_runner::NotesCall) -> Result<String> {
            let started = Instant::now();
            while !call.cancel.load(Ordering::Acquire) && started.elapsed() < Duration::from_secs(2)
            {
                std::thread::sleep(Duration::from_millis(1));
            }
            assert!(
                call.cancel.load(Ordering::Acquire),
                "watchdog never cancelled"
            );
            Err(anyhow!("synthetic cancelled operation"))
        }
    }

    impl NotesGenerator for DeadlineGen {
        fn generate(&mut self, prompt: &str) -> Result<String> {
            self.good.generate(prompt)
        }

        fn call_timeout(&self) -> Duration {
            Duration::from_millis(50)
        }

        fn context_window_with_deadline(
            &mut self,
            call: &crate::meeting_notes_runner::NotesCall,
        ) -> Result<usize> {
            if self.block_context {
                Self::wait_for_cancel(call)?;
            }
            Ok(DEFAULT_LOCAL_NOTES_N_CTX)
        }

        fn generate_with_deadline(
            &mut self,
            prompt: &str,
            call: &crate::meeting_notes_runner::NotesCall,
        ) -> Result<String> {
            if self.block_title == prompt.starts_with("Write a short title") {
                Self::wait_for_cancel(call)
            } else {
                self.generate(prompt)
            }
        }
    }

    #[test]
    fn notes_piece_or_cold_context_timeout_releases_job_and_allows_retry() {
        for block_context in [false, true] {
            let store_dir = tempfile::tempdir().unwrap();
            let store = MeetingsStore::open(store_dir.path()).unwrap();
            let (id, _, _) = seed_meeting_with_audio(&store, store_dir.path());
            let pipeline = MeetingPipelineState::new();
            let config = AfterStopConfig::default();
            let started = Instant::now();
            let outcome = run_after_stop_with_generator(
                &store,
                &pipeline,
                id,
                &config,
                Ok(DeadlineGen {
                    block_title: false,
                    block_context,
                    good: FakeGen::ok("Fixture Title"),
                }),
                |_| {},
            )
            .unwrap();
            assert_eq!(
                outcome,
                AfterStopOutcome::Failed {
                    reason: NotesFailReason::TimedOut,
                }
            );
            assert!(started.elapsed() < Duration::from_millis(1050));
            assert!(!pipeline.is_running(id));
            assert!(store.notes(id).unwrap().is_empty());
            let snapshot = build_meeting_notes_snapshot(&store, Some(&pipeline), id).unwrap();
            assert_eq!(snapshot.state, "failed");
            assert_eq!(snapshot.failure_reason.as_deref(), Some("timed_out"));

            let retry = run_after_stop_with_generator(
                &store,
                &pipeline,
                id,
                &config,
                Ok(FakeGen::ok("Fixture Retry")),
                |_| {},
            )
            .unwrap();
            assert!(matches!(retry, AfterStopOutcome::Ready { .. }));
            assert!(!pipeline.is_running(id));
        }
    }

    #[test]
    fn title_timeout_keeps_notes_ready_with_the_default_title() {
        let store_dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(store_dir.path()).unwrap();
        let (id, _, _) = seed_meeting_with_audio(&store, store_dir.path());
        let pipeline = MeetingPipelineState::new();
        let expected = fallback_meeting_title(store.meeting(id).unwrap().started_at);
        let mut ready = 0;
        let started = Instant::now();
        let outcome = run_after_stop_with_hooks(
            &store,
            &pipeline,
            id,
            &AfterStopConfig::default(),
            Ok(DeadlineGen {
                block_title: true,
                block_context: false,
                good: FakeGen::ok("Fixture Title"),
            }),
            |_| {},
            |title, _| {
                assert_eq!(title, expected);
                ready += 1;
            },
            || Ok(0),
        )
        .unwrap();
        assert!(matches!(outcome, AfterStopOutcome::Ready { title, .. } if title == expected));
        assert!(started.elapsed() < Duration::from_millis(1050));
        assert_eq!(ready, 1);
        assert_eq!(store.meeting(id).unwrap().status, "notes_ready");
    }

    #[test]
    fn failed_chunks_show_retry_and_silence_stays_empty() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let pipeline = MeetingPipelineState::new();
        let silence = store.start_meeting("Silent fixture", "fixture").unwrap();
        let failed = store.start_meeting("Failed fixture", "fixture").unwrap();
        store
            .insert_segment(silence, 0, 1_000, MeetingChannel::Me, "")
            .unwrap();
        store
            .insert_failed_segment(failed, 0, 1_000, MeetingChannel::Me)
            .unwrap();
        store
            .insert_failed_segment(failed, 1_000, 2_000, MeetingChannel::Others)
            .unwrap();
        let discarded = store
            .start_meeting("Discarded success fixture", "fixture")
            .unwrap();
        store
            .insert_failed_segment(discarded, 0, 1_000, MeetingChannel::Me)
            .unwrap();
        store.record_discarded_successful_chunk(discarded).unwrap();
        for id in [silence, failed, discarded] {
            store.finalise(id, false).unwrap();
        }
        let run = |id| {
            run_after_stop_with_generator::<FakeGen, _>(
                &store,
                &pipeline,
                id,
                &AfterStopConfig::default(),
                Err(NotesFailReason::NoModel),
                |_| {},
            )
            .unwrap()
        };
        assert_eq!(run(silence), AfterStopOutcome::Empty);
        assert_eq!(run(discarded), AfterStopOutcome::Empty);
        assert_eq!(
            run(failed),
            AfterStopOutcome::Failed {
                reason: NotesFailReason::TranscriptionFailed,
            }
        );
        let snapshot = build_meeting_notes_snapshot(&store, Some(&pipeline), failed).unwrap();
        assert_eq!(snapshot.state, "failed");
        assert_eq!(
            snapshot.failure_reason.as_deref(),
            Some("transcription_failed")
        );
        let reopened = build_meeting_notes_snapshot(&store, None, failed).unwrap();
        assert_eq!(
            reopened.failure_reason.as_deref(),
            Some("transcription_failed")
        );
        assert!(!pipeline.is_running(failed));

        store
            .insert_segment(
                failed,
                2_000,
                3_000,
                MeetingChannel::Me,
                "Recovered fixture.",
            )
            .unwrap();
        let retry = run_after_stop_with_generator(
            &store,
            &pipeline,
            failed,
            &AfterStopConfig::default(),
            Ok(FakeGen::ok("Fixture Retry")),
            |_| {},
        )
        .unwrap();
        assert!(matches!(retry, AfterStopOutcome::Ready { .. }));
    }

    #[test]
    fn stages_log_only_metadata_even_when_the_model_sees_fixture_content() {
        use crate::meeting_notes_runner::NOTES_STAGE_CAPTURE;
        struct MarkedNotes(i64);
        impl NotesGenerator for MarkedNotes {
            fn generate(&mut self, prompt: &str) -> Result<String> {
                assert!(prompt.contains("internal_fixture_marker"));
                Ok(format!("SUMMARY: internal_fixture_marker [S{}]", self.0))
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let pipeline = MeetingPipelineState::new();
        let id = store
            .start_meeting("Fixed fixture title", "fixture")
            .unwrap();
        let seg = store
            .insert_segment(id, 0, 1_000, MeetingChannel::Me, "internal_fixture_marker")
            .unwrap();
        store.finalise(id, false).unwrap();

        NOTES_STAGE_CAPTURE.with(|capture| *capture.borrow_mut() = Some(Vec::new()));
        let result = run_after_stop_with_generator(
            &store,
            &pipeline,
            id,
            &AfterStopConfig::default(),
            Ok(MarkedNotes(seg)),
            |_| {},
        );
        let stages = NOTES_STAGE_CAPTURE.with(|capture| capture.borrow_mut().take().unwrap());
        assert!(matches!(result.unwrap(), AfterStopOutcome::Ready { .. }));
        assert!(store
            .notes(id)
            .unwrap()
            .iter()
            .any(|note| note.text.contains("internal_fixture_marker")));
        for stage in [
            "job_start",
            "model_context_start",
            "model_context_end",
            "model_call_start",
            "model_call_end",
            "notes_saved",
            "title_done",
            "job_end_ready",
        ] {
            assert!(
                stages
                    .iter()
                    .any(|line| line.contains(&format!("stage={stage} "))),
                "{stage}"
            );
        }
        let prefix = format!("meeting_id={id} stage=");
        for line in stages {
            assert!(!line.contains("internal_fixture_marker"));
            let (_, millis) = line
                .strip_prefix(&prefix)
                .unwrap()
                .split_once(" elapsed_ms=")
                .unwrap();
            assert!(millis.parse::<u128>().is_ok());
        }
    }

    #[test]
    fn failed_notes_keeps_transcript_notepad_audio_and_allows_retry() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let pipeline = MeetingPipelineState::new();
        let (id, _, audio_dir) = seed_meeting_with_audio(&store, dir.path());
        save_meeting_notepad_points(&store, id, "Keep this point safe", 500).unwrap();

        let cfg = AfterStopConfig {
            delete_audio_after_notes: true,
            ..Default::default()
        };
        let failed = run_after_stop_with_generator(
            &store,
            &pipeline,
            id,
            &cfg,
            Ok(FakeGen::failing()),
            |_| {},
        )
        .unwrap();
        assert_eq!(
            failed,
            AfterStopOutcome::Failed {
                reason: NotesFailReason::Failed
            }
        );
        assert_eq!(store.meeting(id).unwrap().status, "notes_failed");
        assert!(audio_dir.join("mic.wav").exists());
        assert!(audio_dir.join("system.wav").exists());
        assert_eq!(store.segments(id).unwrap().len(), 3);
        assert_eq!(read_notepad_points(&store, id).unwrap().len(), 1);

        // Retry with working generator succeeds cleanly.
        let retried = run_after_stop_with_generator(
            &store,
            &pipeline,
            id,
            &cfg,
            Ok(FakeGen::ok("Retry Recovery")),
            |_| {},
        )
        .unwrap();
        assert!(matches!(retried, AfterStopOutcome::Ready { .. }));
        assert_eq!(store.meeting(id).unwrap().status, "notes_ready");
        assert!(!audio_dir.exists());
    }

    #[test]
    fn no_model_and_startup_sweep_mark_failed_with_specific_reasons() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let pipeline = MeetingPipelineState::new();
        let (id1, _, audio1) = seed_meeting_with_audio(&store, dir.path());
        let (id2, _, _) = seed_meeting_with_audio(&store, dir.path());

        let cfg = AfterStopConfig {
            delete_audio_after_notes: true,
            ..Default::default()
        };
        let out = run_after_stop_with_generator::<FakeGen, _>(
            &store,
            &pipeline,
            id1,
            &cfg,
            Err(NotesFailReason::NoModel),
            |_| {},
        )
        .unwrap();
        assert_eq!(
            out,
            AfterStopOutcome::Failed {
                reason: NotesFailReason::NoModel
            }
        );
        assert!(audio1.exists());
        let snap1 = build_meeting_notes_snapshot(&store, Some(&pipeline), id1).unwrap();
        assert_eq!(snap1.state, "failed");
        assert_eq!(snap1.failure_reason.as_deref(), Some("no_model"));

        // id2 is still at transcript_ready with spoken segments -> startup sweep marks interrupted.
        let swept = sweep_interrupted_meetings(&store, &pipeline).unwrap();
        assert_eq!(swept, vec![id2]);
        let snap2 = build_meeting_notes_snapshot(&store, Some(&pipeline), id2).unwrap();
        assert_eq!(snap2.state, "failed");
        assert_eq!(snap2.failure_reason.as_deref(), Some("interrupted"));
    }

    #[test]
    fn snapshot_hides_uncited_lines_uses_exact_start_ms_and_60_percent_notepad_match() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let id = store.start_meeting("Sync", "parakeet").unwrap();
        let s1 = store
            .insert_segment(id, 10_000, 15_000, MeetingChannel::Me, "Opening")
            .unwrap();
        let s2 = store
            .insert_segment(id, 95_000, 102_000, MeetingChannel::Others, "Ship Friday")
            .unwrap();
        store
            .save_notes(
                id,
                &[
                    StoredNote {
                        kind: "decision".to_string(),
                        text: "Lock desktop release scope for Friday".to_string(),
                        owner: None,
                        citations: vec![s2],
                    },
                    StoredNote {
                        kind: "summary".to_string(),
                        text: "Hallucinated citation must be hidden".to_string(),
                        owner: None,
                        citations: vec![999_999],
                    },
                    StoredNote {
                        kind: "action".to_string(),
                        text: "Send summary notes".to_string(),
                        owner: None,
                        citations: vec![s1],
                    },
                ],
            )
            .unwrap();
        store.set_status(id, "notes_ready").unwrap();
        save_meeting_notepad_points(&store, id, "desktop release scope Friday", 0).unwrap();

        let snap = build_meeting_notes_snapshot(&store, None, id).unwrap();
        assert_eq!(snap.oversized_count, 1);
        assert_eq!(snap.lines.len(), 2);
        assert_eq!(snap.lines[0].start_ms, Some(95_000));
        assert!(snap.lines[0].from_notepad);
        assert_eq!(snap.lines[1].start_ms, Some(10_000));
        assert!(!snap.lines[1].from_notepad);

        // 3 yes + 3 no fixture pairs for 60% 3+-letter word overlap rule.
        assert!(matches_notepad_point(
            "Ship the desktop release on Friday",
            &["desktop release Friday".to_string()]
        ));
        assert!(matches_notepad_point(
            "Agreed to keep export plain Markdown",
            &["plain markdown export".to_string()]
        ));
        assert!(matches_notepad_point(
            "Budget review moves to Tuesday morning",
            &["budget review Tuesday".to_string()]
        ));
        assert!(!matches_notepad_point(
            "Ship the homepage on Monday",
            &["budget review Tuesday afternoon".to_string()]
        ));
        assert!(!matches_notepad_point(
            "Small coffee chat before kickoff",
            &["security audit signoff timeline".to_string()]
        ));
        assert!(!matches_notepad_point(
            "Updated onboarding icon colors",
            &["database migration rollback plan".to_string()]
        ));
    }

    #[test]
    fn rolling_yields_during_dictation_and_queue_depth_and_handles_multi_piece_meetings() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let pipeline = MeetingPipelineState::new();
        let id = store.start_meeting("Meeting", "parakeet").unwrap();

        // Populate enough segments to exceed the 4,096 one-shot budget and span > 5 min.
        let filler = "quarterly engineering roadmap milestone discussion ".repeat(16);
        for i in 0..45i64 {
            let start = i * 10_000;
            store
                .insert_segment(
                    id,
                    start,
                    start + 9_000,
                    MeetingChannel::Others,
                    &format!("Segment {i}: Friday {filler}"),
                )
                .unwrap();
        }

        let mut gen = FakeGen::ok("Roadmap Review");
        // Yield when dictation active.
        assert!(rolling_tick_once(&store, &pipeline, id, true, 0, &mut gen)
            .unwrap()
            .is_none());
        // Yield when > 2 chunks queued.
        assert!(rolling_tick_once(&store, &pipeline, id, false, 3, &mut gen)
            .unwrap()
            .is_none());
        // Multi-piece meeting runs one bounded rolling piece when idle and queue <= 2.
        let rolling = rolling_tick_once(&store, &pipeline, id, false, 2, &mut gen)
            .unwrap()
            .expect("multi-piece meeting should produce rolling notes");
        assert_eq!(gen.calls, 1);
        assert!(!rolling.lines.is_empty());

        store.finalise(id, false).unwrap();
        let out = run_after_stop_with_generator(
            &store,
            &pipeline,
            id,
            &AfterStopConfig::default(),
            Ok(FakeGen::ok("Engineering Roadmap Review")),
            |_| {},
        )
        .unwrap();
        match out {
            AfterStopOutcome::Ready {
                title,
                notes_count,
                used_rolling_pieces,
                ..
            } => {
                assert_eq!(title, "Engineering Roadmap Review");
                assert!(notes_count >= 1);
                assert!(used_rolling_pieces);
            }
            other => panic!("expected Ready outcome for multi-piece meeting, got {other:?}"),
        }
        assert_eq!(store.meeting(id).unwrap().status, "notes_ready");
        assert_eq!(store.segments(id).unwrap().len(), 45);
    }

    #[test]
    fn multi_piece_meeting_succeeds_via_map_merge_on_all_three_paths() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let pipeline = MeetingPipelineState::new();
        let id = store
            .start_meeting("Long Board Review", "parakeet")
            .unwrap();

        // 40 segments (~8,000 est. tokens, > 6 min): unambiguously multi-piece at 4,096.
        let filler = "we reviewed platform architecture and rollout milestones ".repeat(14);
        for i in 0..40i64 {
            let start = i * 10_000;
            store
                .insert_segment(
                    id,
                    start,
                    start + 9_000,
                    MeetingChannel::Others,
                    &format!("Turn {i}: {filler}"),
                )
                .unwrap();
        }
        store.finalise(id, false).unwrap();

        struct BoundedCapturingGen {
            prompts: Arc<Mutex<Vec<String>>>,
        }
        impl NotesGenerator for BoundedCapturingGen {
            fn generate(&mut self, prompt: &str) -> Result<String> {
                let est = estimate_tokens(prompt);
                let limit =
                    DEFAULT_LOCAL_NOTES_N_CTX - crate::meeting_notes_pieces::NOTES_MAX_TOKENS;
                assert!(
                    est <= limit,
                    "prompt ({est} est. tokens) exceeded context limit ({limit})"
                );
                self.prompts.lock().unwrap().push(prompt.to_string());
                if prompt.starts_with("Merge these partial meeting notes") {
                    let lines: Vec<String> = prompt
                        .lines()
                        .filter_map(|l| l.strip_prefix("- ").map(str::to_string))
                        .collect();
                    return Ok(lines.join("\n"));
                }
                if prompt.starts_with("Write a short title") {
                    return Ok("Platform Architecture Rollout".to_string());
                }
                let first_tag = prompt
                    .split("[S")
                    .skip(1)
                    .filter_map(|s| s.split(']').next())
                    .find(|tag| !tag.is_empty() && tag.bytes().all(|b| b.is_ascii_digit()))
                    .unwrap_or("1");
                Ok(format!(
                    "SUMMARY: Reviewed architecture milestone from segment {first_tag} [S{first_tag}]"
                ))
            }
        }

        // Path 1: Rolling during recording (`rolling_tick_once`) maps one bounded piece.
        let rolling_prompts = Arc::new(Mutex::new(Vec::<String>::new()));
        let mut rolling_gen = BoundedCapturingGen {
            prompts: Arc::clone(&rolling_prompts),
        };
        let rolling_out =
            rolling_tick_once(&store, &pipeline, id, false, 0, &mut rolling_gen).unwrap();
        assert!(
            rolling_out.is_some(),
            "rolling_tick_once must map one bounded piece for a multi-piece meeting"
        );
        assert_eq!(rolling_prompts.lock().unwrap().len(), 1);

        // Path 2: After-Stop (`run_after_stop_with_generator`) with rolling pieces present
        // maps remaining tail pieces and produces `notes_ready`.
        let after_stop_prompts = Arc::new(Mutex::new(Vec::<String>::new()));
        let after_stop_out = run_after_stop_with_generator(
            &store,
            &pipeline,
            id,
            &AfterStopConfig::default(),
            Ok(BoundedCapturingGen {
                prompts: Arc::clone(&after_stop_prompts),
            }),
            |_| {},
        )
        .unwrap();
        match after_stop_out {
            AfterStopOutcome::Ready {
                notes_count,
                used_rolling_pieces,
                ..
            } => {
                assert!(notes_count >= 2);
                assert!(used_rolling_pieces);
            }
            other => panic!("expected Ready after-Stop outcome, got {other:?}"),
        }
        assert_eq!(store.meeting(id).unwrap().status, "notes_ready");
        assert!(!after_stop_prompts.lock().unwrap().is_empty());

        // Path 3: Retry (`run_after_stop_with_generator` with fresh pipeline / empty rolling pieces,
        // simulating retry after a prior failure) maps all pieces and merges cleanly.
        let retry_pipeline = MeetingPipelineState::new();
        let retry_prompts = Arc::new(Mutex::new(Vec::<String>::new()));
        let retry_out = run_after_stop_with_generator(
            &store,
            &retry_pipeline,
            id,
            &AfterStopConfig::default(),
            Ok(BoundedCapturingGen {
                prompts: Arc::clone(&retry_prompts),
            }),
            |_| {},
        )
        .unwrap();
        match retry_out {
            AfterStopOutcome::Ready {
                notes_count,
                used_rolling_pieces,
                ..
            } => {
                assert!(notes_count >= 2);
                assert!(!used_rolling_pieces);
            }
            other => panic!("expected Ready Retry outcome, got {other:?}"),
        }
        assert_eq!(store.meeting(id).unwrap().status, "notes_ready");
        assert_eq!(store.segments(id).unwrap().len(), 40);
        assert!(store.notes(id).unwrap().len() >= 2);
        assert!(
            retry_prompts.lock().unwrap().len() >= 3,
            "Retry must map multiple pieces and merge cleanly"
        );

        // Direct runner entry point also succeeds via map-merge.
        let direct_prompts = Arc::new(Mutex::new(Vec::<String>::new()));
        let mut direct_gen = BoundedCapturingGen {
            prompts: Arc::clone(&direct_prompts),
        };
        let direct_out = crate::meeting_notes_runner::generate_meeting_notes(
            &store,
            id,
            &mut direct_gen,
            &mut |_| {},
        )
        .expect("direct runner must succeed for multi-piece meeting");
        assert!(direct_out.notes.len() >= 2);
        assert!(direct_prompts.lock().unwrap().len() >= 3);
    }

    struct ContextWindowErrorGen {
        prompts: Arc<Mutex<Vec<String>>>,
        context_window_calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl NotesGenerator for ContextWindowErrorGen {
        fn context_window(&mut self) -> Result<usize> {
            self.context_window_calls.fetch_add(1, Ordering::SeqCst);
            Err(anyhow!("synthetic context window read error"))
        }

        fn generate(&mut self, prompt: &str) -> Result<String> {
            self.prompts.lock().unwrap().push(prompt.to_string());
            Ok("SUMMARY: Should not run [S1]".to_string())
        }
    }

    #[test]
    fn after_stop_context_window_error_fails_notes_and_keeps_transcript() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let pipeline = MeetingPipelineState::new();
        let id = store
            .start_meeting("Context Read Check", "parakeet")
            .unwrap();
        for i in 0..3i64 {
            let start = i * 5_000;
            store
                .insert_segment(
                    id,
                    start,
                    start + 4_000,
                    MeetingChannel::Me,
                    &format!("Segment {i} discussing release timing."),
                )
                .unwrap();
        }
        store.finalise(id, false).unwrap();

        let recorded_prompts = Arc::new(Mutex::new(Vec::<String>::new()));
        let context_window_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut progress_phases = Vec::<String>::new();

        let out = run_after_stop_with_generator(
            &store,
            &pipeline,
            id,
            &AfterStopConfig::default(),
            Ok(ContextWindowErrorGen {
                prompts: Arc::clone(&recorded_prompts),
                context_window_calls: Arc::clone(&context_window_calls),
            }),
            |p| progress_phases.push(p.phase),
        )
        .unwrap();

        assert_eq!(
            out,
            AfterStopOutcome::Failed {
                reason: NotesFailReason::Failed
            }
        );
        assert_eq!(store.meeting(id).unwrap().status, "notes_failed");
        assert_eq!(store.segments(id).unwrap().len(), 3);
        assert!(store.notes(id).unwrap().is_empty());
        assert!(
            recorded_prompts.lock().unwrap().is_empty(),
            "after-Stop must send 0 prompts when context_window() fails"
        );
        assert!(
            progress_phases.is_empty(),
            "after-Stop must fail before starting a finishing job when context_window() errors, got progress phases: {progress_phases:?}"
        );
        assert_eq!(
            context_window_calls.load(Ordering::SeqCst),
            1,
            "after-Stop must fail on the initial context_window() check instead of falling back to DEFAULT_LOCAL_NOTES_N_CTX"
        );
    }

    #[test]
    fn user_rename_survives_after_stop_and_legacy_notepad_splits_lines() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let pipeline = MeetingPipelineState::new();
        let (id, _, _) = seed_meeting_with_audio(&store, dir.path());

        // Legacy single row at at_ms = 0 with newlines reads back split by line.
        store
            .add_notepad_point(id, 0, "Line one\n\nLine two")
            .unwrap();
        let legacy = read_notepad_points(&store, id).unwrap();
        assert_eq!(legacy.len(), 2);
        assert_eq!(legacy[0].1, "Line one");
        assert_eq!(legacy[1].1, "Line two");

        rename_meeting_title(&store, Some(&pipeline), id, "Custom User Title").unwrap();
        let out = run_after_stop_with_generator(
            &store,
            &pipeline,
            id,
            &AfterStopConfig::default(),
            Ok(FakeGen::ok("Model Suggested Title")),
            |_| {},
        )
        .unwrap();
        match out {
            AfterStopOutcome::Ready { title, .. } => assert_eq!(title, "Custom User Title"),
            other => panic!("expected ready: {other:?}"),
        }
        assert_eq!(store.meeting(id).unwrap().title, "Custom User Title");
    }

    #[test]
    fn after_stop_order_emits_notes_ready_before_speakers_and_deletes_audio_after_speakers() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let pipeline = MeetingPipelineState::new();
        let (id, _, audio_dir) = seed_meeting_with_audio(&store, dir.path());
        store
            .insert_segment(
                id,
                40_000,
                46_000,
                MeetingChannel::Others,
                "Unrelated coffee chat about weekend weather.",
            )
            .unwrap();

        let cfg = AfterStopConfig {
            delete_audio_after_notes: true,
            ..Default::default()
        };
        let events = std::cell::RefCell::new(Vec::<String>::new());
        let out = run_after_stop_with_hooks(
            &store,
            &pipeline,
            id,
            &cfg,
            Ok(FakeGen::ok("Launch Sync")),
            |_| {},
            |_title, _secs| {
                assert!(
                    audio_dir.join("system.wav").exists(),
                    "audio must still exist when notes-ready fires"
                );
                events.borrow_mut().push("notes_ready".to_string());
            },
            || {
                assert!(
                    audio_dir.join("system.wav").exists(),
                    "system.wav must still exist when speaker split runs"
                );
                events.borrow_mut().push("speakers".to_string());
                Ok(0)
            },
        )
        .unwrap();
        assert!(matches!(out, AfterStopOutcome::Ready { .. }));
        assert_eq!(
            events.into_inner(),
            vec!["notes_ready".to_string(), "speakers".to_string()]
        );
        assert!(
            !audio_dir.exists(),
            "audio must be deleted after notes and speaker split complete"
        );
        let snap = build_meeting_notes_snapshot(&store, Some(&pipeline), id).unwrap();
        assert!(
            snap.left_out.iter().any(|l| l.category == "small_talk"),
            "persisted meeting_left_out spans must appear in snapshot"
        );
    }

    struct PromptCapturingGen {
        inner: FakeGen,
        prompts: Arc<Mutex<Vec<String>>>,
    }

    impl NotesGenerator for PromptCapturingGen {
        fn generate(&mut self, prompt: &str) -> Result<String> {
            self.prompts.lock().unwrap().push(prompt.to_string());
            self.inner.generate(prompt)
        }
    }

    #[test]
    fn after_stop_config_carries_stored_template_body_and_omits_when_unset() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let pipeline = MeetingPipelineState::new();
        let settings = settings::get_default_settings();
        let template_body = "## Their needs\n## Decisions\n## Follow-ups\n";
        let tpl_id = store
            .create_template("Customer call", template_body)
            .unwrap();

        let controller = crate::meeting_controller::MeetingController::default();
        controller.open_consent_with_template(Some(tpl_id));
        let (templated_id, _, _) = seed_meeting_with_audio(&store, dir.path());
        crate::meeting_controller::apply_pending_template(&controller, &store, templated_id);

        let cfg_with = config_from_settings(&settings, &store, templated_id);
        assert_eq!(cfg_with.template_body.as_deref(), Some(template_body));

        let prompts_with = Arc::new(Mutex::new(Vec::new()));
        let out_with = run_after_stop_with_generator(
            &store,
            &pipeline,
            templated_id,
            &cfg_with,
            Ok(PromptCapturingGen {
                inner: FakeGen::ok("Customer Sync"),
                prompts: Arc::clone(&prompts_with),
            }),
            |_| {},
        )
        .unwrap();
        assert!(matches!(out_with, AfterStopOutcome::Ready { .. }));
        assert!(
            prompts_with
                .lock()
                .unwrap()
                .iter()
                .any(|p| p.contains("Their needs:") && p.contains("Follow-ups:")),
            "notes prompt for a meeting started with a template must include its headings"
        );

        controller.open_consent();
        let (default_id, _, _) = seed_meeting_with_audio(&store, dir.path());
        crate::meeting_controller::apply_pending_template(&controller, &store, default_id);

        let cfg_without = config_from_settings(&settings, &store, default_id);
        assert_eq!(cfg_without.template_body, None);

        let prompts_without = Arc::new(Mutex::new(Vec::new()));
        let out_without = run_after_stop_with_generator(
            &store,
            &pipeline,
            default_id,
            &cfg_without,
            Ok(PromptCapturingGen {
                inner: FakeGen::ok("Default Sync"),
                prompts: Arc::clone(&prompts_without),
            }),
            |_| {},
        )
        .unwrap();
        assert!(matches!(out_without, AfterStopOutcome::Ready { .. }));
        assert!(
            prompts_without
                .lock()
                .unwrap()
                .iter()
                .all(|p| !p.contains("User template instructions")),
            "notes prompt for a meeting started without a template must stay on default sections"
        );
    }

    #[test]
    fn fallback_title_uses_local_timezone_and_rejects_duration_or_generic_llm_titles() {
        use chrono::FixedOffset;

        // 2026-11-30 20:30:00 UTC is 15:30 EST (-05:00) and Dec 1 02:00 IST (+05:30).
        let ts = 1_796_070_600i64;
        let est = FixedOffset::west_opt(5 * 3600).unwrap();
        let ist = FixedOffset::east_opt(5 * 3600 + 1800).unwrap();
        assert_eq!(
            fallback_meeting_title_in_tz(ts, &est),
            "Meeting · Nov 30 15:30"
        );
        assert_eq!(
            fallback_meeting_title_in_tz(ts, &ist),
            "Meeting · Dec 1 02:00"
        );
        assert_eq!(
            fallback_meeting_title(ts),
            fallback_meeting_title_in_tz(ts, &Local)
        );

        // Duration-only and generic strings must be rejected by sanitize_generated_title.
        for bad in [
            "1 minute",
            "1 min",
            "< 1 min",
            "<1 minute",
            "5 minutes",
            "30 seconds",
            "1 minute meeting",
            "2-minute call",
            "01:25",
            "1h 30m",
            "less than a minute",
            "Meeting",
            "\"Meeting\"",
            "Untitled",
            "Meeting notes",
        ] {
            assert_eq!(
                sanitize_generated_title(bad),
                None,
                "must reject generic/duration title {bad:?}"
            );
        }

        // Real titles (including numbers) must pass cleanly.
        for good in [
            "Q4 2026 Launch Plan",
            "30 Day Roadmap Review",
            "1:1 with Sarah",
            "5-Minute Standup Action Items",
        ] {
            assert_eq!(
                sanitize_generated_title(good).as_deref(),
                Some(good),
                "must accept real title {good:?}"
            );
        }
    }

    #[test]
    fn failed_notes_keeps_window_title_or_applies_local_fallback_and_allows_upgrade_on_retry() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let pipeline = MeetingPipelineState::new();

        // 1. Meeting named from window title keeps its name when notes fail (no model).
        let (window_id, _, _) = seed_meeting_with_audio(&store, dir.path());
        store
            .rename_meeting(window_id, "Teams Sprint Review")
            .unwrap();
        let fail_window = run_after_stop_with_generator::<FakeGen, _>(
            &store,
            &pipeline,
            window_id,
            &AfterStopConfig::default(),
            Err(NotesFailReason::NoModel),
            |_| {},
        )
        .unwrap();
        assert_eq!(
            fail_window,
            AfterStopOutcome::Failed {
                reason: NotesFailReason::NoModel
            }
        );
        assert_eq!(
            store.meeting(window_id).unwrap().title,
            "Teams Sprint Review"
        );

        // 2. Unnamed meeting gets local-time fallback when notes fail, and upgrades on retry
        // when the model produces a real title (rejecting duration-only titles).
        let (default_id, _, _) = seed_meeting_with_audio(&store, dir.path());
        let expected_fallback =
            fallback_meeting_title(store.meeting(default_id).unwrap().started_at);
        let fail_default = run_after_stop_with_generator::<FakeGen, _>(
            &store,
            &pipeline,
            default_id,
            &AfterStopConfig::default(),
            Err(NotesFailReason::NoModel),
            |_| {},
        )
        .unwrap();
        assert_eq!(
            fail_default,
            AfterStopOutcome::Failed {
                reason: NotesFailReason::NoModel
            }
        );
        assert_eq!(store.meeting(default_id).unwrap().title, expected_fallback);

        // Retry with duration-only title -> stays on local-time fallback, never "1 minute".
        let bad_retry = run_after_stop_with_generator(
            &store,
            &pipeline,
            default_id,
            &AfterStopConfig::default(),
            Ok(FakeGen::ok("1 minute")),
            |_| {},
        )
        .unwrap();
        assert!(matches!(
            bad_retry,
            AfterStopOutcome::Ready { ref title, .. } if title == &expected_fallback
        ));
        assert_eq!(store.meeting(default_id).unwrap().title, expected_fallback);

        // Retry with real title -> upgrades the fallback title cleanly.
        let good_retry = run_after_stop_with_generator(
            &store,
            &pipeline,
            default_id,
            &AfterStopConfig::default(),
            Ok(FakeGen::ok("Desktop Launch Checklist")),
            |_| {},
        )
        .unwrap();
        assert!(matches!(
            good_retry,
            AfterStopOutcome::Ready { ref title, .. } if title == "Desktop Launch Checklist"
        ));
        assert_eq!(
            store.meeting(default_id).unwrap().title,
            "Desktop Launch Checklist"
        );
    }

    #[test]
    fn after_stop_multi_piece_merge_error_saves_deterministic_notes_and_marks_notes_ready() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let pipeline = MeetingPipelineState::new();
        let id = store.start_meeting("Meeting", "parakeet").unwrap();
        let body =
            "We reviewed release blockers, rollout timing, and packaging validation. ".repeat(14);
        let mut seg_ids = Vec::new();
        for i in 0..16i64 {
            let sid = store
                .insert_segment(
                    id,
                    i * 20_000,
                    i * 20_000 + 18_000,
                    crate::managers::meetings::MeetingChannel::Me,
                    &body,
                )
                .unwrap();
            seg_ids.push(sid);
        }

        struct MergeErrPipelineGen {
            map_calls: usize,
            merge_failed: bool,
        }
        impl NotesGenerator for MergeErrPipelineGen {
            fn generate(&mut self, prompt: &str) -> Result<String> {
                if prompt.starts_with("Write a short title") {
                    return Ok("Release Blockers Review".to_string());
                }
                if prompt.starts_with("Label this short transcript excerpt") {
                    return Ok("Packaging details | Extra detail left out.".to_string());
                }
                if prompt.starts_with("Merge these partial meeting notes") {
                    self.merge_failed = true;
                    return Err(anyhow!("synthetic merge call failure"));
                }
                self.map_calls += 1;
                let tag = prompt
                    .split("[S")
                    .skip(1)
                    .filter_map(|s| s.split(']').next())
                    .find(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()))
                    .unwrap_or("1");
                Ok(format!(
                    "SUMMARY: Piece {} deterministic item [S{tag}]",
                    self.map_calls
                ))
            }
        }

        let out = run_after_stop_with_generator(
            &store,
            &pipeline,
            id,
            &AfterStopConfig::default(),
            Ok(MergeErrPipelineGen {
                map_calls: 0,
                merge_failed: false,
            }),
            |_| {},
        )
        .unwrap();

        assert!(
            matches!(out, AfterStopOutcome::Ready { ref title, .. } if title == "Release Blockers Review"),
            "after-Stop must reach Ready when merge fails and deterministic merge has notes, got {out:?}"
        );
        let meeting = store.meeting(id).unwrap();
        assert_eq!(meeting.status, "notes_ready");
        let saved = store.notes(id).unwrap();
        assert!(
            saved.len() >= 2,
            "deterministic notes from multiple pieces must be saved, got {saved:?}"
        );
        assert!(saved.iter().any(|n| n.citations.contains(&seg_ids[0])));
        assert!(
            saved
                .iter()
                .flat_map(|n| n.citations.iter().copied())
                .max()
                .unwrap_or(0)
                > seg_ids[0]
        );
    }

    #[test]
    fn rolling_tick_bounds_large_segment_backlog_inside_context_budget() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let pipeline = MeetingPipelineState::new();
        let id = store
            .start_meeting("Rolling Backlog Sync", "parakeet")
            .unwrap();
        // 24 segments spanning 12 minutes (~4,200 est. tokens total > single-piece budget).
        let body = "We reviewed cross-team launch milestones, QA runs, and sign-off readiness. "
            .repeat(14);
        let mut seg_ids = Vec::new();
        for i in 0..24i64 {
            let sid = store
                .insert_segment(
                    id,
                    i * 30_000,
                    i * 30_000 + 25_000,
                    crate::managers::meetings::MeetingChannel::Me,
                    &body,
                )
                .unwrap();
            seg_ids.push(sid);
        }

        let extra_tokens = 300usize;
        let hard_cap = piece_budget(DEFAULT_LOCAL_NOTES_N_CTX, 0);

        struct RollingBudgetGen {
            extra: usize,
            hard_cap: usize,
            prompts: Vec<String>,
        }
        impl NotesGenerator for RollingBudgetGen {
            fn extra_prompt_tokens(&self) -> usize {
                self.extra
            }
            fn generate(&mut self, prompt: &str) -> Result<String> {
                let total_est = estimate_tokens(prompt).saturating_add(self.extra);
                assert!(
                    total_est <= self.hard_cap,
                    "rolling prompt ({total_est} est. tokens incl. wrapper) exceeded budget ({})",
                    self.hard_cap
                );
                self.prompts.push(prompt.to_string());
                let tag = prompt
                    .split("[S")
                    .skip(1)
                    .filter_map(|s| s.split(']').next())
                    .find(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()))
                    .unwrap_or("1");
                Ok(format!(
                    "SUMMARY: Rolling bounded piece {} [S{tag}]",
                    self.prompts.len()
                ))
            }
        }

        let mut gen = RollingBudgetGen {
            extra: extra_tokens,
            hard_cap,
            prompts: Vec::new(),
        };
        let first = rolling_tick_once(&store, &pipeline, id, false, 0, &mut gen)
            .unwrap()
            .expect("first rolling tick must produce notes for the first fitting piece");
        assert_eq!(gen.prompts.len(), 1);
        assert!(!first.lines.is_empty());

        let last_after_first = {
            let jobs = pipeline.lock_jobs();
            jobs.get(&id).map(|j| j.last_segment_id).unwrap_or(0)
        };
        assert!(
            last_after_first > 0 && last_after_first < *seg_ids.last().unwrap(),
            "first rolling tick must advance only through one fitting piece (got last_seg_id={last_after_first}, max={})",
            seg_ids.last().unwrap()
        );

        let second = rolling_tick_once(&store, &pipeline, id, false, 0, &mut gen)
            .unwrap()
            .expect("second rolling tick must process the next bounded piece");
        assert_eq!(gen.prompts.len(), 2);
        assert!(second.lines.len() >= 2);
    }

    #[test]
    fn local_server_notes_falls_back_to_in_app_model_when_server_is_off() {
        use std::sync::atomic::AtomicUsize;

        // Bind then drop an ephemeral loopback listener so the port is guaranteed closed.
        let closed_port = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            l.local_addr().unwrap().port()
        };
        let closed_url = crate::local_server::loopback_v1_base_url(closed_port);
        let server = crate::llm_client::LocalServerNotes::new(
            closed_url,
            "muse-glimmer-1.5-30b-assistant".into(),
        )
        .unwrap();

        struct FakeInApp {
            calls: usize,
        }
        impl NotesGenerator for FakeInApp {
            fn generate(&mut self, _prompt: &str) -> Result<String> {
                self.calls += 1;
                Ok("SUMMARY: Generated by in-app fallback [S1]".to_string())
            }
        }

        let fallback_notices = Arc::new(AtomicUsize::new(0));
        let notice_counter = Arc::clone(&fallback_notices);
        let mut gen = FallbackNotesGenerator::new(
            server,
            Some(FakeInApp { calls: 0 }),
            Some(Box::new(move || {
                notice_counter.fetch_add(1, Ordering::SeqCst);
            })),
        );

        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let (id, _, _) = seed_meeting_with_audio(&store, dir.path());

        let outcome =
            crate::meeting_notes_runner::generate_meeting_notes(&store, id, &mut gen, &mut |_| {})
                .expect("notes must succeed via in-app fallback when local server is off");
        assert!(!outcome.notes.is_empty());
        assert!(outcome.notes[0].text.contains("in-app fallback"));
        assert_eq!(
            fallback_notices.load(Ordering::SeqCst),
            1,
            "fallback notice must fire exactly once"
        );
        // Subsequent call stays on fallback without re-notifying.
        let reply = gen.generate("next").unwrap();
        assert!(reply.contains("in-app fallback"));
        assert_eq!(fallback_notices.load(Ordering::SeqCst), 1);

        // Also falls back cleanly when the local server IS running but returns HTTP 500.
        let err_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let err_url =
            crate::local_server::loopback_v1_base_url(err_listener.local_addr().unwrap().port());
        let srv = std::thread::spawn(move || {
            crate::llm_client::tests::serve_one_status(&err_listener, 500, "model failed")
        });
        let err_server = crate::llm_client::LocalServerNotes::new(
            err_url,
            "muse-glimmer-1.5-30b-assistant".into(),
        )
        .unwrap();
        let err_notices = Arc::new(AtomicUsize::new(0));
        let err_counter = Arc::clone(&err_notices);
        let mut err_gen = FallbackNotesGenerator::new(
            err_server,
            Some(FakeInApp { calls: 0 }),
            Some(Box::new(move || {
                err_counter.fetch_add(1, Ordering::SeqCst);
            })),
        );
        let err_reply = err_gen.generate("next").unwrap();
        let _ = srv.join().unwrap();
        assert!(err_reply.contains("in-app fallback"));
        assert_eq!(err_notices.load(Ordering::SeqCst), 1);
    }
}

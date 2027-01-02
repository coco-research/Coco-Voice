//! Notes runner: turn a stopped meeting's transcript and notepad into saved,
//! cited notes using one-shot generation when the transcript fits or map-merge
//! across pieces when longer.

#![cfg(feature = "meetings")]

use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use log::{debug, warn};

use crate::managers::meetings::{MeetingsStore, StoredNote};
use crate::meeting_notes::{
    build_custom_template_notes_prompt, build_merge_notes_prompt, build_notes_prompt,
    parse_custom_template_reply, parse_notes_reply, NoteKind, PromptSegment,
};
use crate::meeting_notes_merge::merge_pieces;
use crate::meeting_notes_pieces::{
    estimate_tokens, is_one_shot, piece_budget, plan_pieces, SEGMENT_TAG_TOKENS,
};

/// Stored kind of a notepad point the model dropped and the runner preserved.
pub const NOTEPAD_KIND: &str = "notepad";

/// Target context window (tokens) opened for local meeting notes. Dictation
/// clean-up keeps its own 2,048 window; both reuse the same cached GGUF weights.
pub const DEFAULT_LOCAL_NOTES_N_CTX: usize = 4096;

const NOTES_CALL_TIMEOUT: Duration = Duration::from_secs(5 * 60);
// Cold context discovery, reconciliation and title each get one call's slack.
const NOTES_JOB_SLACK: Duration = Duration::from_secs(15 * 60);

fn notes_job_budget(pieces: usize, per_call: Duration) -> Duration {
    per_call
        .saturating_mul(u32::try_from(pieces.max(1)).unwrap_or(u32::MAX))
        .saturating_add(NOTES_JOB_SLACK)
}

#[derive(Debug)]
pub(crate) struct NotesTimedOut;

impl std::fmt::Display for NotesTimedOut {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("notes model deadline reached")
    }
}

impl std::error::Error for NotesTimedOut {}

/// The cancellation token for one model call. Retry always creates fresh tokens.
pub struct NotesCall {
    started: Instant,
    limit: Duration,
    pub(crate) cancel: Arc<AtomicBool>,
}

impl NotesCall {
    pub(crate) fn remaining(&self) -> Duration {
        self.limit.saturating_sub(self.started.elapsed())
    }

    pub(crate) fn run<T>(limit: Duration, work: impl FnOnce(&Self) -> Result<T>) -> Result<T> {
        if limit.is_zero() {
            return Err(NotesTimedOut.into());
        }
        let call = Self {
            started: Instant::now(),
            limit,
            cancel: Arc::new(AtomicBool::new(false)),
        };
        let result = std::thread::scope(|scope| {
            let (done, wait) = mpsc::channel::<()>();
            let deadline = &call;
            let watcher = std::thread::Builder::new().spawn_scoped(scope, move || {
                if wait.recv_timeout(deadline.remaining()) == Err(mpsc::RecvTimeoutError::Timeout) {
                    deadline.cancel.store(true, Ordering::Release);
                }
            })?;
            let result = work(&call);
            drop(done);
            let _ = watcher.join();
            result
        });
        if call.cancel.load(Ordering::Acquire) || call.remaining().is_zero() {
            return Err(NotesTimedOut.into());
        }
        result
    }

    #[cfg(target_os = "macos")]
    async fn wait_for_native<T>(
        &self,
        work: impl std::future::Future<Output = Result<T, crate::local_llm::LocalLlmError>>,
    ) -> Result<T> {
        let remaining = self.remaining();
        if remaining.is_zero() || self.cancel.load(Ordering::Acquire) {
            self.cancel.store(true, Ordering::Release);
            return Err(NotesTimedOut.into());
        }
        match tokio::time::timeout(remaining, work).await {
            Ok(result) => result.map_err(anyhow::Error::new),
            Err(_) => {
                // ponytail: an in-flight native load or decode retains the slot until
                // it returns; a native abort callback could release it sooner.
                self.cancel.store(true, Ordering::Release);
                Err(NotesTimedOut.into())
            }
        }
    }
}

#[cfg(test)]
std::thread_local! {
    pub(crate) static NOTES_STAGE_CAPTURE: std::cell::RefCell<Option<Vec<String>>> =
        const { std::cell::RefCell::new(None) };
}

pub(crate) fn log_notes_stage(meeting_id: i64, stage: &'static str, started: Instant) {
    let elapsed_ms = started.elapsed().as_millis();
    let line = format!("meeting_id={meeting_id} stage={stage} elapsed_ms={elapsed_ms}");
    #[cfg(test)]
    NOTES_STAGE_CAPTURE.with(|capture| {
        if let Some(lines) = capture.borrow_mut().as_mut() {
            lines.push(line.clone());
        }
    });
    log::info!("{line}");
}

pub(crate) struct DeadlineNotes<G> {
    inner: G,
    started: Instant,
    job_budget: Option<Duration>,
    log_context: Option<(i64, Instant)>,
}

impl<G> DeadlineNotes<G> {
    pub(crate) fn new(inner: G) -> Self {
        Self {
            inner,
            started: Instant::now(),
            job_budget: None,
            log_context: None,
        }
    }

    pub(crate) fn for_meeting(mut self, meeting_id: i64, started: Instant) -> Self {
        self.log_context = Some((meeting_id, started));
        self
    }

    fn remaining(&self, per_call: Duration) -> Duration {
        self.job_budget.map_or(per_call, |budget| {
            per_call.min(budget.saturating_sub(self.started.elapsed()))
        })
    }
}

impl<G: NotesGenerator> DeadlineNotes<G> {
    fn model_call<T>(
        &mut self,
        start_stage: &'static str,
        end_stage: &'static str,
        run: impl FnOnce(&mut G, &NotesCall) -> Result<T>,
    ) -> Result<T> {
        if let Some((id, started)) = self.log_context {
            log_notes_stage(id, start_stage, started);
        }
        let remaining = self.remaining(self.inner.call_timeout());
        let result = NotesCall::run(remaining, |call| run(&mut self.inner, call));
        if let Some((id, started)) = self.log_context {
            log_notes_stage(id, end_stage, started);
            if let Err(error) = &result {
                let kind = if error.is::<NotesTimedOut>() {
                    "model_call_timed_out"
                } else {
                    "model_call_failed"
                };
                log_notes_stage(id, kind, started);
            }
        }
        result
    }
}

impl<G: NotesGenerator> NotesGenerator for DeadlineNotes<G> {
    fn context_window(&mut self) -> Result<usize> {
        self.model_call("model_context_start", "model_context_end", |inner, call| {
            inner.context_window_with_deadline(call)
        })
    }

    fn generate(&mut self, prompt: &str) -> Result<String> {
        self.model_call("model_call_start", "model_call_end", |inner, call| {
            inner.generate_with_deadline(prompt, call)
        })
    }

    fn set_job_piece_count(&mut self, pieces: usize) {
        self.job_budget = Some(notes_job_budget(pieces, self.inner.call_timeout()));
    }

    fn extra_prompt_tokens(&self) -> usize {
        self.inner.extra_prompt_tokens()
    }
}

/// One model call on a full notes prompt.
pub trait NotesGenerator {
    fn generate(&mut self, prompt: &str) -> Result<String>;

    fn call_timeout(&self) -> Duration {
        NOTES_CALL_TIMEOUT
    }

    fn generate_with_deadline(&mut self, prompt: &str, _call: &NotesCall) -> Result<String> {
        self.generate(prompt)
    }

    fn context_window_with_deadline(&mut self, _call: &NotesCall) -> Result<usize> {
        self.context_window()
    }

    fn set_job_piece_count(&mut self, _pieces: usize) {}

    /// Effective context window (tokens) of this generator.
    ///
    /// Local llama.cpp generators override this to read back `ctx.n_ctx()` from
    /// the loaded context so piece planning and prompt enforcement share one
    /// source of truth.
    fn context_window(&mut self) -> Result<usize> {
        Ok(DEFAULT_LOCAL_NOTES_N_CTX)
    }

    /// Optional extra prompt tokens appended by wrapper generators (for example
    /// custom meeting words or template instructions) so piece planning leaves
    /// room inside `context_window()`.
    fn extra_prompt_tokens(&self) -> usize {
        0
    }
}

/// Sent after each model call.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NotesProgress {
    pub calls_done: usize,
    pub calls_total: usize,
    pub elapsed_secs: u64,
}

impl NotesProgress {
    pub fn label(&self) -> String {
        format!("Finishing notes: {} s", self.elapsed_secs)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct NotesOutcome {
    pub notes: Vec<StoredNote>,
    pub oversized_segments: Vec<i64>,
    pub calls_total: usize,
}

/// Write and save the notes of `meeting_id`.
///
/// A generator error, or no segment the model can read (none yet, or all
/// oversized), returns `Err` before anything is saved so earlier notes and the
/// transcript stay intact.
pub fn generate_meeting_notes<G: NotesGenerator>(
    store: &MeetingsStore,
    meeting_id: i64,
    generator: &mut G,
    on_progress: &mut dyn FnMut(NotesProgress),
) -> Result<NotesOutcome> {
    generate_meeting_notes_with_headings(store, meeting_id, &[], generator, on_progress)
}

/// Write and save the notes of `meeting_id`, optionally using custom template
/// headings (`custom_headings`) as prompt line prefixes and parsed note kinds.
pub fn generate_meeting_notes_with_headings<G: NotesGenerator>(
    store: &MeetingsStore,
    meeting_id: i64,
    custom_headings: &[String],
    generator: &mut G,
    on_progress: &mut dyn FnMut(NotesProgress),
) -> Result<NotesOutcome> {
    let started = Instant::now();
    let mut raw_segments = store.segments(meeting_id)?;
    raw_segments.sort_by_key(|s| (s.start_ms, s.id));
    let segments: Vec<PromptSegment> = raw_segments
        .into_iter()
        .map(|s| PromptSegment {
            id: s.id,
            channel: s.channel,
            text: s.text,
        })
        .collect();
    let notepad: Vec<String> = store
        .notepad(meeting_id)?
        .into_iter()
        .map(|(_, text)| text)
        .collect();

    let n_ctx = generator
        .context_window()
        .with_context(|| format!("meeting {meeting_id}: failed to inspect notes model context"))?;

    let build_piece_prompt = |piece: &[PromptSegment], np: &[String]| -> String {
        if custom_headings.is_empty() {
            build_notes_prompt(piece, np)
        } else {
            build_custom_template_notes_prompt(piece, np, custom_headings)
        }
    };

    let extra_tokens = generator.extra_prompt_tokens();
    let prompt_tokens = estimate_tokens(&build_piece_prompt(&[], &[])).saturating_add(extra_tokens);
    let notepad_tokens = estimate_tokens(&build_piece_prompt(&[], &notepad))
        .saturating_sub(estimate_tokens(&build_piece_prompt(&[], &[])));
    let segment_tokens: Vec<usize> = segments.iter().map(|s| estimate_tokens(&s.text)).collect();
    let budget = piece_budget(n_ctx, prompt_tokens).saturating_sub(notepad_tokens);
    let cost = |r: &Range<usize>| -> usize {
        segment_tokens[r.clone()]
            .iter()
            .fold(0, |acc, n| acc.saturating_add(n + SEGMENT_TAG_TOKENS))
    };

    let planned = plan_pieces(&segment_tokens, notepad_tokens, prompt_tokens, n_ctx);

    let (pieces, oversized): (Vec<_>, Vec<_>) =
        planned.into_iter().partition(|r| cost(r) <= budget);
    let oversized_segments: Vec<i64> = oversized
        .into_iter()
        .flatten()
        .map(|i| segments[i].id)
        .collect();
    if pieces.is_empty() {
        return Err(anyhow!(
            "meeting {meeting_id}: no transcript the notes model can read (too long: {oversized_segments:?}); earlier notes kept"
        ));
    }
    if !oversized_segments.is_empty() {
        warn!(
            "meeting {meeting_id}: segments {oversized_segments:?} are too long for the notes model and were left out"
        );
    }
    generator.set_job_piece_count(pieces.len());
    let needs_merge_call = pieces.len() > 1;
    let calls_total = if needs_merge_call {
        pieces.len() + 1
    } else {
        pieces.len()
    };
    debug!(
        "meeting {meeting_id}: notes in {} call(s) (n_ctx={n_ctx}), one-shot: {}",
        calls_total,
        is_one_shot(&pieces)
    );

    type MappedNoteLine = ((String, Option<String>), String, Vec<i64>);
    type MergeDraftLine = (String, Option<String>, String, Vec<i64>);

    let parse_piece = |reply: &str, segs: &[PromptSegment]| -> Vec<MappedNoteLine> {
        if custom_headings.is_empty() {
            parse_notes_reply(reply, segs)
                .into_iter()
                .map(|l| {
                    (
                        (kind_name(l.kind).to_string(), l.owner),
                        l.text,
                        l.citations,
                    )
                })
                .collect()
        } else {
            parse_custom_template_reply(reply, segs, custom_headings)
                .into_iter()
                .map(|l| ((l.kind, l.owner), l.text, l.citations))
                .collect()
        }
    };

    let mut mapped = Vec::with_capacity(pieces.len());
    for (done, range) in pieces.iter().enumerate() {
        let piece = &segments[range.clone()];
        let reply = generator
            .generate(&build_piece_prompt(piece, &notepad))
            .with_context(|| format!("meeting {meeting_id}: notes model failed, nothing saved"))?;
        mapped.push(parse_piece(&reply, piece));
        on_progress(NotesProgress {
            calls_done: done + 1,
            calls_total,
            elapsed_secs: started.elapsed().as_secs(),
        });
    }

    let merged_deterministic = merge_pieces(mapped);
    let mut calls_made = pieces.len();
    let final_lines = if needs_merge_call && !merged_deterministic.is_empty() {
        let draft_for_merge: Vec<MergeDraftLine> = merged_deterministic
            .iter()
            .map(|((kind, owner), text, citations)| {
                (kind.clone(), owner.clone(), text.clone(), citations.clone())
            })
            .collect();
        let merge_prompt = build_merge_notes_prompt(&draft_for_merge, &notepad, custom_headings);
        let merge_budget = piece_budget(n_ctx, extra_tokens);
        if estimate_tokens(&merge_prompt) <= merge_budget {
            calls_made += 1;
            match generator.generate(&merge_prompt) {
                Ok(merge_reply) => {
                    on_progress(NotesProgress {
                        calls_done: calls_total,
                        calls_total,
                        elapsed_secs: started.elapsed().as_secs(),
                    });
                    let reconciled = parse_piece(&merge_reply, &segments);
                    if reconciled.is_empty() {
                        merged_deterministic
                    } else {
                        merge_pieces(vec![reconciled])
                    }
                }
                Err(err) if err.is::<NotesTimedOut>() => return Err(err),
                Err(_) => {
                    warn!("meeting {meeting_id}: merge reconciliation failed; keeping deterministic merged piece notes");
                    on_progress(NotesProgress {
                        calls_done: calls_total,
                        calls_total,
                        elapsed_secs: started.elapsed().as_secs(),
                    });
                    merged_deterministic
                }
            }
        } else {
            debug!(
                "meeting {meeting_id}: merge prompt ({} est. tokens) exceeds budget ({merge_budget}); keeping deterministic merged piece notes",
                estimate_tokens(&merge_prompt)
            );
            on_progress(NotesProgress {
                calls_done: calls_total,
                calls_total,
                elapsed_secs: started.elapsed().as_secs(),
            });
            merged_deterministic
        }
    } else {
        merged_deterministic
    };

    let mut notes: Vec<StoredNote> = final_lines
        .into_iter()
        .map(|((kind, owner), text, citations)| StoredNote {
            kind,
            text,
            owner,
            citations,
        })
        .collect();

    for point in &notepad {
        let needle = normalise(point);
        if !needle.is_empty() && !notes.iter().any(|n| normalise(&n.text).contains(&needle)) {
            notes.push(StoredNote {
                kind: NOTEPAD_KIND.to_string(),
                text: point.clone(),
                owner: None,
                citations: Vec::new(),
            });
        }
    }

    store.save_notes(meeting_id, &notes)?;
    Ok(NotesOutcome {
        notes,
        oversized_segments,
        calls_total: calls_made,
    })
}

fn kind_name(kind: NoteKind) -> &'static str {
    match kind {
        NoteKind::Summary => "summary",
        NoteKind::Decision => "decision",
        NoteKind::Action => "action",
        NoteKind::Question => "question",
    }
}

fn normalise(text: &str) -> String {
    text.to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(target_os = "macos")]
#[doc(hidden)]
pub use crate::local_llm::{release_model as release_local_llm_model, LocalLlmError};

/// The on-device model adapter for meeting notes generation.
#[cfg(target_os = "macos")]
#[allow(dead_code)]
pub struct LocalLlmNotes {
    pub model_path: std::path::PathBuf,
    cached_n_ctx: Option<usize>,
}

#[cfg(target_os = "macos")]
impl LocalLlmNotes {
    #[allow(dead_code)]
    pub fn new(model_path: std::path::PathBuf) -> Self {
        Self {
            model_path,
            cached_n_ctx: None,
        }
    }
}

#[cfg(target_os = "macos")]
impl NotesGenerator for LocalLlmNotes {
    fn context_window(&mut self) -> Result<usize> {
        NotesCall::run(NOTES_CALL_TIMEOUT, |call| {
            self.context_window_with_deadline(call)
        })
    }

    fn generate(&mut self, prompt: &str) -> Result<String> {
        NotesCall::run(NOTES_CALL_TIMEOUT, |call| {
            self.generate_with_deadline(prompt, call)
        })
    }

    fn context_window_with_deadline(&mut self, call: &NotesCall) -> Result<usize> {
        if let Some(n_ctx) = self.cached_n_ctx {
            return Ok(n_ctx);
        }
        let path = self.model_path.clone();
        let cancel = Arc::clone(&call.cancel);
        let actual = tauri::async_runtime::block_on(call.wait_for_native(async move {
            tokio::task::spawn_blocking(move || {
                crate::local_llm::effective_context_size(
                    &path,
                    DEFAULT_LOCAL_NOTES_N_CTX as u32,
                    &cancel,
                )
            })
            .await
            .map_err(|_| {
                crate::local_llm::LocalLlmError::Other("notes context task failed".into())
            })?
        }))?;
        self.cached_n_ctx = Some(actual);
        Ok(actual)
    }

    fn generate_with_deadline(&mut self, prompt: &str, call: &NotesCall) -> Result<String> {
        use crate::meeting_notes_pieces::NOTES_MAX_TOKENS;
        let requested_n_ctx = self.cached_n_ctx.unwrap_or(DEFAULT_LOCAL_NOTES_N_CTX) as u32;
        let generation = crate::local_llm::generate_text_with_ctx(
            &self.model_path,
            "You write meeting notes.",
            prompt,
            NOTES_MAX_TOKENS as i32,
            requested_n_ctx,
            None,
            Some(Arc::clone(&call.cancel)),
        );
        tauri::async_runtime::block_on(call.wait_for_native(generation))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn job_deadline_scales_with_planned_pieces() {
        for (pieces, minutes) in [(1, 20), (10, 65), (60, 315)] {
            assert_eq!(
                notes_job_budget(pieces, NOTES_CALL_TIMEOUT),
                Duration::from_secs(minutes * 60)
            );
        }
    }

    #[test]
    fn expired_job_budget_skips_the_next_model_call() {
        let mut generator = DeadlineNotes::new(());
        // A budget already used up. Backdating `started` instead would panic on a
        // machine that has been up for less time than the offset.
        generator.job_budget = Some(Duration::ZERO);
        let result: Result<()> = NotesCall::run(generator.remaining(NOTES_CALL_TIMEOUT), |_| {
            panic!("must not start a call after the overall deadline");
        });
        assert!(result.unwrap_err().is::<NotesTimedOut>());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn native_errors_stay_typed_through_the_deadline_wait() {
        use crate::local_llm::LocalLlmError;
        let call = NotesCall {
            started: Instant::now(),
            limit: Duration::from_secs(60),
            cancel: Arc::new(AtomicBool::new(false)),
        };
        let err = tauri::async_runtime::block_on(
            call.wait_for_native(async { Err::<(), _>(LocalLlmError::StoppedEarly) }),
        )
        .unwrap_err();
        assert_eq!(
            err.downcast_ref::<LocalLlmError>(),
            Some(&LocalLlmError::StoppedEarly)
        );
    }

    struct ReplyGen(Result<String, &'static str>);

    impl NotesGenerator for ReplyGen {
        fn generate(&mut self, _prompt: &str) -> Result<String> {
            match &self.0 {
                Ok(reply) => Ok(reply.clone()),
                Err(msg) => Err(anyhow!("{}", msg)),
            }
        }
    }

    #[test]
    fn preserves_dropped_notepad_points_and_keeps_prior_notes_on_error() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let id = store.start_meeting("Sync", "turbo").unwrap();
        let s1 = store
            .insert_segment(
                id,
                0,
                1_000,
                crate::managers::meetings::MeetingChannel::Me,
                "We decided to ship Friday",
            )
            .unwrap();
        store
            .add_notepad_point(id, 500, "Follow up on metrics")
            .unwrap();

        let out = generate_meeting_notes(
            &store,
            id,
            &mut ReplyGen(Ok(format!("DECISION: Ship Friday [S{s1}]"))),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(out.calls_total, 1);
        assert_eq!(out.notes.len(), 2);
        assert!(out
            .notes
            .iter()
            .any(|n| n.kind == NOTEPAD_KIND && n.text == "Follow up on metrics"));

        assert!(
            generate_meeting_notes(&store, id, &mut ReplyGen(Err("failed")), &mut |_| {}).is_err()
        );
        assert_eq!(store.notes(id).unwrap().len(), 2);
    }

    #[test]
    fn notes_context_budget_matches_local_llm_context() {
        assert_eq!(DEFAULT_LOCAL_NOTES_N_CTX, 4096);

        struct RecordingBoundedGen {
            n_ctx: usize,
            prompts: Vec<String>,
        }
        impl NotesGenerator for RecordingBoundedGen {
            fn context_window(&mut self) -> Result<usize> {
                Ok(self.n_ctx)
            }
            fn generate(&mut self, prompt: &str) -> Result<String> {
                let est = estimate_tokens(prompt);
                let limit = self.n_ctx - crate::meeting_notes_pieces::NOTES_MAX_TOKENS;
                if est > limit {
                    return Err(anyhow!("prompt {est} exceeds context limit {limit}"));
                }
                self.prompts.push(prompt.to_string());
                Ok("DECISION: Launch September 1 free [S1]".to_string())
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();

        // 1. A short meeting fits in one shot at 4,096 and runs one call.
        let short_id = store.start_meeting("Short Sync", "turbo").unwrap();
        store
            .insert_segment(
                short_id,
                0,
                5_000,
                crate::managers::meetings::MeetingChannel::Me,
                "We decided to launch September 1 free.",
            )
            .unwrap();
        let mut ok_gen = RecordingBoundedGen {
            n_ctx: DEFAULT_LOCAL_NOTES_N_CTX,
            prompts: Vec::new(),
        };
        let out = generate_meeting_notes(&store, short_id, &mut ok_gen, &mut |_| {}).unwrap();
        assert_eq!(out.calls_total, 1);
        assert_eq!(ok_gen.prompts.len(), 1);
        assert_eq!(out.notes.len(), 1);

        // 2. A multi-piece meeting (> 4,096 one-shot budget) succeeds via map-merge:
        //    every piece prompt AND the merge prompt stay strictly within `n_ctx`,
        //    and citations from early and late segments are preserved.
        let long_id = store.start_meeting("Long Sync", "turbo").unwrap();
        let body =
            "We reviewed the migration schedule and deployment checklist in detail. ".repeat(14);
        let mut long_seg_ids = Vec::new();
        for i in 0..16 {
            let sid = store
                .insert_segment(
                    long_id,
                    i * 10_000,
                    i * 10_000 + 8_000,
                    crate::managers::meetings::MeetingChannel::Me,
                    &body,
                )
                .unwrap();
            long_seg_ids.push(sid);
        }

        struct PieceAwareBoundedGen {
            n_ctx: usize,
            prompts: Vec<String>,
        }
        impl NotesGenerator for PieceAwareBoundedGen {
            fn context_window(&mut self) -> Result<usize> {
                Ok(self.n_ctx)
            }
            fn generate(&mut self, prompt: &str) -> Result<String> {
                let est = estimate_tokens(prompt);
                let limit = self.n_ctx - crate::meeting_notes_pieces::NOTES_MAX_TOKENS;
                if est > limit {
                    return Err(anyhow!("prompt {est} exceeds context limit {limit}"));
                }
                self.prompts.push(prompt.to_string());
                if prompt.starts_with("Merge these partial meeting notes") {
                    let mut out = Vec::new();
                    for line in prompt.lines() {
                        if let Some(rest) = line.strip_prefix("- ") {
                            out.push(rest.to_string());
                        }
                    }
                    return Ok(out.join("\n"));
                }
                let first_tag = prompt
                    .split("[S")
                    .skip(1)
                    .filter_map(|s| s.split(']').next())
                    .find(|tag| !tag.is_empty() && tag.bytes().all(|b| b.is_ascii_digit()))
                    .unwrap_or("1");
                Ok(format!(
                    "SUMMARY: Covered migration milestones in segment {first_tag} [S{first_tag}]"
                ))
            }
        }

        let mut multi_gen = PieceAwareBoundedGen {
            n_ctx: DEFAULT_LOCAL_NOTES_N_CTX,
            prompts: Vec::new(),
        };
        let mut progress_steps = Vec::new();
        let long_out = generate_meeting_notes(&store, long_id, &mut multi_gen, &mut |p| {
            progress_steps.push((p.calls_done, p.calls_total));
        })
        .expect("multi-piece meeting must succeed via map-merge");

        assert!(
            multi_gen.prompts.len() >= 3,
            "expected >= 2 piece map calls + 1 merge call, got {}",
            multi_gen.prompts.len()
        );
        assert_eq!(long_out.calls_total, multi_gen.prompts.len());
        assert_eq!(
            progress_steps.last().map(|(done, total)| (*done, *total)),
            Some((multi_gen.prompts.len(), multi_gen.prompts.len()))
        );
        assert!(
            long_out.notes.len() >= 2,
            "expected notes from multiple pieces, got {:?}",
            long_out.notes
        );
        assert_eq!(store.segments(long_id).unwrap().len(), 16);
        assert_eq!(store.notes(long_id).unwrap().len(), long_out.notes.len());
        let cited_first = long_seg_ids[0];
        let cited_last_piece = long_out
            .notes
            .iter()
            .flat_map(|n| n.citations.iter().copied())
            .max()
            .unwrap_or(0);
        assert!(
            long_out
                .notes
                .iter()
                .any(|n| n.citations.contains(&cited_first)),
            "first piece citation [S{cited_first}] must be preserved"
        );
        assert!(
            cited_last_piece > cited_first,
            "later piece citations must be preserved (got max S{cited_last_piece})"
        );
    }

    #[test]
    fn multi_piece_notes_skips_over_budget_merge_and_keeps_deterministic_merge() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let id = store.start_meeting("Huge Board Sync", "turbo").unwrap();
        let body =
            "We covered detailed quarterly engineering targets and deliverables. ".repeat(14);
        for i in 0..16 {
            store
                .insert_segment(
                    id,
                    i * 10_000,
                    i * 10_000 + 8_000,
                    crate::managers::meetings::MeetingChannel::Me,
                    &body,
                )
                .unwrap();
        }

        // Emit verbose piece notes whose combined merge prompt exceeds piece_budget(4096, 0).
        struct VerbosePieceGen {
            merge_called: bool,
            map_calls: usize,
        }
        impl NotesGenerator for VerbosePieceGen {
            fn generate(&mut self, prompt: &str) -> Result<String> {
                if prompt.starts_with("Merge these partial meeting notes") {
                    self.merge_called = true;
                    return Err(anyhow!("merge prompt should have been skipped"));
                }
                self.map_calls += 1;
                let tag = prompt
                    .split("[S")
                    .skip(1)
                    .filter_map(|s| s.split(']').next())
                    .find(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()))
                    .unwrap_or("1");
                let filler = "detailed milestone summary note item ".repeat(35);
                let mut lines = Vec::new();
                for k in 0..12 {
                    lines.push(format!(
                        "SUMMARY: Piece {} point {k} {filler} [S{tag}]",
                        self.map_calls
                    ));
                }
                Ok(lines.join("\n"))
            }
        }

        let mut gen = VerbosePieceGen {
            merge_called: false,
            map_calls: 0,
        };
        let out = generate_meeting_notes(&store, id, &mut gen, &mut |_| {})
            .expect("over-budget merge prompt must fall back to deterministic merge");
        assert!(
            !gen.merge_called,
            "over-budget merge prompt must not be sent"
        );
        assert!(gen.map_calls >= 2);
        assert_eq!(out.calls_total, gen.map_calls);
        assert!(out.notes.len() >= 24);
        assert_eq!(store.notes(id).unwrap().len(), out.notes.len());
    }

    #[test]
    fn planning_counts_wrapper_extra_prompt_tokens_so_every_piece_stays_in_n_ctx() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let id = store.start_meeting("Wrapper Budget Sync", "turbo").unwrap();
        // ~2,000 est. tokens of segments: fits in 1 piece if extra_prompt_tokens were ignored
        // (piece_budget(4096, ~100) ~ 2,970), but MUST split into >= 2 pieces once a ~1,300-token
        // wrapper suffix (long custom words + template instructions) is counted.
        let body =
            "We reviewed release milestones, rollout owners, and verification tasks. ".repeat(11);
        for i in 0..10 {
            store
                .insert_segment(
                    id,
                    i * 15_000,
                    i * 15_000 + 12_000,
                    crate::managers::meetings::MeetingChannel::Me,
                    &body,
                )
                .unwrap();
        }

        let wrapper_suffix = format!(
            "\nPreferred spelling of meeting terms and names: {}\n\
             User template instructions:\n{}\n",
            (0..80)
                .map(|i| format!("ComponentTerm{i}"))
                .collect::<Vec<_>>()
                .join(", "),
            "Keep every milestone concise and cite exact transcript lines. ".repeat(60),
        );
        let extra = estimate_tokens(&wrapper_suffix);
        assert!(
            extra >= 1_000,
            "wrapper suffix should be >= 1,000 est. tokens, got {extra}"
        );

        struct WrappedBudgetGen {
            suffix: String,
            extra: usize,
            map_calls: usize,
            max_full_prompt_tokens: usize,
        }
        impl NotesGenerator for WrappedBudgetGen {
            fn extra_prompt_tokens(&self) -> usize {
                self.extra
            }
            fn generate(&mut self, prompt: &str) -> Result<String> {
                let full_prompt = format!("{prompt}{}", self.suffix);
                let full_tokens = estimate_tokens(&full_prompt);
                self.max_full_prompt_tokens = self.max_full_prompt_tokens.max(full_tokens);
                let hard_cap = piece_budget(DEFAULT_LOCAL_NOTES_N_CTX, 0);
                assert!(
                    full_tokens <= hard_cap,
                    "wrapped prompt ({full_tokens} est. tokens) exceeded budget ({hard_cap})"
                );
                if prompt.starts_with("Merge these partial meeting notes") {
                    return Ok(prompt
                        .lines()
                        .filter(|l| l.starts_with("SUMMARY:"))
                        .collect::<Vec<_>>()
                        .join("\n"));
                }
                self.map_calls += 1;
                let tag = prompt
                    .split("[S")
                    .skip(1)
                    .filter_map(|s| s.split(']').next())
                    .find(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()))
                    .unwrap_or("1");
                Ok(format!(
                    "SUMMARY: Piece {} summary [S{tag}]",
                    self.map_calls
                ))
            }
        }

        let mut gen = WrappedBudgetGen {
            suffix: wrapper_suffix,
            extra,
            map_calls: 0,
            max_full_prompt_tokens: 0,
        };
        let out = generate_meeting_notes(&store, id, &mut gen, &mut |_| {})
            .expect("wrapper-aware planning must keep every piece inside n_ctx");
        assert!(
            gen.map_calls >= 2,
            "expected >= 2 pieces once wrapper tokens are counted, got {}",
            gen.map_calls
        );
        assert!(out.notes.len() >= 2);
    }

    #[test]
    fn merge_budget_counts_wrapper_extra_prompt_tokens() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let id = store
            .start_meeting("Merge Wrapper Budget", "turbo")
            .unwrap();
        let body =
            "We walked through deployment checkpoints and ownership commitments. ".repeat(14);
        for i in 0..16 {
            store
                .insert_segment(
                    id,
                    i * 10_000,
                    i * 10_000 + 8_000,
                    crate::managers::meetings::MeetingChannel::Me,
                    &body,
                )
                .unwrap();
        }

        // Produce ~2,200 est. tokens of merged draft notes: fits inside piece_budget(4096, 0)=3072,
        // but exceeds piece_budget(4096, 1100)=1972 once wrapper extra_prompt_tokens is counted.
        struct MidVerboseWrappedGen {
            merge_called: bool,
            map_calls: usize,
        }
        impl NotesGenerator for MidVerboseWrappedGen {
            fn extra_prompt_tokens(&self) -> usize {
                1_100
            }
            fn generate(&mut self, prompt: &str) -> Result<String> {
                if prompt.starts_with("Merge these partial meeting notes") {
                    self.merge_called = true;
                    return Err(anyhow!(
                        "merge prompt should have been skipped after counting wrapper tokens"
                    ));
                }
                self.map_calls += 1;
                let tag = prompt
                    .split("[S")
                    .skip(1)
                    .filter_map(|s| s.split(']').next())
                    .find(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()))
                    .unwrap_or("1");
                let filler = "quarterly engineering milestone detail ".repeat(12);
                let mut lines = Vec::new();
                for k in 0..6 {
                    lines.push(format!(
                        "SUMMARY: Piece {} note {k} {filler} [S{tag}]",
                        self.map_calls
                    ));
                }
                Ok(lines.join("\n"))
            }
        }

        let mut gen = MidVerboseWrappedGen {
            merge_called: false,
            map_calls: 0,
        };
        let out = generate_meeting_notes(&store, id, &mut gen, &mut |_| {})
            .expect("wrapper-aware merge budget must skip over-budget merge cleanly");
        assert!(
            !gen.merge_called,
            "merge call must be skipped when merge_prompt + extra_prompt_tokens exceeds budget"
        );
        assert!(gen.map_calls >= 2);
        assert_eq!(out.calls_total, gen.map_calls);
        assert!(out.notes.len() >= 12);
    }

    #[test]
    fn multi_piece_notes_keeps_deterministic_merge_when_merge_call_errors() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let id = store.start_meeting("Merge Fallback Sync", "turbo").unwrap();
        let body =
            "We reviewed release timing, launch checklists, and team commitments. ".repeat(14);
        let mut seg_ids = Vec::new();
        for i in 0..16 {
            let sid = store
                .insert_segment(
                    id,
                    i * 10_000,
                    i * 10_000 + 8_000,
                    crate::managers::meetings::MeetingChannel::Me,
                    &body,
                )
                .unwrap();
            seg_ids.push(sid);
        }

        struct MergeErrGen {
            map_calls: usize,
            merge_attempted: bool,
        }
        impl NotesGenerator for MergeErrGen {
            fn generate(&mut self, prompt: &str) -> Result<String> {
                if prompt.starts_with("Merge these partial meeting notes") {
                    self.merge_attempted = true;
                    return Err(anyhow!("synthetic merge reconciliation error"));
                }
                self.map_calls += 1;
                let tag = prompt
                    .split("[S")
                    .skip(1)
                    .filter_map(|s| s.split(']').next())
                    .find(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()))
                    .unwrap_or("1");
                Ok(format!(
                    "SUMMARY: Piece {} kept point [S{tag}]",
                    self.map_calls
                ))
            }
        }

        let mut gen = MergeErrGen {
            map_calls: 0,
            merge_attempted: false,
        };
        let mut progress = Vec::new();
        let out = generate_meeting_notes(&store, id, &mut gen, &mut |p| {
            progress.push((p.calls_done, p.calls_total));
        })
        .expect("merge error must fall back to deterministic merged piece notes");

        assert!(gen.merge_attempted, "expected optional merge call attempt");
        assert!(gen.map_calls >= 2);
        assert_eq!(out.notes.len(), gen.map_calls);
        assert_eq!(store.notes(id).unwrap().len(), gen.map_calls);
        assert!(out.notes.iter().any(|n| n.citations.contains(&seg_ids[0])));
        assert_eq!(
            progress.last().copied(),
            Some((gen.map_calls + 1, gen.map_calls + 1))
        );
    }
}

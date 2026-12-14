#![cfg_attr(not(test), allow(dead_code))]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::Instant;

use tauri::{AppHandle, Emitter, Manager};

use crate::audio_toolkit::audio::AppendWav;
use crate::managers::meeting_bleed::{AudioBleedGate, BleedDecision, TranscriptBleedFilter};
use crate::managers::meeting_chunker::{ChannelChunker, FinishedChunk};
use crate::managers::meetings::{MeetingChannel, MeetingsStore};
use crate::managers::transcription::TranscriptionManager;
use crate::meeting_controller::{
    MeetingSegmentRef, MeetingSegmentView, MeetingSegmentsRemovedView, MeetingWarning,
    SEGMENTS_REMOVED_EVENT, SEGMENT_EVENT,
};

static PENDING_CHUNKS: AtomicUsize = AtomicUsize::new(0);

/// Number of transcribed-audio chunks currently waiting in the meeting feed queue.
pub(crate) fn pending_chunk_count() -> usize {
    PENDING_CHUNKS.load(Ordering::Relaxed)
}

struct PendingGuard;

impl PendingGuard {
    fn acquire() -> Self {
        PENDING_CHUNKS.fetch_add(1, Ordering::Relaxed);
        Self
    }
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        let _ = PENDING_CHUNKS.fetch_update(Ordering::Relaxed, Ordering::Relaxed, |cur| {
            Some(cur.saturating_sub(1))
        });
    }
}

pub(crate) type TranscribeFn = Arc<dyn Fn(Vec<f32>) -> Result<String, String> + Send + Sync>;

#[cfg(test)]
type RemovedObserverFn = Arc<dyn Fn(MeetingSegmentsRemovedView) + Send + Sync>;

#[cfg(test)]
type TimingObserverFn = Arc<dyn Fn(String) + Send + Sync>;

fn poison<T>(err: std::sync::PoisonError<T>) -> T {
    err.into_inner()
}

fn to_i16(samples: &[f32]) -> Vec<i16> {
    samples
        .iter()
        .map(|sample| (sample.clamp(-1.0, 1.0) * i16::MAX as f32) as i16)
        .collect()
}

pub(crate) struct Job {
    channel: MeetingChannel,
    start_ms: i64,
    end_ms: i64,
    samples: Vec<f32>,
    overlap_ms: i64,
    enqueued_at: Instant,
    _pending: PendingGuard,
}

pub(crate) struct Feed {
    pub(crate) system_wav: Mutex<AppendWav>,
    pub(crate) me_wav: Mutex<Option<AppendWav>>,
    pub(crate) me: Mutex<ChannelChunker>,
    pub(crate) others: Mutex<ChannelChunker>,
    pub(crate) bleed_gate: Mutex<AudioBleedGate>,
    pub(crate) tx: Mutex<Option<Sender<Job>>>,
    pub(crate) write_failed: AtomicBool,
    pub(crate) heard: AtomicBool,
    pub(crate) pause_gate: RwLock<bool>,
    pub(crate) warnings: Mutex<Vec<MeetingWarning>>,
    pub(crate) mic_name: Mutex<Option<String>>,
}

impl Feed {
    pub(crate) fn set_paused(&self, paused: bool) {
        *self.pause_gate.write().unwrap_or_else(poison) = paused;
    }

    #[cfg(test)]
    pub(crate) fn is_paused(&self) -> bool {
        *self.pause_gate.read().unwrap_or_else(poison)
    }

    pub(crate) fn push_me(&self, samples: &[f32]) {
        let paused = self.pause_gate.read().unwrap_or_else(poison);
        if *paused {
            return;
        }
        if !write_optional(&self.me_wav, &self.write_failed, samples) {
            return;
        }
        // Raw mic.wav stays untouched; only the chunker/ASR copy passes through the bleed gate.
        let cleaned = self
            .bleed_gate
            .lock()
            .unwrap_or_else(poison)
            .filter_me(samples);
        self.push_chunker(&self.me, &cleaned);
    }

    pub(crate) fn push_me_chunker(&self, samples: &[f32]) {
        let paused = self.pause_gate.read().unwrap_or_else(poison);
        if *paused {
            return;
        }
        let cleaned = self
            .bleed_gate
            .lock()
            .unwrap_or_else(poison)
            .filter_me(samples);
        self.push_chunker(&self.me, &cleaned);
    }

    pub(crate) fn push_others(&self, samples: &[f32]) {
        let paused = self.pause_gate.read().unwrap_or_else(poison);
        if *paused {
            return;
        }
        if samples.iter().any(|sample| *sample != 0.0) {
            self.heard.store(true, Ordering::Relaxed);
        }
        if !write_wav(&self.system_wav, &self.write_failed, samples) {
            return;
        }
        self.bleed_gate
            .lock()
            .unwrap_or_else(poison)
            .push_far(samples);
        self.push_chunker(&self.others, samples);
    }

    pub(crate) fn push_chunker(&self, chunker: &Mutex<ChannelChunker>, samples: &[f32]) {
        let done = chunker.lock().unwrap_or_else(poison).push(samples);
        for chunk in done {
            self.enqueue(chunk);
        }
    }

    fn enqueue(&self, chunk: FinishedChunk) {
        let Some(channel) = MeetingChannel::from_label(chunk.channel) else {
            log::warn!("meeting dropped a chunk with an unknown channel");
            return;
        };
        let job = Job {
            channel,
            start_ms: chunk.start_ms,
            end_ms: chunk.end_ms,
            samples: chunk.samples,
            overlap_ms: chunk.overlap_ms,
            enqueued_at: Instant::now(),
            _pending: PendingGuard::acquire(),
        };
        let tx = self.tx.lock().unwrap_or_else(poison);
        if let Some(tx) = tx.as_ref() {
            if tx.send(job).is_err() {
                log::warn!("meeting chunk queue closed");
            }
        }
    }

    pub(crate) fn finish_chunkers(&self) {
        for chunker in [&self.me, &self.others] {
            if let Some(chunk) = chunker.lock().unwrap_or_else(poison).finish() {
                self.enqueue(chunk);
            }
        }
    }

    pub(crate) fn reset_chunkers_after_pause(&self) {
        self.bleed_gate.lock().unwrap_or_else(poison).reset();
        for chunker in [&self.me, &self.others] {
            chunker.lock().unwrap_or_else(poison).skip_paused(0);
        }
    }
}

fn write_wav(wav: &Mutex<AppendWav>, failed: &AtomicBool, samples: &[f32]) -> bool {
    if failed.load(Ordering::Relaxed) {
        return false;
    }
    if let Err(err) = wav.lock().unwrap_or_else(poison).append(&to_i16(samples)) {
        failed.store(true, Ordering::Relaxed);
        log::warn!("meeting wav write failed: {err}");
        return false;
    }
    true
}

pub(crate) fn write_optional(
    slot: &Mutex<Option<AppendWav>>,
    failed: &AtomicBool,
    samples: &[f32],
) -> bool {
    let mut guard = slot.lock().unwrap_or_else(poison);
    let Some(wav) = guard.as_mut() else {
        return true;
    };
    if failed.load(Ordering::Relaxed) {
        return false;
    }
    if let Err(err) = wav.append(&to_i16(samples)) {
        failed.store(true, Ordering::Relaxed);
        log::warn!("meeting wav write failed: {err}");
        return false;
    }
    true
}

pub(crate) fn push_warning(feed: &Feed, warning: MeetingWarning) {
    let mut warnings = feed.warnings.lock().unwrap_or_else(poison);
    if !warnings.contains(&warning) {
        warnings.push(warning);
    }
}

pub(crate) fn chunker(
    app: Option<&AppHandle>,
    channel: &'static str,
    fake: bool,
) -> anyhow::Result<ChannelChunker> {
    #[cfg(test)]
    if fake {
        return Ok(ChannelChunker::energy(channel));
    }
    #[cfg(not(test))]
    if fake {
        anyhow::bail!("fake meeting chunker is test-only");
    }
    let app = app.ok_or_else(|| anyhow::anyhow!("meeting silero model requires an app handle"))?;
    let path = app
        .path()
        .resolve(
            "resources/models/silero_vad_v4.onnx",
            tauri::path::BaseDirectory::Resource,
        )
        .map_err(|err| anyhow::anyhow!("meeting silero model path unavailable: {err}"))?;
    ChannelChunker::silero(channel, &path)
}

const MAX_OVERLAP_DEDUPE_WORDS: usize = 6;

fn norm_word(token: &str) -> String {
    token
        .trim_matches(|c: char| !c.is_alphanumeric())
        .to_ascii_lowercase()
}

/// Strip matching 1..=6-word boundary overlap from `curr` against the tail of `prev`
/// after a 30 s hard split. Handles exact suffix/prefix matches (1..=6 words) and also
/// recovers when the final token of `prev` was clipped mid-word (2..=6 words matching the
/// tokens immediately preceding that clipped tail).
pub(crate) fn dedupe_overlap_boundary(prev: &str, curr: &str) -> String {
    let prev_norm: Vec<String> = prev
        .split_whitespace()
        .map(norm_word)
        .filter(|w| !w.is_empty())
        .collect();
    let curr_raw: Vec<&str> = curr.split_whitespace().collect();
    let curr_norm: Vec<String> = curr_raw.iter().map(|t| norm_word(t)).collect();
    if prev_norm.is_empty() || curr_raw.is_empty() {
        return curr.trim().to_string();
    }

    let max_k = MAX_OVERLAP_DEDUPE_WORDS
        .min(prev_norm.len())
        .min(curr_norm.len());
    for k in (1..=max_k).rev() {
        if prev_norm[prev_norm.len() - k..] == curr_norm[..k] {
            return curr_raw[k..].join(" ");
        }
    }

    if prev_norm.len() >= 3 {
        let trimmed_prev = &prev_norm[..prev_norm.len() - 1];
        let max_k2 = MAX_OVERLAP_DEDUPE_WORDS
            .min(trimmed_prev.len())
            .min(curr_norm.len());
        for k in (2..=max_k2).rev() {
            if trimmed_prev[trimmed_prev.len() - k..] == curr_norm[..k] {
                return curr_raw[k..].join(" ");
            }
        }
    }

    curr.trim().to_string()
}

pub(crate) fn spawn_worker(
    store: MeetingsStore,
    id: i64,
    rx: Receiver<Job>,
    test_transcribe: Option<TranscribeFn>,
    app: Option<AppHandle>,
) -> JoinHandle<()> {
    spawn_worker_inner(store, id, rx, test_transcribe, app, None, None)
}

#[cfg(test)]
fn spawn_worker_with_removed_observer(
    store: MeetingsStore,
    id: i64,
    rx: Receiver<Job>,
    test_transcribe: Option<TranscribeFn>,
    on_removed: RemovedObserverFn,
) -> JoinHandle<()> {
    spawn_worker_inner(store, id, rx, test_transcribe, None, Some(on_removed), None)
}

#[cfg(test)]
fn spawn_worker_with_timing_observer(
    store: MeetingsStore,
    id: i64,
    rx: Receiver<Job>,
    test_transcribe: Option<TranscribeFn>,
    on_timing: TimingObserverFn,
) -> JoinHandle<()> {
    spawn_worker_inner(store, id, rx, test_transcribe, None, None, Some(on_timing))
}

#[cfg(not(test))]
type RemovedObserverFn = ();

#[cfg(not(test))]
type TimingObserverFn = ();

fn spawn_worker_inner(
    store: MeetingsStore,
    id: i64,
    rx: Receiver<Job>,
    test_transcribe: Option<TranscribeFn>,
    app: Option<AppHandle>,
    on_removed: Option<RemovedObserverFn>,
    on_timing: Option<TimingObserverFn>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut last_text: HashMap<&'static str, String> = HashMap::new();
        let mut bleed_filter = TranscriptBleedFilter::new();
        while let Ok(job) = rx.recv() {
            record_chunk(
                &store,
                id,
                job,
                test_transcribe.as_ref(),
                app.as_ref(),
                on_removed.as_ref(),
                on_timing.as_ref(),
                &mut last_text,
                &mut bleed_filter,
            );
        }
    })
}

pub(crate) fn format_chunk_timing_line(
    channel: MeetingChannel,
    audio_ms: u64,
    transcribe_ms: u64,
    queue_wait_ms: u64,
) -> String {
    let track = match channel {
        MeetingChannel::Me => "Me",
        MeetingChannel::Others => "Others",
    };
    format!(
        "meeting chunk timing: track={track} audio_ms={audio_ms} transcribe_ms={transcribe_ms} queue_wait_ms={queue_wait_ms}"
    )
}

#[allow(clippy::too_many_arguments)]
fn record_chunk(
    store: &MeetingsStore,
    id: i64,
    job: Job,
    test_transcribe: Option<&TranscribeFn>,
    app: Option<&AppHandle>,
    on_removed: Option<&RemovedObserverFn>,
    on_timing: Option<&TimingObserverFn>,
    last_text: &mut HashMap<&'static str, String>,
    bleed_filter: &mut TranscriptBleedFilter,
) {
    let queue_wait_ms = u64::try_from(job.enqueued_at.elapsed().as_millis()).unwrap_or(u64::MAX);
    let audio_ms = (job.samples.len() as u64).saturating_mul(1_000)
        / crate::managers::meeting_capture::TRACK_RATE as u64;
    let transcribe_started = Instant::now();
    let transcribed = if let Some(transcribe) = test_transcribe {
        transcribe(job.samples)
    } else if let Some(app) = app {
        match app.try_state::<Arc<TranscriptionManager>>() {
            Some(tm) => tm
                .transcribe_meeting_chunk(job.samples)
                .map_err(|err| err.to_string()),
            None => Err("transcription manager missing".to_string()),
        }
    } else {
        Err("transcription manager missing".to_string())
    };
    let transcribe_ms = u64::try_from(transcribe_started.elapsed().as_millis()).unwrap_or(u64::MAX);
    let timing_line = format_chunk_timing_line(job.channel, audio_ms, transcribe_ms, queue_wait_ms);
    log::info!("{timing_line}");
    #[cfg(test)]
    if let Some(cb) = on_timing {
        cb(timing_line);
    }
    #[cfg(not(test))]
    let _ = on_timing;
    let record_discarded_success = || {
        if store.record_discarded_successful_chunk(id).is_err() {
            log::warn!("meeting {id} chunk outcome write failed");
        }
    };
    match transcribed {
        Ok(raw_text) => {
            let channel_key = job.channel.as_str();
            let deduped = if job.overlap_ms > 0 {
                match last_text.get(channel_key) {
                    Some(prev) => dedupe_overlap_boundary(prev, &raw_text),
                    None => raw_text.trim().to_string(),
                }
            } else {
                raw_text
            };
            if job.overlap_ms > 0 && deduped.trim().is_empty() {
                record_discarded_success();
                return;
            }
            let text = match job.channel {
                MeetingChannel::Me => {
                    match bleed_filter.filter_me(job.start_ms, job.end_ms, &deduped) {
                        BleedDecision::Drop => {
                            record_discarded_success();
                            return;
                        }
                        BleedDecision::Keep(cleaned) => cleaned,
                    }
                }
                MeetingChannel::Others => deduped,
            };
            if !text.trim().is_empty() {
                last_text.insert(channel_key, text.clone());
            }
            let seg_id =
                match store.insert_segment(id, job.start_ms, job.end_ms, job.channel, &text) {
                    Ok(seg_id) => seg_id,
                    Err(_) => {
                        log::warn!("meeting {id} segment insert failed");
                        return;
                    }
                };
            match job.channel {
                MeetingChannel::Me => {
                    bleed_filter.record_me(seg_id, job.start_ms, job.end_ms, &text);
                }
                MeetingChannel::Others => {
                    let retro = bleed_filter.record_others_and_find_retro_bleed(
                        job.start_ms,
                        job.end_ms,
                        &text,
                    );
                    if !retro.is_empty() {
                        let ids: Vec<i64> = retro.iter().map(|r| r.seg_id).collect();
                        match store.delete_segment_rows(id, &ids) {
                            Ok(_) => {
                                let payload = MeetingSegmentsRemovedView {
                                    meeting_id: id,
                                    segments: retro
                                        .iter()
                                        .map(|r| MeetingSegmentRef {
                                            channel: MeetingChannel::Me,
                                            start_ms: r.start_ms,
                                            end_ms: r.end_ms,
                                        })
                                        .collect(),
                                };
                                if let Some(app) = app {
                                    let _ = app.emit(SEGMENTS_REMOVED_EVENT, payload.clone());
                                }
                                #[cfg(test)]
                                if let Some(cb) = on_removed {
                                    cb(payload);
                                }
                                #[cfg(not(test))]
                                let _ = on_removed;
                            }
                            Err(err) => {
                                log::warn!("meeting {id} retro bleed cleanup failed: {err}");
                            }
                        }
                    }
                }
            }
            if let Some(app) = app {
                let _ = app.emit(
                    SEGMENT_EVENT,
                    MeetingSegmentView {
                        meeting_id: id,
                        channel: job.channel,
                        start_ms: job.start_ms,
                        end_ms: job.end_ms,
                        text,
                    },
                );
            }
        }
        Err(err) => {
            // The wav has this audio. Keep the gap row and record the failed outcome.
            // The engine error names the failure, never the transcript.
            log::warn!(
                "meeting {id} chunk transcription failed ({} {}-{} ms): {err}",
                job.channel.as_str(),
                job.start_ms,
                job.end_ms
            );
            if store
                .insert_failed_segment(id, job.start_ms, job.end_ms, job.channel)
                .is_err()
            {
                log::warn!("meeting {id} gap insert failed");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managers::meeting_chunker::{CHANNEL_ME, OVERLAP_MS};
    use std::collections::VecDeque;
    use std::sync::mpsc;

    #[test]
    fn non_fake_chunker_without_app_returns_err() {
        assert!(chunker(None, CHANNEL_ME, false).is_err());
    }

    #[test]
    fn dedupe_overlap_boundary_strips_exact_case_punct_and_chopped_tail_overlaps() {
        // Exact multi-word suffix/prefix match.
        assert_eq!(
            dedupe_overlap_boundary("we ship on Friday", "on Friday we verify"),
            "we verify"
        );
        // Case and edge-punctuation insensitive while keeping original casing of remaining text.
        assert_eq!(
            dedupe_overlap_boundary(
                "Count fifty-five, fifty-six.",
                "Fifty-five fifty-six Fifty-Seven!"
            ),
            "Fifty-Seven!"
        );
        // Chopped trailing word on prev (e.g. hard 30 s cut mid-word) still strips preceding overlap.
        assert_eq!(
            dedupe_overlap_boundary(
                "fifty four fifty five fifty six fif",
                "fifty five fifty six fifty seven fifty eight"
            ),
            "fifty seven fifty eight"
        );
        // Non-overlapping text stays intact.
        assert_eq!(
            dedupe_overlap_boundary("first sentence done", "second sentence begins"),
            "second sentence begins"
        );
        // Complete duplicate collapses to empty string.
        assert_eq!(
            dedupe_overlap_boundary("ship on Friday", "ship on Friday."),
            ""
        );
    }

    #[test]
    fn worker_dedupes_overlap_chunk_per_channel_and_skips_empty_dup() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let id = store.start_meeting("Overlap Sync", "parakeet").unwrap();
        let (tx, rx) = mpsc::channel();
        let replies = Arc::new(Mutex::new(VecDeque::from([
            "fifty five fifty six".to_string(),
            "fifty five fifty six fifty seven fifty eight".to_string(),
            "fifty seven fifty eight".to_string(),
        ])));
        let transcribe: TranscribeFn =
            Arc::new(move |_| Ok(replies.lock().unwrap().pop_front().unwrap_or_default()));
        let worker = spawn_worker(store.clone(), id, rx, Some(transcribe), None);

        tx.send(Job {
            channel: MeetingChannel::Me,
            start_ms: 0,
            end_ms: 30_000,
            samples: vec![0.1; 480],
            overlap_ms: 0,
            enqueued_at: Instant::now(),
            _pending: PendingGuard::acquire(),
        })
        .unwrap();
        tx.send(Job {
            channel: MeetingChannel::Me,
            start_ms: 28_500,
            end_ms: 36_000,
            samples: vec![0.1; 480],
            overlap_ms: OVERLAP_MS,
            enqueued_at: Instant::now(),
            _pending: PendingGuard::acquire(),
        })
        .unwrap();
        tx.send(Job {
            channel: MeetingChannel::Me,
            start_ms: 34_500,
            end_ms: 36_000,
            samples: vec![0.1; 480],
            overlap_ms: OVERLAP_MS,
            enqueued_at: Instant::now(),
            _pending: PendingGuard::acquire(),
        })
        .unwrap();
        drop(tx);
        worker.join().unwrap();

        let segs = store.segments(id).unwrap();
        assert_eq!(
            segs.len(),
            2,
            "fully duplicated overlap chunk must not insert an empty row: {segs:?}"
        );
        assert_eq!(segs[0].text, "fifty five fifty six");
        assert_eq!(segs[1].text, "fifty seven fifty eight");
    }

    #[test]
    fn worker_suppresses_me_bleed_both_orders_and_trims_double_talk_edge() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let id = store.start_meeting("Bleed Worker", "parakeet").unwrap();
        let (tx, rx) = mpsc::channel();
        let replies = Arc::new(Mutex::new(VecDeque::from([
            // 1. Others arrives first
            "Good morning everyone, thanks for joining the weekly product review.".to_string(),
            // 2. Me echo arrives second -> dropped immediately
            "Good morning everyone, thanks for joining the weekly product review.".to_string(),
            // 3. Me echo arrives BEFORE Others -> inserted then retroactively deleted
            "Our first priority is fixing the local model download button.".to_string(),
            // 4. Others arrives for that turn -> deletes #3
            "Our first priority is fixing the local model download button in the Models tab."
                .to_string(),
            // 5. Double-talk Others
            "When the remote voice comes out of the Mac speakers, the microphone picks it right back up.".to_string(),
            // 6. Double-talk Me with echoed leading sentence -> trimmed to Me's real words
            "When the remote voice comes out of the Mac speaker. Yeah, and then it duplicates your exact sentence under my name.".to_string(),
        ])));
        let transcribe: TranscribeFn =
            Arc::new(move |_| Ok(replies.lock().unwrap().pop_front().unwrap_or_default()));
        let removed_events = Arc::new(Mutex::new(Vec::<MeetingSegmentsRemovedView>::new()));
        let removed_cb = Arc::clone(&removed_events);
        let worker = spawn_worker_with_removed_observer(
            store.clone(),
            id,
            rx,
            Some(transcribe),
            Arc::new(move |ev| removed_cb.lock().unwrap().push(ev)),
        );

        let jobs = [
            (MeetingChannel::Others, 2_000, 6_000),
            (MeetingChannel::Me, 2_050, 6_050),
            (MeetingChannel::Me, 26_500, 30_000),
            (MeetingChannel::Others, 26_200, 32_000),
            (MeetingChannel::Others, 114_600, 120_180),
            (MeetingChannel::Me, 114_630, 121_800),
        ];
        for (channel, start_ms, end_ms) in jobs {
            tx.send(Job {
                channel,
                start_ms,
                end_ms,
                samples: vec![0.1; 480],
                overlap_ms: 0,
                enqueued_at: Instant::now(),
                _pending: PendingGuard::acquire(),
            })
            .unwrap();
        }
        drop(tx);
        worker.join().unwrap();

        let segs = store.segments(id).unwrap();
        assert_eq!(
            segs.len(),
            4,
            "expected 3 Others + 1 trimmed Me, got: {segs:?}"
        );
        assert_eq!(segs[0].channel, "others");
        assert_eq!(segs[1].channel, "others");
        assert_eq!(segs[2].channel, "others");
        assert_eq!(segs[3].channel, "me");
        assert_eq!(
            segs[3].text,
            "Yeah, and then it duplicates your exact sentence under my name."
        );
        let emitted = removed_events.lock().unwrap();
        assert_eq!(
            *emitted,
            vec![MeetingSegmentsRemovedView {
                meeting_id: id,
                segments: vec![MeetingSegmentRef {
                    channel: MeetingChannel::Me,
                    start_ms: 26_500,
                    end_ms: 30_000,
                }],
            }],
            "retro-deleted bleed row must emit meeting-segments-removed for live UI removal"
        );
    }

    fn test_feed(dir: &std::path::Path) -> (Feed, mpsc::Receiver<Job>) {
        use crate::managers::meeting_chunker::CHANNEL_OTHERS;
        let (tx, rx) = mpsc::channel();
        let feed = Feed {
            system_wav: Mutex::new(AppendWav::create(&dir.join("system.wav")).unwrap()),
            me_wav: Mutex::new(Some(AppendWav::create(&dir.join("mic.wav")).unwrap())),
            me: Mutex::new(ChannelChunker::energy(CHANNEL_ME)),
            others: Mutex::new(ChannelChunker::energy(CHANNEL_OTHERS)),
            bleed_gate: Mutex::new(AudioBleedGate::new()),
            tx: Mutex::new(Some(tx)),
            write_failed: AtomicBool::new(false),
            heard: AtomicBool::new(false),
            pause_gate: RwLock::new(false),
            warnings: Mutex::new(Vec::new()),
            mic_name: Mutex::new(None),
        };
        (feed, rx)
    }

    fn feed_broadband_voice(len: usize, seed: u64, amp: f32) -> Vec<f32> {
        let mut state = seed;
        let mut prev = 0.0_f32;
        let mut out = Vec::with_capacity(len);
        for i in 0..len {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let white = ((state >> 32) as f32 / (u32::MAX as f32 / 2.0)) - 1.0;
            prev = 0.72 * prev + 0.28 * white;
            let env = 0.55 + 0.45 * ((i as f32 * 0.004).sin().abs());
            out.push((prev * env * amp * 2.2).clamp(-0.98, 0.98));
        }
        out
    }

    #[test]
    fn feed_push_others_feeds_bleed_gate_and_suppresses_me_bleed() {
        let dir = tempfile::tempdir().unwrap();
        let (feed, rx) = test_feed(dir.path());

        let far = feed_broadband_voice(16_000, 0xCAFE_01, 0.25);
        let delay = 560; // 35 ms
        let gain = 0.2512_f32; // -12 dB
        let mut bleed = vec![0.0_f32; far.len()];
        for i in delay..far.len() {
            bleed[i] = far[i - delay] * gain;
        }
        for (f, m) in far.chunks(480).zip(bleed.chunks(480)) {
            feed.push_others(f);
            feed.push_me_chunker(m);
        }
        // Trailing silence closes any open speech chunk.
        let silence = vec![0.0_f32; 16_000];
        for s in silence.chunks(480) {
            feed.push_others(s);
            feed.push_me_chunker(s);
        }
        feed.finish_chunkers();
        *feed.tx.lock().unwrap() = None;

        let gate = feed.bleed_gate.lock().unwrap();
        assert!(
            gate.gated_frames() >= 20,
            "Feed::push_others must feed AudioBleedGate so delayed Me bleed is gated (gated={}/{})",
            gate.gated_frames(),
            gate.total_frames()
        );
        assert!(
            gate.is_coupled(),
            "Feed-level bleed frames must latch speaker coupling"
        );
        drop(gate);

        let jobs: Vec<Job> = rx.try_iter().collect();
        assert!(
            jobs.iter().any(|j| j.channel == MeetingChannel::Others),
            "Others track must still emit its speech chunk"
        );
        assert!(
            jobs.iter().all(|j| j.channel != MeetingChannel::Me),
            "pure delayed bleed on Me must not produce a Me chunk at Feed level"
        );
    }

    #[test]
    fn feed_reset_chunkers_after_pause_resets_bleed_gate_state() {
        let dir = tempfile::tempdir().unwrap();
        let (feed, _rx) = test_feed(dir.path());

        let far = feed_broadband_voice(16_000, 0xCAFE_02, 0.25);
        let delay = 560;
        let gain = 0.2512_f32;
        let mut bleed = vec![0.0_f32; far.len()];
        for i in delay..far.len() {
            bleed[i] = far[i - delay] * gain;
        }
        for (f, m) in far.chunks(480).zip(bleed.chunks(480)) {
            feed.push_others(f);
            feed.push_me_chunker(m);
        }
        assert!(
            feed.bleed_gate.lock().unwrap().is_coupled(),
            "bleed gate must be coupled before pause"
        );

        feed.set_paused(true);
        feed.reset_chunkers_after_pause();
        feed.set_paused(false);

        assert!(
            !feed.bleed_gate.lock().unwrap().is_coupled(),
            "reset_chunkers_after_pause must clear bleed_gate coupling lock"
        );
        let gated_after_reset = feed.bleed_gate.lock().unwrap().gated_frames();
        // Immediately after resume (no new Others audio), feeding audio that matched pre-pause
        // Others must NOT be gated against stale pre-pause reference samples.
        for m in bleed[delay..delay + 480 * 4].chunks(480) {
            feed.push_me_chunker(m);
        }
        assert_eq!(
            feed.bleed_gate.lock().unwrap().gated_frames(),
            gated_after_reset,
            "post-resume Me frames must not be gated against stale pre-pause far-end reference"
        );
    }

    #[test]
    fn live_chunk_timing_line_has_track_audio_transcribe_queue_ms_and_no_text() {
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let title = "Confidential Quarterly Board Sync";
        let id = store.start_meeting(title, "parakeet").unwrap();
        let sentinel = "amber falcon ninety seven vault";
        let (tx, rx) = mpsc::channel();
        let replies = Arc::new(Mutex::new(VecDeque::from([
            sentinel.to_string(),
            "cobalt harbor forty two bridge".to_string(),
        ])));
        let transcribe: TranscribeFn = Arc::new(move |_| {
            std::thread::sleep(std::time::Duration::from_millis(5));
            Ok(replies.lock().unwrap().pop_front().unwrap_or_default())
        });
        let lines = Arc::new(Mutex::new(Vec::<String>::new()));
        let cb_lines = Arc::clone(&lines);
        let worker = spawn_worker_with_timing_observer(
            store.clone(),
            id,
            rx,
            Some(transcribe),
            Arc::new(move |line| {
                println!("{line}");
                cb_lines.lock().unwrap().push(line);
            }),
        );
        let mk = |channel, start_ms, end_ms, n| Job {
            channel,
            start_ms,
            end_ms,
            samples: vec![0.1; n],
            overlap_ms: 0,
            enqueued_at: Instant::now(),
            _pending: PendingGuard::acquire(),
        };
        tx.send(mk(MeetingChannel::Me, 0, 2_000, 32_000)).unwrap();
        tx.send(mk(MeetingChannel::Others, 2_000, 3_500, 24_000))
            .unwrap();
        drop(tx);
        worker.join().unwrap();

        let lines = lines.lock().unwrap();
        assert_eq!(
            lines.len(),
            2,
            "expected one timing line per chunk: {lines:?}"
        );
        for (line, track, audio) in [
            (&lines[0], "track=Me", "audio_ms=2000"),
            (&lines[1], "track=Others", "audio_ms=1500"),
        ] {
            assert!(
                line.contains(track)
                    && line.contains(audio)
                    && line.contains("transcribe_ms=")
                    && line.contains("queue_wait_ms="),
                "{line}"
            );
            let low = line.to_lowercase();
            for word in sentinel
                .split_whitespace()
                .chain(title.split_whitespace())
                .chain(["cobalt", "harbor", "bridge", "mic.wav", "system.wav"])
            {
                assert!(
                    !low.contains(&word.to_lowercase()),
                    "leaked '{word}': {line}"
                );
            }
        }
    }
}

#![cfg_attr(not(test), allow(dead_code))]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Mutex, RwLock};
use std::thread::{self, JoinHandle};

use tauri::{AppHandle, Emitter, Manager};

use crate::audio_toolkit::audio::AppendWav;
use crate::managers::meeting_bleed::{AudioBleedGate, BleedDecision, TranscriptBleedFilter};
use crate::managers::meeting_chunker::{ChannelChunker, FinishedChunk};
use crate::managers::meetings::{MeetingChannel, MeetingsStore};
use crate::managers::transcription::TranscriptionManager;
use crate::meeting_controller::{MeetingSegmentView, MeetingWarning, SEGMENT_EVENT};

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
        let cleaned = self.bleed_gate.lock().unwrap_or_else(poison).filter_me(samples);
        self.push_chunker(&self.me, &cleaned);
    }

    pub(crate) fn push_me_chunker(&self, samples: &[f32]) {
        let paused = self.pause_gate.read().unwrap_or_else(poison);
        if *paused {
            return;
        }
        let cleaned = self.bleed_gate.lock().unwrap_or_else(poison).filter_me(samples);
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
        self.bleed_gate.lock().unwrap_or_else(poison).push_far(samples);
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

pub(crate) fn spawn_worker(
    store: MeetingsStore,
    id: i64,
    rx: Receiver<Job>,
    test_transcribe: Option<TranscribeFn>,
    app: Option<AppHandle>,
) -> JoinHandle<()> {
    thread::spawn(move || {
        let mut bleed_filter = TranscriptBleedFilter::new();
        while let Ok(job) = rx.recv() {
            record_chunk(
                &store,
                id,
                job,
                test_transcribe.as_ref(),
                app.as_ref(),
                &mut bleed_filter,
            );
        }
    })
}

fn record_chunk(
    store: &MeetingsStore,
    id: i64,
    job: Job,
    test_transcribe: Option<&TranscribeFn>,
    app: Option<&AppHandle>,
    bleed_filter: &mut TranscriptBleedFilter,
) {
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
    match transcribed {
        Ok(raw_text) => {
            let text = match job.channel {
                MeetingChannel::Me => match bleed_filter.filter_me(job.start_ms, job.end_ms, &raw_text) {
                    BleedDecision::Drop => return,
                    BleedDecision::Keep(cleaned) => cleaned,
                },
                MeetingChannel::Others => raw_text,
            };
            let seg_id = match store.insert_segment(id, job.start_ms, job.end_ms, job.channel, &text) {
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
                        if let Err(err) = store.delete_segment_rows(id, &retro) {
                            log::warn!("meeting {id} retro bleed cleanup failed: {err}");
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
            // The wav already has this audio. Empty text is the gap in the row.
            log::warn!(
                "meeting {id} chunk transcription failed ({} {}-{} ms): {err}",
                job.channel.as_str(),
                job.start_ms,
                job.end_ms
            );
            if store
                .insert_segment(id, job.start_ms, job.end_ms, job.channel, "")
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
    use crate::managers::meeting_chunker::CHANNEL_ME;
    use std::collections::VecDeque;
    use std::sync::mpsc;

    #[test]
    fn non_fake_chunker_without_app_returns_err() {
        assert!(chunker(None, CHANNEL_ME, false).is_err());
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
            "Our first priority is fixing the local model download button in the Models tab.".to_string(),
            // 5. Double-talk Others
            "When the remote voice comes out of the Mac speakers, the microphone picks it right back up.".to_string(),
            // 6. Double-talk Me with echoed leading sentence -> trimmed to Me's real words
            "When the remote voice comes out of the Mac speaker. Yeah, and then it duplicates your exact sentence under my name.".to_string(),
        ])));
        let transcribe: TranscribeFn =
            Arc::new(move |_| Ok(replies.lock().unwrap().pop_front().unwrap_or_default()));
        let worker = spawn_worker(store.clone(), id, rx, Some(transcribe), None);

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
                _pending: PendingGuard::acquire(),
            })
            .unwrap();
        }
        drop(tx);
        worker.join().unwrap();

        let segs = store.segments(id).unwrap();
        assert_eq!(segs.len(), 4, "expected 3 Others + 1 trimmed Me, got: {segs:?}");
        assert_eq!(segs[0].channel, "others");
        assert_eq!(segs[1].channel, "others");
        assert_eq!(segs[2].channel, "others");
        assert_eq!(segs[3].channel, "me");
        assert_eq!(
            segs[3].text,
            "Yeah, and then it duplicates your exact sentence under my name."
        );
    }
}

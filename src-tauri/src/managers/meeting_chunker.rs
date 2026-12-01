//! Per-channel meeting chunks. Silence uses one Silero session per channel
//! (threshold 0.25 with 2-frame onset confirmation, 450 ms pre-roll, VAD-only
//! slow RMS normalisation, 1.5 s silence LSTM reset, 480-sample frames,
//! 15-frame hangover). Long monologues split naturally on a pause or RMS dip
//! inside 25..30 s, or at 30 s with a 1.5 s trailing overlap for boundary word
//! deduplication. Each finished chunk is one `meeting_segments` row.

#![cfg(feature = "meetings")]

use crate::audio_toolkit::vad::{SileroVad, VoiceActivityDetector};
use crate::catalog::find_model;
use crate::managers::meetings::{set_meeting_active, MeetingChannel, MeetingsStore};
use crate::managers::model::EngineType;
use crate::managers::transcription::TranscriptionManager;
use anyhow::{anyhow, Result};
use log::warn;
use std::collections::VecDeque;
use std::path::Path;

const FRAME_SAMPLES: usize = 480;
const HANGOVER_FRAMES: usize = 15;
const PRE_ROLL_FRAMES: usize = 15; // 15 * 30 ms = 450 ms pre-roll
const ONSET_CONFIRM_FRAMES: usize = 2;
const SILENCE_RESET_FRAMES: usize = 50; // 50 * 30 ms = 1.5 s silence resets Silero LSTM
const SOFT_SPLIT_SAMPLES: usize = 16_000 * 25;
const SOFT_SPLIT_PAUSE_FRAMES: usize = 3; // 90 ms pause inside 25..30 s soft window
const SOFT_SPLIT_DIP_FRAMES: usize = 2; // 60 ms consecutive RMS dip avoids mid-consonant cuts
const SOFT_SPLIT_DIP_RATIO: f32 = 0.15;
const MAX_CHUNK_SAMPLES: usize = 16_000 * 30;
const OVERLAP_SAMPLES: usize = 16_000 * 3 / 2; // 1.5 s trailing overlap at 30 s hard cap
pub(crate) const OVERLAP_MS: i64 = 1_500;
const SAMPLE_RATE: u64 = 16_000;
/// Silero probability threshold for meeting tracks (paired with 2-frame onset confirmation).
const SILERO_THRESHOLD: f32 = 0.25;
/// VAD-only RMS normalizer constants: boosts soft speech up to +18 dB above -55 dBFS floor
/// without ever modifying the PCM written to WAV or passed to ASR.
const VAD_NOISE_FLOOR_RMS: f32 = 0.001_778_3; // -55 dBFS
const VAD_TARGET_RMS: f32 = 0.10; // -20 dBFS
const VAD_MIN_GAIN: f32 = 0.5;
const VAD_MAX_GAIN: f32 = 7.943_282; // +18 dB
/// Speech if a frame's peak is at least this. Tests and Silero-less append runs use it.
const ENERGY_THRESHOLD: f32 = 0.2;

pub const CHANNEL_ME: &str = "me";
pub const CHANNEL_OTHERS: &str = "others";

pub fn channel_label(channel: &str) -> Option<&'static str> {
    match channel {
        CHANNEL_ME => Some("Me"),
        CHANNEL_OTHERS => Some("Others"),
        _ => None,
    }
}

fn ms(samples: u64) -> i64 {
    (samples * 1000 / SAMPLE_RATE) as i64
}

fn frame_mean_square(frame: &[f32]) -> f64 {
    if frame.is_empty() {
        return 0.0;
    }
    let sum: f64 = frame.iter().map(|&s| (s as f64) * (s as f64)).sum();
    sum / frame.len() as f64
}

/// Normalise one 30 ms frame into `out` strictly for VAD scoring (never for ASR/WAV).
/// Returns the applied gain factor (`1.0` when below the `-55 dBFS` noise floor).
pub(crate) fn normalize_frame_for_vad(frame: &[f32], rms_env: &mut f32, out: &mut [f32]) -> f32 {
    let frame_rms = frame_mean_square(frame).sqrt() as f32;
    let gain = if frame_rms < VAD_NOISE_FLOOR_RMS {
        *rms_env *= 0.7;
        if *rms_env < VAD_NOISE_FLOOR_RMS {
            *rms_env = 0.0;
        }
        1.0
    } else {
        if *rms_env == 0.0 {
            *rms_env = frame_rms;
        } else if frame_rms > *rms_env {
            *rms_env = 0.5 * *rms_env + 0.5 * frame_rms;
        } else {
            *rms_env = 0.7 * *rms_env + 0.3 * frame_rms;
        }
        (VAD_TARGET_RMS / (*rms_env).max(VAD_NOISE_FLOOR_RMS)).clamp(VAD_MIN_GAIN, VAD_MAX_GAIN)
    };
    for (dst, &src) in out.iter_mut().zip(frame.iter()) {
        *dst = (src * gain).clamp(-1.0, 1.0);
    }
    gain
}

pub trait FrameSpeech: Send {
    fn is_speech_frame(&mut self, frame: &[f32]) -> bool;

    /// Reset internal recurrent / envelope state after prolonged silence or pause.
    fn reset(&mut self) {}
}

/// One Silero session. The dictation recorder keeps its own.
#[allow(dead_code)]
pub struct SileroSpeech {
    vad: SileroVad,
    rms_env: f32,
    warned: bool,
}

impl SileroSpeech {
    pub fn new(model_path: &Path) -> Result<Self> {
        Ok(Self {
            vad: SileroVad::new(model_path, SILERO_THRESHOLD)?,
            rms_env: 0.0,
            warned: false,
        })
    }
}

impl FrameSpeech for SileroSpeech {
    fn is_speech_frame(&mut self, frame: &[f32]) -> bool {
        let mut normalized = [0.0f32; FRAME_SAMPLES];
        let input: &[f32] = if frame.len() == FRAME_SAMPLES {
            normalize_frame_for_vad(frame, &mut self.rms_env, &mut normalized);
            &normalized
        } else {
            frame
        };
        match self.vad.push_frame(input) {
            Ok(frame) => frame.is_speech(),
            Err(err) => {
                if !self.warned {
                    self.warned = true;
                    warn!("silero push_frame failed, treating this frame as silence: {err}");
                }
                false
            }
        }
    }

    fn reset(&mut self) {
        self.vad.reset();
        self.rms_env = 0.0;
    }
}

/// Peak-energy stand-in for Silero. Meeting tests have no VAD weights.
struct EnergySpeech;

impl FrameSpeech for EnergySpeech {
    fn is_speech_frame(&mut self, frame: &[f32]) -> bool {
        frame.iter().any(|sample| sample.abs() >= ENERGY_THRESHOLD)
    }
}

pub struct FinishedChunk {
    pub channel: &'static str,
    pub start_ms: i64,
    pub end_ms: i64,
    pub samples: Vec<f32>,
    /// Leading overlap duration (ms) repeated from the previous same-channel chunk
    /// after a 30 s hard split (`0` for normal or soft-split chunks).
    pub overlap_ms: i64,
}

struct PendingOverlap {
    start_sample: u64,
    samples: Vec<f32>,
    silence_left: usize,
}

pub struct ChannelChunker {
    channel: &'static str,
    vad: Box<dyn FrameSpeech>,
    pending: Vec<f32>,
    seen: u64,
    chunk: Vec<f32>,
    chunk_start: u64,
    chunk_overlap_ms: i64,
    chunk_energy_sum: f64,
    chunk_frame_count: usize,
    in_speech: bool,
    hangover: usize,
    soft_pause_frames: usize,
    soft_dip_frames: usize,
    silence_frames: usize,
    pre_roll: VecDeque<[f32; FRAME_SAMPLES]>,
    onset_frames: Vec<[f32; FRAME_SAMPLES]>,
    pending_overlap: Option<PendingOverlap>,
    base_offset_ms: i64,
}

impl ChannelChunker {
    pub fn new(channel: &'static str, vad: Box<dyn FrameSpeech>) -> Self {
        Self {
            channel,
            vad,
            pending: Vec::new(),
            seen: 0,
            chunk: Vec::new(),
            chunk_start: 0,
            chunk_overlap_ms: 0,
            chunk_energy_sum: 0.0,
            chunk_frame_count: 0,
            in_speech: false,
            hangover: 0,
            soft_pause_frames: 0,
            soft_dip_frames: 0,
            silence_frames: 0,
            pre_roll: VecDeque::with_capacity(PRE_ROLL_FRAMES),
            onset_frames: Vec::with_capacity(ONSET_CONFIRM_FRAMES),
            pending_overlap: None,
            base_offset_ms: 0,
        }
    }

    pub fn with_offset_ms(mut self, offset_ms: i64) -> Self {
        self.base_offset_ms = offset_ms.max(0);
        self
    }

    pub fn skip_paused(&mut self, sample_count: usize) {
        self.pending.clear();
        self.in_speech = false;
        self.hangover = 0;
        self.soft_pause_frames = 0;
        self.soft_dip_frames = 0;
        self.silence_frames = 0;
        self.chunk.clear();
        self.chunk_overlap_ms = 0;
        self.chunk_energy_sum = 0.0;
        self.chunk_frame_count = 0;
        self.pre_roll.clear();
        self.onset_frames.clear();
        self.pending_overlap = None;
        self.vad.reset();
        self.seen += sample_count as u64;
    }

    /// Own Silero session for this channel. Capture feeds it 16 kHz mono.
    #[allow(dead_code)]
    pub fn silero(channel: &'static str, model_path: &Path) -> Result<Self> {
        Ok(Self::new(channel, Box::new(SileroSpeech::new(model_path)?)))
    }

    /// Peak-energy cuts for meeting tests without VAD weights.
    pub(crate) fn energy(channel: &'static str) -> Self {
        Self::new(channel, Box::new(EnergySpeech))
    }

    pub fn push(&mut self, samples: &[f32]) -> Vec<FinishedChunk> {
        self.pending.extend_from_slice(samples);
        let mut done = Vec::new();
        let mut frame = [0.0f32; FRAME_SAMPLES];
        while self.pending.len() >= FRAME_SAMPLES {
            frame.copy_from_slice(&self.pending[..FRAME_SAMPLES]);
            self.pending.drain(..FRAME_SAMPLES);
            if let Some(chunk) = self.take_frame(&frame) {
                done.push(chunk);
            }
        }
        done
    }

    /// Close an open chunk at stop, without waiting out the hangover.
    pub fn finish(&mut self) -> Option<FinishedChunk> {
        self.pending_overlap = None;
        self.pre_roll.clear();
        self.onset_frames.clear();
        if self.in_speech && !self.pending.is_empty() {
            let tail = std::mem::take(&mut self.pending);
            self.seen += tail.len() as u64;
            self.chunk.extend(tail);
        } else {
            self.seen += self.pending.len() as u64;
            self.pending.clear();
        }
        if !self.in_speech || self.chunk.is_empty() {
            return None;
        }
        let done = self.emit();
        self.reset_active_chunk(0);
        done
    }

    fn push_pre_roll(&mut self, frame: [f32; FRAME_SAMPLES]) {
        if self.pre_roll.len() == PRE_ROLL_FRAMES {
            self.pre_roll.pop_front();
        }
        self.pre_roll.push_back(frame);
    }

    fn reset_active_chunk(&mut self, silence_frames: usize) {
        self.in_speech = false;
        self.hangover = 0;
        self.soft_pause_frames = 0;
        self.soft_dip_frames = 0;
        self.chunk_overlap_ms = 0;
        self.chunk_energy_sum = 0.0;
        self.chunk_frame_count = 0;
        self.pre_roll.clear();
        self.onset_frames.clear();
        self.silence_frames = silence_frames;
    }

    fn seed_energy_from_samples(&mut self, samples: &[f32]) {
        self.chunk_energy_sum = 0.0;
        self.chunk_frame_count = 0;
        for slice in samples.chunks_exact(FRAME_SAMPLES) {
            self.chunk_energy_sum += frame_mean_square(slice);
            self.chunk_frame_count += 1;
        }
    }

    fn take_frame(&mut self, frame: &[f32; FRAME_SAMPLES]) -> Option<FinishedChunk> {
        let speech = self.vad.is_speech_frame(frame);
        if !self.in_speech {
            if let Some(mut ov) = self.pending_overlap.take() {
                if speech {
                    self.chunk_start = ov.start_sample;
                    self.chunk = ov.samples;
                    self.chunk_overlap_ms = OVERLAP_MS;
                    self.in_speech = true;
                    self.hangover = HANGOVER_FRAMES;
                    self.soft_pause_frames = 0;
                    self.silence_frames = 0;
                    self.pre_roll.clear();
                    self.onset_frames.clear();
                    let snapshot = self.chunk.clone();
                    self.seed_energy_from_samples(&snapshot);
                    // Fall through to append the current speech frame below.
                } else {
                    ov.silence_left = ov.silence_left.saturating_sub(1);
                    if ov.silence_left > 0 {
                        ov.samples.extend_from_slice(frame);
                        self.pending_overlap = Some(ov);
                    } else {
                        // Speaker stopped at the 30 s cap; discard overlap without emitting a silence chunk.
                        self.push_pre_roll(*frame);
                    }
                    self.seen += FRAME_SAMPLES as u64;
                    self.silence_frames += 1;
                    if self.silence_frames == SILENCE_RESET_FRAMES {
                        self.vad.reset();
                    }
                    return None;
                }
            } else {
                if !speech {
                    if !self.onset_frames.is_empty() {
                        let cancelled = std::mem::take(&mut self.onset_frames);
                        for prev in cancelled {
                            self.push_pre_roll(prev);
                        }
                    }
                    self.push_pre_roll(*frame);
                    self.seen += FRAME_SAMPLES as u64;
                    self.silence_frames += 1;
                    if self.silence_frames == SILENCE_RESET_FRAMES {
                        self.vad.reset();
                    }
                    return None;
                }

                self.silence_frames = 0;
                self.onset_frames.push(*frame);
                if self.onset_frames.len() < ONSET_CONFIRM_FRAMES {
                    self.seen += FRAME_SAMPLES as u64;
                    return None;
                }

                // Onset confirmed: prepend buffered pre-roll + onset frames.
                self.seen += FRAME_SAMPLES as u64;
                let total_frames = self.pre_roll.len() + self.onset_frames.len();
                let total_samples = (total_frames * FRAME_SAMPLES) as u64;
                self.chunk_start = self.seen.saturating_sub(total_samples);
                self.chunk.clear();
                self.chunk.reserve(total_samples as usize);
                self.chunk_energy_sum = 0.0;
                self.chunk_frame_count = 0;
                while let Some(pre) = self.pre_roll.pop_front() {
                    self.chunk.extend_from_slice(&pre);
                }
                let confirmed = std::mem::take(&mut self.onset_frames);
                for onset in confirmed {
                    self.chunk_energy_sum += frame_mean_square(&onset);
                    self.chunk_frame_count += 1;
                    self.chunk.extend_from_slice(&onset);
                }
                self.in_speech = true;
                self.hangover = HANGOVER_FRAMES;
                self.soft_pause_frames = 0;
                self.chunk_overlap_ms = 0;
                return None;
            }
        }

        self.chunk.extend_from_slice(frame);
        self.seen += FRAME_SAMPLES as u64;
        let frame_msq = frame_mean_square(frame);
        let prev_rms = if self.chunk_frame_count > 0 {
            (self.chunk_energy_sum / self.chunk_frame_count as f64).sqrt() as f32
        } else {
            0.0
        };
        let frame_rms = frame_msq.sqrt() as f32;
        self.chunk_energy_sum += frame_msq;
        self.chunk_frame_count += 1;

        if speech {
            self.hangover = HANGOVER_FRAMES;
            self.soft_pause_frames = 0;
        } else {
            self.hangover = self.hangover.saturating_sub(1);
            if self.chunk.len() >= SOFT_SPLIT_SAMPLES {
                self.soft_pause_frames += 1;
            }
        }

        let hit_silence = !speech && self.hangover == 0;
        if hit_silence {
            let done = self.emit();
            self.reset_active_chunk(HANGOVER_FRAMES);
            return done;
        }

        // Soft split window [25 s .. 30 s]: cut on a brief pause (>= 90 ms) or sustained RMS dip
        // (>= 60 ms) so long monologues break cleanly between words without mid-consonant chops.
        if self.chunk.len() >= SOFT_SPLIT_SAMPLES && self.chunk.len() < MAX_CHUNK_SAMPLES {
            let hit_soft_pause = !speech && self.soft_pause_frames >= SOFT_SPLIT_PAUSE_FRAMES;
            if self.chunk_frame_count > 10
                && prev_rms > 0.01
                && frame_rms < SOFT_SPLIT_DIP_RATIO * prev_rms
            {
                self.soft_dip_frames += 1;
            } else {
                self.soft_dip_frames = 0;
            }
            let hit_rms_dip = self.soft_dip_frames >= SOFT_SPLIT_DIP_FRAMES;
            if hit_soft_pause || hit_rms_dip {
                let silence_so_far = if hit_soft_pause {
                    self.soft_pause_frames
                } else {
                    0
                };
                let done = self.emit();
                self.reset_active_chunk(silence_so_far);
                return done;
            }
        }

        // Hard cap at 30 s: preserve the trailing 1.5 s overlap for immediate continuation
        // if the speaker keeps talking, without emitting a trailing silence chunk if they stop.
        if self.chunk.len() >= MAX_CHUNK_SAMPLES {
            let keep = self.chunk.len().min(OVERLAP_SAMPLES);
            let tail_start = self.chunk.len() - keep;
            let overlap_samples = self.chunk[tail_start..].to_vec();
            let overlap_start = self.seen.saturating_sub(keep as u64);
            let done = self.emit();
            self.reset_active_chunk(0);
            self.pending_overlap = Some(PendingOverlap {
                start_sample: overlap_start,
                samples: overlap_samples,
                silence_left: SOFT_SPLIT_PAUSE_FRAMES,
            });
            return done;
        }

        None
    }

    fn emit(&mut self) -> Option<FinishedChunk> {
        if self.chunk.is_empty() {
            return None;
        }
        let samples = std::mem::take(&mut self.chunk);
        let end = self.chunk_start + samples.len() as u64;
        Some(FinishedChunk {
            channel: self.channel,
            start_ms: self.base_offset_ms + ms(self.chunk_start),
            end_ms: self.base_offset_ms + ms(end),
            samples,
            overlap_ms: self.chunk_overlap_ms,
        })
    }
}

/// Transcribe one chunk under the meeting lock and store the raw text.
/// Meeting text does not go through `post_process_transcription`.
/// The segment is stored even when the engine check afterwards fails.
/// A chunk the engine never freed is not stored, so it is logged here instead
/// of vanishing: the agent that fed it decides whether to retry. Rows already
/// written for earlier chunks are never touched.
pub fn commit_chunk<R: tauri::Runtime>(
    tm: &TranscriptionManager<R>,
    store: &MeetingsStore,
    meeting_id: i64,
    chunk: FinishedChunk,
) -> Result<String> {
    let text = match tm.transcribe_meeting_chunk(chunk.samples) {
        Ok(text) => text,
        Err(err) => {
            warn!(
                "meeting chunk {}..{} ms on {} was not stored: {err}",
                chunk.start_ms, chunk.end_ms, chunk.channel
            );
            return Err(err);
        }
    };
    let channel = MeetingChannel::from_label(chunk.channel)
        .ok_or_else(|| anyhow!("unknown meeting channel"))?;
    store.insert_segment(meeting_id, chunk.start_ms, chunk.end_ms, channel, &text)?;
    if !tm.is_engine_available() {
        return Err(anyhow!("engine still out after a meeting chunk"));
    }
    Ok(text)
}

/// Every downloaded speech model is Voxtral, so Start names that model and
/// records nothing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeetingStartRefusal {
    OnlyVoxtral { model_id: String },
}

impl std::fmt::Display for MeetingStartRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OnlyVoxtral { model_id } => write!(
                f,
                "no long-audio speech model is downloaded (only {model_id})"
            ),
        }
    }
}

#[derive(Debug)]
pub enum BeginMeetingError {
    Refused(MeetingStartRefusal),
    Store(anyhow::Error),
}

/// Speech model to pin. Does not write `selected_model`.
/// `qwen3` rows are not speech models (`is_local_llm_arch` -> not a speech engine).
///
/// `other` answers for a downloaded id the catalog does not know (the ONNX
/// engines `ModelManager::new` registers); production passes
/// `|id| model_manager.get_model_info(id).map(|m| m.engine_type)`.
///
/// Pick order, deterministic: `selected` when it takes long audio, else the
/// first parakeet (catalog GGUF ids before non-catalog ones, ties by
/// `downloaded` order), else the first long-audio id.
pub fn plan_meeting_model(
    selected: &str,
    downloaded: &[String],
    other: &dyn Fn(&str) -> Option<EngineType>,
) -> Result<String, MeetingStartRefusal> {
    let mut speech = Vec::new();
    let mut long_audio = Vec::new();
    let mut catalog_parakeet: Option<String> = None;
    let mut other_parakeet: Option<String> = None;
    for id in downloaded {
        // Catalog rows keep today's rules: every family but `voxtral` is safe
        // for 30 s chunks, and `parakeet` is the preferred family.
        let (is_speech, takes_long_audio, is_parakeet, in_catalog) = match find_model(id) {
            Some(desc) => (
                desc.engine_type.is_speech(),
                desc.family.as_deref() != Some("voxtral"),
                desc.family.as_deref() == Some("parakeet"),
                true,
            ),
            // ponytail: only Parakeet is cleared for 30 s chunks off-catalog.
            // Every other ONNX engine counts as speech but not long-audio until
            // it gets its own long-audio check; add it to this arm after that
            // check exists. `None` from the lookup means not downloaded: skip.
            None => match other(id) {
                Some(engine_type) => {
                    let is_parakeet = matches!(engine_type, EngineType::Parakeet);
                    (engine_type.is_speech(), is_parakeet, is_parakeet, false)
                }
                None => continue,
            },
        };
        if !is_speech {
            continue;
        }
        speech.push(id.clone());
        if !takes_long_audio {
            continue;
        }
        long_audio.push(id.clone());
        if is_parakeet && in_catalog && catalog_parakeet.is_none() {
            catalog_parakeet = Some(id.clone());
        } else if is_parakeet && !in_catalog && other_parakeet.is_none() {
            other_parakeet = Some(id.clone());
        }
    }
    if long_audio.is_empty() {
        let model_id = speech
            .into_iter()
            .next()
            .unwrap_or_else(|| selected.to_string());
        return Err(MeetingStartRefusal::OnlyVoxtral { model_id });
    }
    if long_audio.iter().any(|id| id == selected) {
        return Ok(selected.to_string());
    }
    if let Some(id) = catalog_parakeet.or(other_parakeet) {
        return Ok(id);
    }
    Ok(long_audio.remove(0))
}

/// Start. Refusal happens before any audio and before a meeting row.
pub fn begin_meeting(
    store: &MeetingsStore,
    selected: &str,
    downloaded: &[String],
    title: &str,
    other: &dyn Fn(&str) -> Option<EngineType>,
) -> Result<i64, BeginMeetingError> {
    let model_id =
        plan_meeting_model(selected, downloaded, other).map_err(BeginMeetingError::Refused)?;
    let id = store
        .start_meeting(title, &model_id)
        .map_err(BeginMeetingError::Store)?;
    set_meeting_active(true);
    Ok(id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::actions::POST_PROCESS_CALLS;
    use crate::managers::meetings::test_lock;
    use crate::managers::model::{builtin_models, EngineType};
    use crate::managers::transcription::DICTATION_LOAD_KICKOFFS;
    use crate::settings::{get_settings, update_settings, ModelUnloadTimeout};
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Barrier};
    use std::thread;

    const VOXTRAL: &str = "handy-computer/Voxtral-Mini-4B-Realtime-2602-gguf";
    const PARAKEET: &str = "handy-computer/parakeet-tdt-0.6b-v3-gguf";
    const QWEN: &str = "Qwen/Qwen3-4B-GGUF";
    const CANARY: &str = "handy-computer/canary-180m-flash-gguf";
    const CANARY_FILE: &str = "canary-180m-flash-Q8_0.gguf";
    const PARAKEET_V3: &str = "parakeet-tdt-0.6b-v3";
    const PARAKEET_V3_DIR: &str = "parakeet-tdt-0.6b-v3-int8";

    /// What `test_app()` produces, so the live fixture helper can hand it to a
    /// closure without repeating the runtime type at every call site.
    type TestManager = TranscriptionManager<tauri::test::MockRuntime>;

    struct ResetMeeting;
    impl Drop for ResetMeeting {
        fn drop(&mut self) {
            set_meeting_active(false);
        }
    }

    fn test_app() -> tauri::App<tauri::test::MockRuntime> {
        tauri::test::mock_builder()
            .plugin(tauri_plugin_store::Builder::default().build())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app")
    }

    fn frame(speech: bool) -> Vec<f32> {
        if speech {
            vec![0.5; FRAME_SAMPLES]
        } else {
            vec![0.0; FRAME_SAMPLES]
        }
    }

    /// Speech, a silence longer than the hangover, speech, then silence that
    /// closes the second chunk.
    fn speech_silence_speech() -> Vec<f32> {
        let mut samples = Vec::new();
        for _ in 0..20 {
            samples.extend(frame(true));
        }
        for _ in 0..40 {
            samples.extend(frame(false));
        }
        for _ in 0..20 {
            samples.extend(frame(true));
        }
        for _ in 0..20 {
            samples.extend(frame(false));
        }
        samples
    }

    fn collect(chunker: &mut ChannelChunker, samples: &[f32]) -> Vec<FinishedChunk> {
        let mut chunks = chunker.push(samples);
        if let Some(tail) = chunker.finish() {
            chunks.push(tail);
        }
        chunks
    }

    /// `other` for the planner: the built-in non-catalog table, by id.
    fn builtin_lookup() -> impl Fn(&str) -> Option<EngineType> {
        let models = builtin_models();
        move |id| {
            models
                .iter()
                .find(|model| model.id == id)
                .map(|model| model.engine_type.clone())
        }
    }

    #[test]
    fn speech_silence_speech_yields_two_segments() {
        let _lock = test_lock();
        let _reset = ResetMeeting;
        let app = test_app();
        let tm = TranscriptionManager::new_for_test(app.handle().clone());
        tm.install_fake_engine(PARAKEET);
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let meeting_id = store.start_meeting("Standup", PARAKEET).unwrap();
        let audio = speech_silence_speech();

        let mut me = ChannelChunker::new(CHANNEL_ME, Box::new(EnergySpeech));
        let me_chunks = collect(&mut me, &audio);
        assert_eq!(me_chunks.len(), 2, "me channel did not cut on silence");
        assert_eq!(me_chunks[0].start_ms, 0);
        assert_eq!(me_chunks[0].end_ms, 1050);
        // Second burst starts at 1800 ms; 450 ms pre-roll begins the chunk at 1350 ms.
        assert_eq!(me_chunks[1].start_ms, 1350);
        assert!(me_chunks[1].end_ms > me_chunks[1].start_ms);
        for chunk in me_chunks {
            assert_eq!(channel_label(chunk.channel), Some("Me"));
            let text = commit_chunk(&tm, &store, meeting_id, chunk).unwrap();
            assert!(!text.is_empty());
            assert!(tm.is_engine_available());
        }

        let mut others = ChannelChunker::new(CHANNEL_OTHERS, Box::new(EnergySpeech));
        let others_chunks = collect(&mut others, &audio);
        assert_eq!(
            others_chunks.len(),
            2,
            "others channel did not cut on silence"
        );
        for chunk in others_chunks {
            assert_eq!(channel_label(chunk.channel), Some("Others"));
            commit_chunk(&tm, &store, meeting_id, chunk).unwrap();
            assert!(tm.is_engine_available());
        }

        let rows = store.segments(meeting_id).unwrap();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows.iter().filter(|row| row.channel == "me").count(), 2);
        assert_eq!(rows.iter().filter(|row| row.channel == "others").count(), 2);
        assert!(rows.iter().all(|row| row.end_ms > row.start_ms));
        assert!(rows.iter().all(|row| !row.text.is_empty()));
    }

    /// A cut on the cap frame must not leave a chunk holding only hangover
    /// silence. The next speech frame opens the next chunk on its own.
    #[test]
    fn cap_cut_on_last_speech_frame_leaves_no_silence_chunk() {
        let mut audio = vec![0.5_f32; MAX_CHUNK_SAMPLES];
        audio.resize(audio.len() + 2 * SAMPLE_RATE as usize, 0.0);
        let mut chunker = ChannelChunker::new(CHANNEL_ME, Box::new(EnergySpeech));
        let chunks = collect(&mut chunker, &audio);
        assert_eq!(
            chunks.len(),
            1,
            "a silence-only chunk came out after the cap"
        );
        assert!(chunks[0].samples.len() >= MAX_CHUNK_SAMPLES);
    }

    /// Live fixture shared by the ignored live tests: `say` -> `afconvert` ->
    /// the Silero chunker -> the engine `install` loads -> one `meeting_lock`
    /// pass. `start` opens the meeting row, so the planner is what pins the
    /// model. Returns the model id that row was started with.
    fn run_live_fixture(
        install: impl FnOnce(&TestManager) -> anyhow::Result<()>,
        start: impl FnOnce(&MeetingsStore) -> i64,
    ) -> String {
        let _lock = test_lock();
        let _reset = ResetMeeting;
        let app = test_app();

        let dir = std::env::temp_dir().join(format!(
            "coco-live-chunker-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock is before the epoch")
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).expect("create the fixture dir");
        struct FixtureDir(std::path::PathBuf);
        impl Drop for FixtureDir {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _fixture = FixtureDir(dir.clone());

        let aiff = dir.join("fixture.aiff");
        let wav = dir.join("fixture.wav");
        let said = std::process::Command::new("say")
            .arg("-o")
            .arg(&aiff)
            .arg("The quarterly budget review starts on Monday morning")
            .status()
            .expect("run say");
        assert!(said.success(), "say failed: {said}");
        let converted = std::process::Command::new("afconvert")
            .args(["-f", "WAVE", "-d", "LEI16@16000", "-c", "1"])
            .arg(&aiff)
            .arg(&wav)
            .status()
            .expect("run afconvert");
        assert!(converted.success(), "afconvert failed: {converted}");

        let speech =
            crate::audio_toolkit::read_wav_samples(&wav).expect("read the 16 kHz fixture wav");
        let mut audio = vec![0.0_f32; SAMPLE_RATE as usize];
        audio.extend(speech);
        audio.resize(audio.len() + 2 * SAMPLE_RATE as usize, 0.0);

        let silero = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("resources/models/silero_vad_v4.onnx");
        let mut chunker =
            ChannelChunker::silero(CHANNEL_ME, &silero).expect("build the silero chunker");
        let mut chunks = Vec::new();
        for slice in audio.chunks(FRAME_SAMPLES) {
            chunks.extend(chunker.push(slice));
        }
        if let Some(tail) = chunker.finish() {
            chunks.push(tail);
        }
        assert!(!chunks.is_empty(), "the chunker produced no finished chunk");

        let tm = TranscriptionManager::new_for_test(app.handle().clone());
        install(&tm).expect("load the engine at the given path");

        // The meeting row is where the planned model lands, so it is what
        // "pinned" means for a live run.
        let store_dir = tempfile::tempdir().expect("create the meeting store dir");
        let store = MeetingsStore::open(store_dir.path()).expect("open the meeting store");
        let meeting_id = start(&store);
        let pinned = store
            .meeting(meeting_id)
            .expect("read the meeting")
            .model_id;

        let mut texts = Vec::new();
        for chunk in chunks {
            assert_eq!(chunk.channel, CHANNEL_ME);
            texts.push(
                tm.transcribe_meeting_chunk(chunk.samples)
                    .expect("transcribe a meeting chunk"),
            );
        }
        let joined = texts.join(" ").to_lowercase();
        for word in ["budget", "review", "monday"] {
            assert!(joined.contains(word), "missing '{word}' in: {joined}");
        }
        assert!(
            tm.is_engine_available(),
            "the meeting lock did not release the engine"
        );
        pinned
    }

    #[test]
    #[ignore = "live: needs macOS say/afconvert and an installed speech model"]
    fn live_chunker_transcribes_fixture() {
        let snapshots = std::env::var("HOME")
            .map(std::path::PathBuf::from)
            .expect("HOME is set")
            .join(".cache/huggingface/hub")
            .join(format!("models--{}/snapshots", CANARY.replace('/', "--")));
        let model_path = std::fs::read_dir(&snapshots)
            .ok()
            .and_then(|entries| {
                entries
                    .filter_map(|entry| entry.ok())
                    .map(|entry| entry.path().join(CANARY_FILE))
                    .find(|path| path.is_file())
            })
            .unwrap_or_else(|| {
                panic!(
                    "missing {CANARY_FILE} under {}; download the model first",
                    snapshots.display()
                )
            });

        run_live_fixture(
            |tm| tm.install_engine_from_path_for_test(CANARY, &model_path),
            |store| {
                store
                    .start_meeting("Live fixture", CANARY)
                    .expect("start the meeting")
            },
        );
    }

    /// The ONNX Parakeet V3 engine, read straight from its installed directory.
    /// The model dir is only read; nothing in it is written, moved or deleted.
    #[test]
    #[ignore = "live: needs macOS say/afconvert and the installed Parakeet V3 model"]
    fn live_chunker_transcribes_fixture_parakeet_v3() {
        let dir = std::env::var("COCO_TEST_PARAKEET_V3_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| {
                let home = std::env::var("HOME").expect("HOME is set");
                std::path::PathBuf::from(home)
                    .join("Library/Application Support/com.cocoresearch.cocovoice/models")
                    .join(PARAKEET_V3_DIR)
            });
        if !dir.is_dir() {
            panic!(
                "missing the Parakeet V3 model under {}; install it first or set \
                 COCO_TEST_PARAKEET_V3_DIR",
                dir.display()
            );
        }

        let lookup = builtin_lookup();
        let pinned = run_live_fixture(
            |tm| tm.install_engine_with_type_for_test(PARAKEET_V3, EngineType::Parakeet, &dir),
            |store| {
                let downloaded = [PARAKEET_V3.to_string()];
                begin_meeting(store, "", &downloaded, "Live fixture", &lookup)
                    .expect("start the meeting through the planner")
            },
        );
        assert_eq!(pinned, PARAKEET_V3, "the meeting pinned a different model");
    }

    #[test]
    fn planner_pins_onnx_parakeet_v3_when_it_is_the_only_download() {
        let lookup = builtin_lookup();
        let downloaded = vec![PARAKEET_V3.to_string()];
        let pinned = plan_meeting_model("", &downloaded, &lookup).unwrap();
        assert_eq!(pinned, PARAKEET_V3);
    }

    #[test]
    fn planner_prefers_gguf_parakeet_over_onnx_when_both_downloaded() {
        let lookup = builtin_lookup();
        // The ONNX id comes first, so picking the catalog id proves the order is
        // not simply `downloaded` order.
        let downloaded = vec![PARAKEET_V3.to_string(), PARAKEET.to_string()];
        let pinned = plan_meeting_model(VOXTRAL, &downloaded, &lookup).unwrap();
        assert_eq!(pinned, PARAKEET);

        let pinned = plan_meeting_model(PARAKEET_V3, &downloaded, &lookup).unwrap();
        assert_eq!(pinned, PARAKEET_V3);
    }

    #[test]
    fn planner_refuses_when_nothing_is_downloaded() {
        let lookup = builtin_lookup();
        let downloaded: Vec<String> = Vec::new();
        let err = plan_meeting_model(VOXTRAL, &downloaded, &lookup).unwrap_err();
        assert_eq!(
            err,
            MeetingStartRefusal::OnlyVoxtral {
                model_id: VOXTRAL.to_string()
            }
        );
    }

    /// Reads this Mac's installed models. Read only: nothing in that directory
    /// is written, moved or deleted. Catalog GGUFs live in the Hugging Face
    /// cache, not this directory, so they are not counted here.
    #[test]
    #[ignore = "live: reads this Mac's installed models, read only"]
    fn planner_picks_on_this_macs_installed_models() {
        let dir = std::env::var("COCO_TEST_MODELS_DIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| {
                let home = std::env::var("HOME").expect("HOME is set");
                std::path::PathBuf::from(home)
                    .join("Library/Application Support/com.cocoresearch.cocovoice/models")
            });
        let downloaded: Vec<String> = builtin_models()
            .into_iter()
            .filter(|model| dir.join(model.filename.as_str()).exists())
            .map(|model| model.id)
            .collect();
        let lookup = builtin_lookup();
        let picked = match plan_meeting_model("", &downloaded, &lookup) {
            Ok(id) => id,
            Err(refusal) => format!("refused: {refusal}"),
        };
        println!("downloaded={} picked={}", downloaded.join(", "), picked);
        if dir.join(PARAKEET_V3_DIR).exists() {
            assert_eq!(
                picked, PARAKEET_V3,
                "the planner did not pick the installed ONNX Parakeet"
            );
        }
    }

    #[test]
    fn meeting_pin_does_not_change_selected_model() {
        let _lock = test_lock();
        let _reset = ResetMeeting;
        let app = test_app();
        let selected = VOXTRAL.to_string();
        update_settings(app.handle(), |settings| {
            settings.selected_model = selected.clone();
        });
        let downloaded = vec![VOXTRAL.to_string(), PARAKEET.to_string(), QWEN.to_string()];
        let pinned = plan_meeting_model(&selected, &downloaded, &|_| None).unwrap();
        assert_eq!(pinned, PARAKEET);
        assert_eq!(get_settings(app.handle()).selected_model, selected);

        let tm = TranscriptionManager::new_for_test(app.handle().clone());
        tm.install_fake_engine(&pinned);
        let current = tm.get_current_model();
        assert_eq!(current.as_deref(), Some(PARAKEET));
        tm.pin_meeting_model(&pinned);
        DICTATION_LOAD_KICKOFFS.store(0, Ordering::SeqCst);
        tm.initiate_model_load();
        assert_eq!(tm.get_current_model(), current);
        assert_eq!(get_settings(app.handle()).selected_model, selected);
        assert_eq!(DICTATION_LOAD_KICKOFFS.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn meeting_lock_serialises_engine_use() {
        let _lock = test_lock();
        let _reset = ResetMeeting;
        let app = test_app();
        let tm = Arc::new(TranscriptionManager::new_for_test(app.handle().clone()));
        tm.install_fake_engine(PARAKEET);
        let barrier = Arc::new(Barrier::new(3));
        let mut handles = Vec::new();
        for worker in 0..3 {
            let tm = Arc::clone(&tm);
            let barrier = Arc::clone(&barrier);
            handles.push(thread::spawn(move || {
                barrier.wait();
                let audio = vec![0.2_f32; 1600];
                if worker == 2 {
                    tm.transcribe_with_meeting_lock(audio)
                } else {
                    tm.transcribe_meeting_chunk(audio)
                }
            }));
        }
        for handle in handles {
            let result = handle.join().expect("worker panicked");
            match result {
                Ok(text) => assert!(text.starts_with("chunk-"), "{text}"),
                Err(err) => {
                    let message = err.to_string();
                    assert!(
                        !message.contains("Model is not loaded"),
                        "dictation or a chunk saw the engine out: {message}"
                    );
                    assert!(
                        !message.contains("still busy"),
                        "dictation or a chunk saw the engine busy: {message}"
                    );
                    panic!("transcription failed: {message}");
                }
            }
        }
        assert!(tm.is_engine_available());
    }

    #[test]
    fn pinned_model_not_unloaded_during_meeting() {
        let _lock = test_lock();
        let _reset = ResetMeeting;
        let app = test_app();
        let tm = TranscriptionManager::new_for_test(app.handle().clone());
        tm.install_fake_engine(PARAKEET);
        tm.set_test_unload_timeout(Some(ModelUnloadTimeout::Immediately));
        tm.pin_meeting_model(PARAKEET);
        tm.maybe_unload_immediately("meeting");
        tm.poll_idle_unload();
        assert!(tm.is_model_loaded());
        assert!(tm.is_engine_available());

        tm.clear_meeting_pin();
        tm.maybe_unload_immediately("meeting ended");
        assert!(!tm.is_model_loaded());

        tm.install_fake_engine(PARAKEET);
        tm.set_test_unload_timeout(Some(ModelUnloadTimeout::Min5));
        tm.set_last_activity_for_test(0);
        tm.pin_meeting_model(PARAKEET);
        tm.poll_idle_unload();
        assert!(
            tm.is_model_loaded(),
            "idle watcher unloaded the pinned model"
        );
        tm.clear_meeting_pin();
        tm.poll_idle_unload();
        assert!(
            !tm.is_model_loaded(),
            "idle watcher left the model loaded after the meeting"
        );
    }

    #[test]
    fn meeting_text_never_post_processed() {
        let _lock = test_lock();
        let _reset = ResetMeeting;
        let app = test_app();
        let tm = TranscriptionManager::new_for_test(app.handle().clone());
        tm.install_fake_engine(PARAKEET);
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let meeting_id = store.start_meeting("Standup", PARAKEET).unwrap();
        let mut me = ChannelChunker::new(CHANNEL_ME, Box::new(EnergySpeech));
        let mut chunks = collect(&mut me, &speech_silence_speech());
        let chunk = chunks.pop().unwrap();
        let before = POST_PROCESS_CALLS.load(Ordering::SeqCst);
        let text = commit_chunk(&tm, &store, meeting_id, chunk).unwrap();
        assert_eq!(POST_PROCESS_CALLS.load(Ordering::SeqCst), before);
        let rows = store.segments(meeting_id).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].text, text);
        assert_eq!(rows[0].channel, CHANNEL_ME);
    }

    /// A chunk that arrives while a live stream holds the engine lease must
    /// wait for the lease instead of being dropped, and its text must reach
    /// the meeting transcript.
    #[test]
    fn stream_lease_vs_meeting_chunk() {
        use std::sync::mpsc;
        use std::time::Duration;

        let _lock = test_lock();
        let _reset = ResetMeeting;
        let app = test_app();
        let tm = Arc::new(TranscriptionManager::new_for_test(app.handle().clone()));
        tm.pin_meeting_model(PARAKEET);
        tm.lease_engine_for_test(PARAKEET);
        assert!(
            !tm.is_engine_available(),
            "the simulated stream lease did not take the engine"
        );

        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let meeting_id = store.start_meeting("Standup", PARAKEET).unwrap();
        let mut me = ChannelChunker::new(CHANNEL_ME, Box::new(EnergySpeech));
        let mut chunks = collect(&mut me, &speech_silence_speech());
        let chunk = chunks.pop().expect("no chunk to submit");

        let (tx, rx) = mpsc::channel();
        let worker = {
            let tm = Arc::clone(&tm);
            let store = store;
            thread::spawn(move || {
                let result = commit_chunk(&tm, &store, meeting_id, chunk);
                let rows = store.segments(meeting_id).unwrap_or_default();
                let _ = tx.send(result.map(|text| (text, rows)).map_err(|e| e.to_string()));
            })
        };

        // The live stream finishes and releases the lease shortly after the
        // chunk arrives, so a correct chunker waits instead of dropping it.
        thread::sleep(Duration::from_millis(200));
        tm.release_engine_lease_for_test(PARAKEET);

        let received = rx.recv_timeout(Duration::from_secs(5));
        let Ok(outcome) = received else {
            panic!("the chunk never returned after the lease was released: {received:?}");
        };
        let _ = worker.join();
        let (text, rows) = match outcome {
            Ok(value) => value,
            Err(err) => panic!("the chunk was dropped while the stream held the lease: {err}"),
        };
        assert!(!text.is_empty());
        assert_eq!(
            rows.len(),
            1,
            "the chunk left a hole in the meeting transcript"
        );
        assert_eq!(rows[0].text, text);
        assert_eq!(rows[0].channel, CHANNEL_ME);
        assert!(tm.is_engine_available());
    }

    /// A lease that outlives one wait round must not drop the chunk: the wait
    /// repeats while the meeting is active, then the chunk lands.
    #[test]
    fn meeting_chunk_outlasts_a_stream_lease_longer_than_the_wait() {
        use std::sync::mpsc;
        use std::time::Duration;

        let _lock = test_lock();
        let _reset = ResetMeeting;
        let app = test_app();
        let tm = Arc::new(TranscriptionManager::new_for_test(app.handle().clone()));
        tm.pin_meeting_model(PARAKEET);
        tm.lease_engine_for_test(PARAKEET);
        assert!(
            !tm.is_engine_available(),
            "the simulated stream lease did not take the engine"
        );

        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let meeting_id = store.start_meeting("Standup", PARAKEET).unwrap();
        let mut me = ChannelChunker::new(CHANNEL_ME, Box::new(EnergySpeech));
        let mut chunks = collect(&mut me, &speech_silence_speech());
        let chunk = chunks.pop().expect("no chunk to submit");

        let (tx, rx) = mpsc::channel();
        let worker = {
            let tm = Arc::clone(&tm);
            let store = store;
            thread::spawn(move || {
                let result = commit_chunk(&tm, &store, meeting_id, chunk);
                let rows = store.segments(meeting_id).unwrap_or_default();
                let _ = tx.send(result.map(|text| (text, rows)).map_err(|e| e.to_string()));
            })
        };

        // Longer than the test wait bound (100 ms), so the first round times
        // out and the chunk has to wait again.
        thread::sleep(Duration::from_millis(500));
        tm.release_engine_lease_for_test(PARAKEET);

        let received = rx.recv_timeout(Duration::from_secs(5));
        let Ok(outcome) = received else {
            panic!("the chunk never returned after the lease was released: {received:?}");
        };
        let _ = worker.join();
        let (text, rows) = match outcome {
            Ok(value) => value,
            Err(err) => panic!("the chunk was dropped while the stream held the lease: {err}"),
        };
        assert!(!text.is_empty());
        assert_eq!(
            rows.len(),
            1,
            "the chunk left a hole in the meeting transcript"
        );
        assert_eq!(rows[0].text, text);
        assert_eq!(rows[0].channel, CHANNEL_ME);
        assert!(tm.is_engine_available());
    }

    /// A stream that re-takes the lease after the chunk's wait must not drop
    /// the chunk.
    #[test]
    fn meeting_chunk_survives_a_stream_retaking_the_lease() {
        use std::sync::mpsc;
        use std::time::Duration;

        let _lock = test_lock();
        let _reset = ResetMeeting;
        let app = test_app();
        let tm = Arc::new(TranscriptionManager::new_for_test(app.handle().clone()));
        tm.pin_meeting_model(PARAKEET);
        tm.install_fake_engine(PARAKEET);
        assert!(
            tm.is_engine_available(),
            "the engine should start available for this test"
        );

        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let meeting_id = store.start_meeting("Standup", PARAKEET).unwrap();
        let mut me = ChannelChunker::new(CHANNEL_ME, Box::new(EnergySpeech));
        let mut chunks = collect(&mut me, &speech_silence_speech());
        let chunk = chunks.pop().expect("no chunk to submit");

        // A stream takes the lease back right after the chunk's lease check,
        // then holds it past one wait round before handing it back.
        tm.set_after_lease_check_hook_for_test(Box::new({
            let tm = Arc::clone(&tm);
            move || {
                tm.lease_engine_for_test(PARAKEET);
                let tm = Arc::clone(&tm);
                let _ = thread::spawn(move || {
                    thread::sleep(Duration::from_millis(300));
                    tm.release_engine_lease_for_test(PARAKEET);
                });
            }
        }));

        let (tx, rx) = mpsc::channel();
        let worker = {
            let tm = Arc::clone(&tm);
            let store = store;
            thread::spawn(move || {
                let result = commit_chunk(&tm, &store, meeting_id, chunk);
                let rows = store.segments(meeting_id).unwrap_or_default();
                let _ = tx.send(result.map(|text| (text, rows)).map_err(|e| e.to_string()));
            })
        };

        let received = rx.recv_timeout(Duration::from_secs(5));
        let Ok(outcome) = received else {
            panic!("the chunk never returned after the lease was released: {received:?}");
        };
        let _ = worker.join();
        let (text, rows) = match outcome {
            Ok(value) => value,
            Err(err) => panic!("the chunk was dropped when the stream re-took the lease: {err}"),
        };
        assert!(!text.is_empty());
        assert_eq!(
            rows.len(),
            1,
            "the chunk left a hole in the meeting transcript"
        );
        assert_eq!(rows[0].text, text);
        assert_eq!(rows[0].channel, CHANNEL_ME);
        assert!(tm.is_engine_available());
    }

    /// A real engine failure while a stream holds the lease is returned, not
    /// retried until the meeting ends.
    #[test]
    fn meeting_chunk_returns_an_engine_failure_during_a_lease() {
        use std::sync::mpsc;
        use std::time::Duration;

        let _lock = test_lock();
        let _reset = ResetMeeting;
        let app = test_app();
        let tm = Arc::new(TranscriptionManager::new_for_test(app.handle().clone()));
        tm.pin_meeting_model(PARAKEET);
        tm.install_fake_engine(PARAKEET);
        assert!(
            tm.is_engine_available(),
            "the engine should start available for this test"
        );

        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let meeting_id = store.start_meeting("Standup", PARAKEET).unwrap();
        let mut me = ChannelChunker::new(CHANNEL_ME, Box::new(EnergySpeech));
        let mut chunks = collect(&mut me, &speech_silence_speech());
        let chunk = chunks.pop().expect("no chunk to submit");

        // The engine fails while a stream takes the lease, as a real stream
        // finishing inference would.
        tm.fail_next_fake_call_under_lease_for_test();

        let (tx, rx) = mpsc::channel();
        let worker = {
            let tm = Arc::clone(&tm);
            let store = store;
            thread::spawn(move || {
                let result =
                    commit_chunk(&tm, &store, meeting_id, chunk).map_err(|e| e.to_string());
                let rows = store.segments(meeting_id).unwrap_or_default();
                let _ = tx.send((result, rows));
            })
        };

        let received = rx.recv_timeout(Duration::from_secs(2));
        let (result, rows) = match received {
            Ok(value) => value,
            Err(recv_err) => {
                set_meeting_active(false);
                tm.release_engine_lease_for_test(PARAKEET);
                let _ = worker.join();
                panic!("the chunk kept retrying a real engine failure: {recv_err:?}");
            }
        };
        tm.release_engine_lease_for_test(PARAKEET);
        let _ = worker.join();
        let err = result.expect_err("the chunk succeeded instead of returning the failure");
        assert!(
            err.contains("fake engine failure"),
            "unexpected error: {err}"
        );
        assert!(
            rows.is_empty(),
            "the chunk stored a row after the engine failed"
        );
    }

    /// A meeting that ends while its chunk waits must stop the wait with an
    /// error instead of storing a row.
    #[test]
    fn meeting_chunk_gives_up_when_the_meeting_ends() {
        use std::sync::mpsc;
        use std::time::Duration;

        let _lock = test_lock();
        let _reset = ResetMeeting;
        let app = test_app();
        let tm = Arc::new(TranscriptionManager::new_for_test(app.handle().clone()));
        set_meeting_active(false);
        tm.lease_engine_for_test(PARAKEET);

        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let meeting_id = store.start_meeting("Standup", PARAKEET).unwrap();
        let mut me = ChannelChunker::new(CHANNEL_ME, Box::new(EnergySpeech));
        let mut chunks = collect(&mut me, &speech_silence_speech());
        let chunk = chunks.pop().expect("no chunk to submit");

        let (tx, rx) = mpsc::channel();
        let worker = {
            let tm = Arc::clone(&tm);
            let store = store;
            thread::spawn(move || {
                let result =
                    commit_chunk(&tm, &store, meeting_id, chunk).map_err(|e| e.to_string());
                let rows = store.segments(meeting_id).unwrap_or_default();
                let _ = tx.send((result, rows));
            })
        };

        let (result, rows) = rx
            .recv_timeout(Duration::from_secs(1))
            .expect("the chunk did not give up within 1 s after the meeting ended");
        let _ = worker.join();
        let err = result.expect_err("the chunk succeeded after the meeting ended");
        assert!(err.contains("meeting ended"), "unexpected error: {err}");
        assert!(
            rows.is_empty(),
            "the chunk stored a row after the meeting ended"
        );
    }

    #[test]
    fn voxtral_only_refuses_start() {
        let _lock = test_lock();
        let _reset = ResetMeeting;
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let downloaded = vec![VOXTRAL.to_string(), QWEN.to_string()];
        let err = begin_meeting(&store, VOXTRAL, &downloaded, "Standup", &|_| None).unwrap_err();
        match err {
            BeginMeetingError::Refused(MeetingStartRefusal::OnlyVoxtral { model_id }) => {
                assert!(
                    model_id.contains("Voxtral-Mini-4B-Realtime-2602"),
                    "{model_id}"
                );
                assert!(err_display_names_model(&model_id));
            }
            BeginMeetingError::Store(message) => panic!("store error: {message}"),
        }
        assert_eq!(store.meeting_count().unwrap(), 0);
        assert!(!crate::managers::meetings::meeting_is_active());
    }

    fn err_display_names_model(model_id: &str) -> bool {
        MeetingStartRefusal::OnlyVoxtral {
            model_id: model_id.to_string(),
        }
        .to_string()
        .contains(model_id)
    }

    #[test]
    fn pre_roll_prepends_450ms_and_rejects_single_frame_onset_blip() {
        // 1. A single speech frame surrounded by silence must be ignored (2-frame onset confirm).
        let mut blip = vec![0.0_f32; 30 * FRAME_SAMPLES];
        blip.extend(vec![0.5_f32; FRAME_SAMPLES]);
        blip.extend(vec![0.0_f32; 30 * FRAME_SAMPLES]);
        let mut chunker = ChannelChunker::new(CHANNEL_ME, Box::new(EnergySpeech));
        assert!(
            collect(&mut chunker, &blip).is_empty(),
            "single-frame blip must not open a chunk"
        );

        // 2. 1.0 s of quiet lead-in (0.05 < ENERGY_THRESHOLD) followed by 1.0 s speech (0.5)
        // must prepend 450 ms (7,200 samples) of raw lead-in PCM and start at 550 ms.
        let mut audio = vec![0.05_f32; SAMPLE_RATE as usize];
        audio.extend(vec![0.5_f32; SAMPLE_RATE as usize]);
        audio.extend(vec![0.0_f32; SAMPLE_RATE as usize]);
        let mut chunker = ChannelChunker::new(CHANNEL_ME, Box::new(EnergySpeech));
        let chunks = collect(&mut chunker, &audio);
        assert_eq!(chunks.len(), 1);
        assert_eq!(chunks[0].overlap_ms, 0);
        // 16_000 samples = 33 full 480-sample frames (15,840) + 160 samples into frame 34;
        // frame 34 has 160 lead-in + 320 speech (triggers EnergySpeech), frame 35 confirms onset,
        // and 15 pre-roll frames (450 ms = 7,200 samples) precede frame 34 -> 15,840 - 7,200 = 8,640 -> 540 ms.
        assert!(
            chunks[0].start_ms <= 550 && chunks[0].start_ms >= 510,
            "expected ~450 ms pre-roll start_ms near 540..550 ms, got {}",
            chunks[0].start_ms
        );
        let pre_roll_samples = PRE_ROLL_FRAMES * FRAME_SAMPLES;
        assert!(
            chunks[0].samples[..pre_roll_samples]
                .iter()
                .all(|&s| (s - 0.05).abs() < 1e-6),
            "pre-roll must preserve unmodified raw lead-in PCM"
        );
    }

    #[test]
    fn silence_reset_calls_vad_reset_after_one_and_a_half_seconds() {
        use std::sync::atomic::AtomicUsize;

        assert_eq!(
            SILENCE_RESET_FRAMES * FRAME_SAMPLES,
            24_000,
            "silence reset window must stay pinned to 1.5 s (24_000 samples at 16 kHz)"
        );

        struct CountingVad {
            resets: Arc<AtomicUsize>,
        }
        impl FrameSpeech for CountingVad {
            fn is_speech_frame(&mut self, frame: &[f32]) -> bool {
                frame.iter().any(|s| s.abs() >= ENERGY_THRESHOLD)
            }
            fn reset(&mut self) {
                self.resets.fetch_add(1, Ordering::SeqCst);
            }
        }

        let resets = Arc::new(AtomicUsize::new(0));
        let mut chunker = ChannelChunker::new(
            CHANNEL_ME,
            Box::new(CountingVad {
                resets: Arc::clone(&resets),
            }),
        );

        // 49 silent frames (1.47 s) -> not yet reset.
        let _ = chunker.push(&vec![0.0_f32; (SILENCE_RESET_FRAMES - 1) * FRAME_SAMPLES]);
        assert_eq!(resets.load(Ordering::SeqCst), 0);

        // 50th silent frame (1.50 s) -> reset triggered once.
        let _ = chunker.push(&vec![0.0_f32; FRAME_SAMPLES]);
        assert_eq!(resets.load(Ordering::SeqCst), 1);

        // Continuing silence does not spam reset.
        let _ = chunker.push(&vec![0.0_f32; 20 * FRAME_SAMPLES]);
        assert_eq!(resets.load(Ordering::SeqCst), 1);

        // Speech followed by another >= 1.5 s of silence resets a second time.
        let mut turn = vec![0.5_f32; 10 * FRAME_SAMPLES];
        turn.extend(vec![0.0_f32; (SILENCE_RESET_FRAMES + 5) * FRAME_SAMPLES]);
        let chunks = chunker.push(&turn);
        assert_eq!(chunks.len(), 1);
        assert_eq!(resets.load(Ordering::SeqCst), 2);

        // skip_paused resets VAD immediately.
        chunker.skip_paused(1_600);
        assert_eq!(resets.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn vad_only_normalizer_boosts_soft_speech_respects_noise_floor_and_leaves_pcm_raw() {
        let mut rms_env = 0.0_f32;
        let mut out = [0.0_f32; FRAME_SAMPLES];

        // Below -55 dBFS room hiss (~0.001) must never be boosted.
        let hiss = [0.001_f32; FRAME_SAMPLES];
        let g_hiss = normalize_frame_for_vad(&hiss, &mut rms_env, &mut out);
        assert_eq!(g_hiss, 1.0);
        assert!((out[0] - 0.001).abs() < 1e-6);

        // Soft -34 dBFS speech (~0.020 RMS) is boosted cleanly toward -20 dBFS without mutating input.
        let soft = [0.020_f32; FRAME_SAMPLES];
        let g_soft = normalize_frame_for_vad(&soft, &mut rms_env, &mut out);
        assert!(
            (4.5..=VAD_MAX_GAIN).contains(&g_soft),
            "expected ~5x boost for -34 dBFS speech, got {g_soft}"
        );
        assert!(
            (soft[0] - 0.020).abs() < 1e-6,
            "input PCM must stay untouched"
        );

        // Loud -16 dBFS (0.16) followed immediately by soft -34 dBFS (0.020) recovers boost quickly.
        let loud = [0.16_f32; FRAME_SAMPLES];
        for _ in 0..15 {
            normalize_frame_for_vad(&loud, &mut rms_env, &mut out);
        }
        let mut g_after = 1.0_f32;
        for _ in 0..10 {
            g_after = normalize_frame_for_vad(&soft, &mut rms_env, &mut out);
        }
        assert!(
            g_after >= 3.5,
            "VAD-only gain must recover quickly on loud->soft transition, got {g_after}"
        );

        // Very soft -46 dBFS (0.005) respects +18 dB max gain ceiling.
        let mut env2 = 0.0_f32;
        let very_soft = [0.005_f32; FRAME_SAMPLES];
        let g_cap = normalize_frame_for_vad(&very_soft, &mut env2, &mut out);
        assert!(
            (g_cap - VAD_MAX_GAIN).abs() < 1e-3,
            "gain must clamp at +18 dB ({VAD_MAX_GAIN}), got {g_cap}"
        );
    }

    #[test]
    fn soft_split_breaks_long_monologue_inside_25_to_30s_on_brief_pause_and_rms_dip() {
        // 1. Brief 90 ms pause at 26 s inside [25 s .. 30 s] triggers soft split with overlap_ms=0.
        let mut audio_pause = vec![0.5_f32; 26 * SAMPLE_RATE as usize];
        audio_pause.extend(vec![0.0_f32; SOFT_SPLIT_PAUSE_FRAMES * FRAME_SAMPLES]);
        audio_pause.extend(vec![0.5_f32; 4 * SAMPLE_RATE as usize]);
        audio_pause.extend(vec![0.0_f32; SAMPLE_RATE as usize]);
        let mut chunker = ChannelChunker::new(CHANNEL_ME, Box::new(EnergySpeech));
        let chunks = collect(&mut chunker, &audio_pause);
        assert_eq!(
            chunks.len(),
            2,
            "expected soft split on 90 ms pause at 26 s"
        );
        assert!(
            chunks[0].end_ms >= 25_000 && chunks[0].end_ms < 27_000,
            "first chunk should cut near 26 s pause, got end_ms={}",
            chunks[0].end_ms
        );
        assert_eq!(chunks[0].overlap_ms, 0);
        assert_eq!(chunks[1].overlap_ms, 0);

        // 2. Local RMS dip (< 0.15 * chunk_rms) at 26 s cuts cleanly without waiting for 30 s.
        struct AlwaysSpeech;
        impl FrameSpeech for AlwaysSpeech {
            fn is_speech_frame(&mut self, _frame: &[f32]) -> bool {
                true
            }
        }
        let frames_26s = (26 * SAMPLE_RATE as usize) / FRAME_SAMPLES;
        let mut audio_dip = vec![0.5_f32; frames_26s * FRAME_SAMPLES];
        audio_dip.extend(vec![0.04_f32; SOFT_SPLIT_DIP_FRAMES * FRAME_SAMPLES]); // 0.04 < 0.15 * 0.5
        audio_dip.extend(vec![0.5_f32; 4 * SAMPLE_RATE as usize]);
        let mut dip_chunker = ChannelChunker::new(CHANNEL_ME, Box::new(AlwaysSpeech));
        let dip_chunks = collect(&mut dip_chunker, &audio_dip);
        assert_eq!(
            dip_chunks.len(),
            2,
            "expected soft split on RMS dip at 26 s"
        );
        assert!(
            dip_chunks[0].end_ms >= 25_000 && dip_chunks[0].end_ms < 27_000,
            "RMS-dip cut should land near 26 s, got end_ms={}",
            dip_chunks[0].end_ms
        );
        assert_eq!(dip_chunks[1].overlap_ms, 0);
    }

    #[test]
    fn hard_30s_cap_preserves_1500ms_overlap_without_dead_gap() {
        // 35 s continuous constant-level speech (no pause, no RMS dip) + 1 s silence.
        let mut audio = vec![0.5_f32; 35 * SAMPLE_RATE as usize];
        audio.extend(vec![0.0_f32; SAMPLE_RATE as usize]);
        let mut chunker = ChannelChunker::new(CHANNEL_ME, Box::new(EnergySpeech));
        let chunks = collect(&mut chunker, &audio);
        assert_eq!(
            chunks.len(),
            2,
            "35 s continuous speech must split into 2 overlapping chunks"
        );
        assert_eq!(chunks[0].start_ms, 0);
        assert_eq!(chunks[0].end_ms, 30_000);
        assert_eq!(chunks[0].overlap_ms, 0);
        assert_eq!(
            chunks[1].start_ms, 28_500,
            "second chunk must start 1.5 s before the 30 s cap"
        );
        assert_eq!(chunks[1].overlap_ms, OVERLAP_MS);
        assert!(chunks[1].end_ms >= 35_000);
        let tail = &chunks[0].samples[chunks[0].samples.len() - OVERLAP_SAMPLES..];
        let head = &chunks[1].samples[..OVERLAP_SAMPLES];
        assert_eq!(
            tail, head,
            "trailing 1.5 s of chunk 0 must match leading 1.5 s of chunk 1"
        );
    }

    #[test]
    fn hard_30s_cap_discards_overlap_when_speaker_stops_for_three_seconds() {
        // 30 s speech, 3 s silence, 1 s later speech, 1 s trailing silence.
        // The 1.5 s pending overlap must expire quickly during the 3 s silence so the
        // later turn opens cleanly near 33 s with overlap_ms == 0.
        let mut audio = vec![0.5_f32; MAX_CHUNK_SAMPLES];
        audio.extend(vec![0.0_f32; 3 * SAMPLE_RATE as usize]);
        audio.extend(vec![0.5_f32; SAMPLE_RATE as usize]);
        audio.extend(vec![0.0_f32; SAMPLE_RATE as usize]);
        let mut chunker = ChannelChunker::new(CHANNEL_ME, Box::new(EnergySpeech));
        let chunks = collect(&mut chunker, &audio);
        assert_eq!(
            chunks.len(),
            2,
            "expected cap chunk plus one clean post-silence chunk"
        );
        assert_eq!(chunks[0].start_ms, 0);
        assert_eq!(chunks[0].end_ms, 30_000);
        assert_eq!(chunks[0].overlap_ms, 0);
        assert_eq!(
            chunks[1].overlap_ms, 0,
            "pending overlap must expire during 3 s silence instead of attaching to later speech"
        );
        assert!(
            chunks[1].start_ms >= 32_000,
            "second chunk must start at the later speech (with pre-roll), got start_ms={}",
            chunks[1].start_ms
        );
    }

    #[test]
    fn finish_while_silent_counts_subframe_pending_for_wav_offset() {
        // Feed 2 full frames + 320 sub-frame silence samples (1_280 samples = 80 ms at 16 kHz),
        // then finish (pause) and skip_paused(0) (resume) before speech.
        // Without advancing `seen` by `pending.len()` in the silent finish() branch, the next
        // chunk starts at 60 ms instead of matching the 80 ms WAV offset.
        let mut chunker = ChannelChunker::new(CHANNEL_ME, Box::new(EnergySpeech));
        let silence_samples = 2 * FRAME_SAMPLES + 320;
        assert_eq!(silence_samples, 1_280);
        let expected_offset_ms = (silence_samples as i64 * 1_000) / SAMPLE_RATE as i64;
        assert_eq!(expected_offset_ms, 80);

        assert!(chunker.push(&vec![0.0_f32; silence_samples]).is_empty());
        assert!(chunker.finish().is_none());
        chunker.skip_paused(0);

        let mut speech_then_silence = vec![0.5_f32; SAMPLE_RATE as usize];
        speech_then_silence.extend(vec![0.0_f32; SAMPLE_RATE as usize]);
        let chunks = collect(&mut chunker, &speech_then_silence);
        assert_eq!(chunks.len(), 1);
        assert_eq!(
            chunks[0].start_ms, expected_offset_ms,
            "post-resume chunk start_ms must match WAV offset ({expected_offset_ms} ms)"
        );
    }
}

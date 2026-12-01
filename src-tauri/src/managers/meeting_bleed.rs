//! Acoustic bleed suppression for dual-track meeting recording (`Me` mic + `Others` system tap).
//!
//! Two complementary layers keep raw `mic.wav` untouched while suppressing laptop-speaker echo
//! from the `Me` transcript track:
//! 1. [`AudioBleedGate`]: per-frame normalized cross-correlation + energy-ratio gate against a
//!    1.0 s far-end (`Others`) reference ring buffer, applied only to the PCM copy fed into `Me`'s
//!    chunker/ASR. Preserves double-talk (`em/ef` rises and coherence drops), headphones
//!    (coherence stays near zero), and solo soft `Me` (`Others` below floor).
//! 2. [`TranscriptBleedFilter`]: `±3 s` token-overlap bleed suppressor handling both `Others`-first
//!    and `Me`-first ASR completion order, plus sentence-boundary edge trimming when a double-talk
//!    chunk carries an echoed leading or trailing sentence from `Others`.

use std::collections::{HashSet, VecDeque};

/// Audio sample rate shared by both meeting capture tracks.
pub const SAMPLE_RATE: usize = 16_000;
/// Boxcar decimation factor (16 kHz -> 4 kHz) for fast causal lag search.
pub const DECIMATION: usize = 4;
/// Analysis frame length at 16 kHz (30 ms, matching `meeting_chunker::FRAME_SAMPLES`).
pub const FRAME_SAMPLES: usize = 480;
/// Analysis frame length on the 4 kHz decimated grid (30 ms = 120 samples).
pub const DEC_FRAME_LEN: usize = FRAME_SAMPLES / DECIMATION;
/// Maximum causal speaker-to-mic acoustic delay searched (250 ms = 1,000 samples at 4 kHz).
pub const MAX_LAG_DEC: usize = (SAMPLE_RATE / DECIMATION) / 4;
/// Coarse lag stride on the 4 kHz grid (2 samples = 0.5 ms), refined to ±1 sample (0.25 ms).
pub const LAG_STEP_DEC: usize = 2;
/// Far-end reference ring capacity on the 4 kHz grid (1.0 s = 4,000 samples).
pub const REF_CAPACITY_DEC: usize = SAMPLE_RATE / DECIMATION;
/// Minimum far-end RMS to treat `Others` as acoustically active (-54 dBFS).
pub const FAR_ACTIVE_RMS: f32 = 0.002;
/// Minimum near-end RMS worth evaluating (-54 dBFS); quieter frames pass unchanged.
pub const MIC_ACTIVE_RMS: f32 = 0.002;
/// Peak normalized cross-correlation required to enter bleed gating.
pub const COHERENCE_ENTER: f32 = 0.52;
/// Lower coherence threshold allowed during short hangover to cover unvoiced echo transitions.
pub const COHERENCE_HOLD: f32 = 0.42;
/// Maximum consecutive 30 ms frames held in bleed state after a high-coherence frame (120 ms).
pub const HOLD_FRAMES: usize = 4;
/// Upper bound on `E_me / E_far(D*)` for bleed gating; higher ratios indicate near-end speech.
pub const ENERGY_RATIO_MAX: f32 = 0.65;

/// Time tolerance (`±3 s`) for matching an overlapping `Others` transcript segment.
pub const BLEED_WINDOW_MS: i64 = 3_000;
/// Tighter overlap tolerance (`±600 ms`) required before suppressing short 1..=3 word `Me` lines.
pub const SHORT_STRICT_MARGIN_MS: i64 = 600;
/// Fraction of normalized `Me` tokens covered by overlapping `Others` segments to drop a `>= 4`-word line.
pub const DROP_OVERLAP_RATIO: f32 = 0.60;
/// Fraction of normalized tokens in a leading/trailing sentence required to trim echoed double-talk edges.
pub const EDGE_CLAUSE_OVERLAP_RATIO: f32 = 0.75;
/// Minimum word count for whole-line fuzzy drop or edge-clause trimming.
pub const MIN_FUZZY_WORDS: usize = 4;
/// Bounded ring capacity for recent segments kept in memory by [`TranscriptBleedFilter`].
pub const MAX_HISTORY_SEGMENTS: usize = 64;

/// Energy + causal coherence gate comparing incoming `Me` mic PCM against the `Others` tap reference.
///
/// Only the copy sent to `Me`'s chunker passes through this gate; `mic.wav` always keeps the raw
/// microphone audio untouched.
pub struct AudioBleedGate {
    far_ref: VecDeque<f32>,
    far_pending: Vec<f32>,
    me_recent_dec: VecDeque<f32>,
    me_pending: Vec<f32>,
    hold_left: usize,
    gated_frames: u64,
    total_frames: u64,
}

impl Default for AudioBleedGate {
    fn default() -> Self {
        Self::new()
    }
}

impl AudioBleedGate {
    pub fn new() -> Self {
        Self {
            far_ref: VecDeque::with_capacity(REF_CAPACITY_DEC),
            far_pending: Vec::with_capacity(DECIMATION),
            me_recent_dec: VecDeque::with_capacity(DEC_FRAME_LEN),
            me_pending: Vec::with_capacity(DECIMATION),
            hold_left: 0,
            gated_frames: 0,
            total_frames: 0,
        }
    }

    /// Clear buffered far-end/near-end history (e.g. on Pause/Resume).
    pub fn reset(&mut self) {
        self.far_ref.clear();
        self.far_pending.clear();
        self.me_recent_dec.clear();
        self.me_pending.clear();
        self.hold_left = 0;
    }

    /// Feed raw 16 kHz `Others` tap samples into the far-end reference ring buffer.
    pub fn push_far(&mut self, samples: &[f32]) {
        push_decimated(
            samples,
            &mut self.far_pending,
            &mut self.far_ref,
            REF_CAPACITY_DEC,
        );
    }

    /// Filter a 16 kHz `Me` mic slice for `Me`'s chunker/ASR.
    ///
    /// Always returns a buffer of the exact same length as `samples` so `Me`'s chunker sample
    /// counter stays sample-accurate with `mic.wav`.
    pub fn filter_me(&mut self, samples: &[f32]) -> Vec<f32> {
        if samples.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(samples.len());
        for chunk in samples.chunks(FRAME_SAMPLES) {
            push_decimated(
                chunk,
                &mut self.me_pending,
                &mut self.me_recent_dec,
                DEC_FRAME_LEN,
            );
            self.total_frames += 1;
            if self.classify_current_window() {
                self.gated_frames += 1;
                out.extend(std::iter::repeat_n(0.0_f32, chunk.len()));
            } else {
                out.extend_from_slice(chunk);
            }
        }
        out
    }

    /// Count of evaluated chunks suppressed by the bleed gate (diagnostics / tests).
    #[allow(dead_code)]
    pub fn gated_frames(&self) -> u64 {
        self.gated_frames
    }

    /// Total evaluated chunks passed through [`Self::filter_me`].
    #[allow(dead_code)]
    pub fn total_frames(&self) -> u64 {
        self.total_frames
    }

    fn classify_current_window(&mut self) -> bool {
        if self.me_recent_dec.len() < DEC_FRAME_LEN || self.far_ref.len() < DEC_FRAME_LEN {
            self.hold_left = 0;
            return false;
        }

        let mut me_win = [0.0_f32; DEC_FRAME_LEN];
        for (dst, src) in me_win.iter_mut().zip(self.me_recent_dec.iter()) {
            *dst = *src;
        }
        let e_me: f32 = me_win.iter().map(|&x| x * x).sum();
        let rms_me = (e_me / DEC_FRAME_LEN as f32).sqrt();
        if rms_me < MIC_ACTIVE_RMS {
            self.hold_left = self.hold_left.saturating_sub(1);
            return false;
        }

        let far_len = self.far_ref.len();
        let max_lag = MAX_LAG_DEC.min(far_len - DEC_FRAME_LEN);
        let far_floor_energy = FAR_ACTIVE_RMS * FAR_ACTIVE_RMS * DEC_FRAME_LEN as f32;

        // Flatten far_ref once into a small stack/local slice view via slices.
        let (s1, s2) = self.far_ref.as_slices();
        let eval_lag = |lag: usize| -> Option<(f32, f32)> {
            let start = far_len - DEC_FRAME_LEN - lag;
            let mut dot = 0.0_f32;
            let mut e_far = 0.0_f32;
            for (i, &m) in me_win.iter().enumerate() {
                let idx = start + i;
                let f = if idx < s1.len() {
                    s1[idx]
                } else {
                    s2[idx - s1.len()]
                };
                dot += m * f;
                e_far += f * f;
            }
            if e_far < far_floor_energy {
                return None;
            }
            Some((dot.abs() / (e_me * e_far).sqrt(), e_far))
        };

        let mut best_rho = 0.0_f32;
        let mut best_lag = 0usize;
        let mut best_e_far = 0.0_f32;

        let mut lag = 0usize;
        while lag <= max_lag {
            if let Some((rho, e_far)) = eval_lag(lag) {
                if rho > best_rho {
                    best_rho = rho;
                    best_lag = lag;
                    best_e_far = e_far;
                }
            }
            lag += LAG_STEP_DEC;
        }
        if best_e_far > 0.0 {
            let center = best_lag;
            for candidate in [center.saturating_sub(1), (center + 1).min(max_lag)] {
                if candidate == center {
                    continue;
                }
                if let Some((rho, e_far)) = eval_lag(candidate) {
                    if rho > best_rho {
                        best_rho = rho;
                        best_lag = candidate;
                        best_e_far = e_far;
                    }
                }
            }
        }
        let _ = best_lag;

        if best_e_far < far_floor_energy {
            self.hold_left = 0;
            return false;
        }

        let ratio = e_me / best_e_far;
        if ratio > ENERGY_RATIO_MAX {
            // Near-end speech is strong relative to far-end -> double-talk, open immediately.
            self.hold_left = 0;
            return false;
        }

        if best_rho >= COHERENCE_ENTER {
            self.hold_left = HOLD_FRAMES;
            return true;
        }

        if self.hold_left > 0 && best_rho >= COHERENCE_HOLD {
            self.hold_left -= 1;
            return true;
        }

        self.hold_left = 0;
        false
    }
}

fn push_decimated(
    samples: &[f32],
    pending: &mut Vec<f32>,
    ring: &mut VecDeque<f32>,
    capacity: usize,
) {
    pending.extend_from_slice(samples);
    let full = (pending.len() / DECIMATION) * DECIMATION;
    if full == 0 {
        return;
    }
    let inv = 1.0_f32 / DECIMATION as f32;
    for block in pending[..full].chunks_exact(DECIMATION) {
        let avg = block.iter().sum::<f32>() * inv;
        if ring.len() == capacity {
            ring.pop_front();
        }
        ring.push_back(avg);
    }
    pending.drain(..full);
}

#[derive(Clone, Debug)]
struct OthersSegment {
    start_ms: i64,
    end_ms: i64,
    tokens: Vec<String>,
}

#[derive(Clone, Debug)]
struct MeSegment {
    seg_id: i64,
    start_ms: i64,
    end_ms: i64,
    text: String,
}

/// Decision returned by [`TranscriptBleedFilter::filter_me`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BleedDecision {
    /// Segment is genuine `Me` speech (possibly with an echoed leading/trailing clause trimmed).
    Keep(String),
    /// Segment is acoustic bleed of an overlapping `Others` turn and should be dropped.
    Drop,
}

/// Transcript-level `±3 s` bleed-line suppressor handling both `Others`-first and `Me`-first order.
pub struct TranscriptBleedFilter {
    recent_others: VecDeque<OthersSegment>,
    recent_me: VecDeque<MeSegment>,
}

impl Default for TranscriptBleedFilter {
    fn default() -> Self {
        Self::new()
    }
}

impl TranscriptBleedFilter {
    pub fn new() -> Self {
        Self {
            recent_others: VecDeque::with_capacity(MAX_HISTORY_SEGMENTS),
            recent_me: VecDeque::with_capacity(MAX_HISTORY_SEGMENTS),
        }
    }

    /// Evaluate an incoming `Me` transcript segment against recent `Others` segments within `±3 s`.
    pub fn filter_me(&self, start_ms: i64, end_ms: i64, text: &str) -> BleedDecision {
        let trimmed = text.trim();
        let me_tokens = norm_tokens(trimmed);
        if me_tokens.is_empty() {
            return BleedDecision::Keep(trimmed.to_string());
        }

        if self.matches_others(start_ms, end_ms, &me_tokens) {
            return BleedDecision::Drop;
        }

        let cleaned = self.trim_edge_bleed_sentences(start_ms, end_ms, trimmed);
        let cleaned_tokens = norm_tokens(&cleaned);
        if cleaned_tokens.is_empty() {
            return BleedDecision::Drop;
        }
        if cleaned != trimmed && self.matches_others(start_ms, end_ms, &cleaned_tokens) {
            return BleedDecision::Drop;
        }
        BleedDecision::Keep(cleaned)
    }

    /// Remember a stored `Me` segment so a later-finishing overlapping `Others` segment can
    /// retroactively identify bleed if `Me` finished first.
    pub fn record_me(&mut self, seg_id: i64, start_ms: i64, end_ms: i64, text: &str) {
        if self.recent_me.len() == MAX_HISTORY_SEGMENTS {
            self.recent_me.pop_front();
        }
        self.recent_me.push_back(MeSegment {
            seg_id,
            start_ms,
            end_ms,
            text: text.trim().to_string(),
        });
    }

    /// Record a new `Others` segment and return IDs of any earlier-stored `Me` segments that
    /// retroactively qualify as pure bleed against `recent_others`.
    pub fn record_others_and_find_retro_bleed(
        &mut self,
        start_ms: i64,
        end_ms: i64,
        text: &str,
    ) -> Vec<i64> {
        let tokens = norm_tokens(text);
        if tokens.is_empty() {
            return Vec::new();
        }
        if self.recent_others.len() == MAX_HISTORY_SEGMENTS {
            self.recent_others.pop_front();
        }
        self.recent_others.push_back(OthersSegment {
            start_ms,
            end_ms,
            tokens,
        });

        let mut to_remove = Vec::new();
        let mut kept = VecDeque::with_capacity(self.recent_me.len());
        while let Some(seg) = self.recent_me.pop_front() {
            let me_tokens = norm_tokens(&seg.text);
            if !me_tokens.is_empty() && self.matches_others(seg.start_ms, seg.end_ms, &me_tokens) {
                to_remove.push(seg.seg_id);
            } else {
                kept.push_back(seg);
            }
        }
        self.recent_me = kept;
        to_remove
    }

    fn overlapping_others(
        &self,
        start_ms: i64,
        end_ms: i64,
        margin_ms: i64,
    ) -> Vec<&OthersSegment> {
        self.recent_others
            .iter()
            .filter(|o| o.end_ms >= start_ms - margin_ms && o.start_ms <= end_ms + margin_ms)
            .collect()
    }

    fn matches_others(&self, start_ms: i64, end_ms: i64, me_tokens: &[String]) -> bool {
        if me_tokens.len() < MIN_FUZZY_WORDS {
            // Short 1..=3 word lines could be genuine backchannels ("Yes", "Sounds good") spoken
            // right after Others finishes. Require tight overlap AND an exact contiguous phrase
            // match inside an overlapping Others segment.
            let strict = self.overlapping_others(start_ms, end_ms, SHORT_STRICT_MARGIN_MS);
            return strict
                .iter()
                .any(|o| contains_contiguous_subslice(&o.tokens, me_tokens));
        }

        let overlapping = self.overlapping_others(start_ms, end_ms, BLEED_WINDOW_MS);
        if overlapping.is_empty() {
            return false;
        }
        let oth_vocab: HashSet<&str> = overlapping
            .iter()
            .flat_map(|o| o.tokens.iter().map(String::as_str))
            .collect();
        let hits = me_tokens
            .iter()
            .filter(|w| oth_vocab.contains(w.as_str()))
            .count();
        (hits as f32 / me_tokens.len() as f32) >= DROP_OVERLAP_RATIO
    }

    fn trim_edge_bleed_sentences(&self, start_ms: i64, end_ms: i64, text: &str) -> String {
        let sentences = split_sentences(text);
        if sentences.len() < 2 {
            return text.to_string();
        }
        let overlapping = self.overlapping_others(start_ms, end_ms, BLEED_WINDOW_MS);
        if overlapping.is_empty() {
            return text.to_string();
        }
        let oth_vocab: HashSet<&str> = overlapping
            .iter()
            .flat_map(|o| o.tokens.iter().map(String::as_str))
            .collect();

        let is_edge_bleed = |sentence: &str| -> bool {
            let toks = norm_tokens(sentence);
            if toks.len() < MIN_FUZZY_WORDS {
                return false;
            }
            let hits = toks
                .iter()
                .filter(|w| oth_vocab.contains(w.as_str()))
                .count();
            (hits as f32 / toks.len() as f32) >= EDGE_CLAUSE_OVERLAP_RATIO
        };

        let mut lo = 0usize;
        let mut hi = sentences.len();
        while lo < hi && is_edge_bleed(&sentences[lo]) {
            lo += 1;
        }
        while hi > lo && is_edge_bleed(&sentences[hi - 1]) {
            hi -= 1;
        }
        if lo == 0 && hi == sentences.len() {
            return text.to_string();
        }
        sentences[lo..hi].join(" ")
    }
}

fn norm_tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                cur.push(lc);
            }
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn contains_contiguous_subslice(haystack: &[String], needle: &[String]) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn split_sentences(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut start = 0usize;
    let bytes = text.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if (b == b'.' || b == b'?' || b == b'!')
            && (i + 1 == bytes.len() || bytes[i + 1].is_ascii_whitespace())
        {
            let piece = text[start..=i].trim();
            if !piece.is_empty() {
                out.push(piece.to_string());
            }
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            start = i;
            continue;
        }
        i += 1;
    }
    if start < text.len() {
        let tail = text[start..].trim();
        if !tail.is_empty() {
            out.push(tail.to_string());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_voice(len: usize, seed: u64, amp: f32) -> Vec<f32> {
        // Pseudo-speech broadband signal (modulated filtered noise + harmonics) so autocorrelation
        // is peaked at lag 0 rather than periodic like a pure sine wave.
        let mut state = seed;
        let mut prev = 0.0_f32;
        let mut out = Vec::with_capacity(len);
        for i in 0..len {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let white = ((state >> 33) as f32 / (u32::MAX as f32 / 2.0)) - 1.0;
            // Simple 1-pole low-pass around speech band so decimation preserves signal energy.
            prev = 0.72 * prev + 0.28 * white;
            let env = 0.55 + 0.45 * ((i as f32 * 0.004).sin().abs());
            out.push((prev * env * amp * 2.2).clamp(-0.98, 0.98));
        }
        out
    }

    fn rms(samples: &[f32]) -> f32 {
        if samples.is_empty() {
            return 0.0;
        }
        let sum: f32 = samples.iter().map(|&x| x * x).sum();
        (sum / samples.len() as f32).sqrt()
    }

    #[test]
    fn constants_are_pinned_to_design_values() {
        assert_eq!(SAMPLE_RATE, 16_000);
        assert_eq!(DECIMATION, 4);
        assert_eq!(FRAME_SAMPLES, 480);
        assert_eq!(DEC_FRAME_LEN, 120);
        assert_eq!(MAX_LAG_DEC, 1_000);
        assert_eq!(LAG_STEP_DEC, 2);
        assert_eq!(REF_CAPACITY_DEC, 4_000);
        assert!((FAR_ACTIVE_RMS - 0.002).abs() < 1e-7);
        assert!((MIC_ACTIVE_RMS - 0.002).abs() < 1e-7);
        assert!((COHERENCE_ENTER - 0.52).abs() < 1e-7);
        assert!((COHERENCE_HOLD - 0.42).abs() < 1e-7);
        assert_eq!(HOLD_FRAMES, 4);
        assert!((ENERGY_RATIO_MAX - 0.65).abs() < 1e-7);
        assert_eq!(BLEED_WINDOW_MS, 3_000);
        assert_eq!(SHORT_STRICT_MARGIN_MS, 600);
        assert!((DROP_OVERLAP_RATIO - 0.60).abs() < 1e-7);
        assert!((EDGE_CLAUSE_OVERLAP_RATIO - 0.75).abs() < 1e-7);
        assert_eq!(MIN_FUZZY_WORDS, 4);
        assert_eq!(MAX_HISTORY_SEGMENTS, 64);
    }

    #[test]
    fn audio_gate_suppresses_delayed_pure_bleed_and_preserves_length() {
        let far = synthetic_voice(SAMPLE_RATE * 2, 0xA11CE, 0.25);
        let delay = 560; // 35 ms at 16 kHz
        let gain = 0.2512_f32; // -12 dB
        let mut mic_bleed = vec![0.0_f32; far.len()];
        for i in delay..far.len() {
            mic_bleed[i] = far[i - delay] * gain;
        }

        let mut gate = AudioBleedGate::new();
        let mut cleaned = Vec::with_capacity(far.len());
        for (f_chunk, m_chunk) in far
            .chunks(FRAME_SAMPLES)
            .zip(mic_bleed.chunks(FRAME_SAMPLES))
        {
            gate.push_far(f_chunk);
            let out = gate.filter_me(m_chunk);
            assert_eq!(out.len(), m_chunk.len());
            cleaned.extend(out);
        }

        assert_eq!(cleaned.len(), mic_bleed.len());
        // Skip first 100 ms warm-up; steady-state pure bleed must be strongly gated.
        let steady_in = rms(&mic_bleed[1_600..]);
        let steady_out = rms(&cleaned[1_600..]);
        assert!(
            steady_in > 0.02,
            "expected audible bleed input, got {steady_in}"
        );
        assert!(
            steady_out < steady_in * 0.15,
            "pure bleed should be heavily suppressed: in={steady_in}, out={steady_out}, gated={}/{}",
            gate.gated_frames(),
            gate.total_frames()
        );
    }

    #[test]
    fn audio_gate_preserves_double_talk_and_headphones_and_solo_soft_me() {
        let far = synthetic_voice(SAMPLE_RATE * 2, 0x1111, 0.25);
        let near = synthetic_voice(SAMPLE_RATE * 2, 0x9999, 0.25);
        let delay = 560; // 35 ms
        let gain = 0.2512_f32; // -12 dB bleed

        // 1. Double-talk: near + delayed bleed -> must pass near-end speech cleanly.
        let mut dt_mic = near.clone();
        for i in delay..far.len() {
            dt_mic[i] = (dt_mic[i] + far[i - delay] * gain).clamp(-0.98, 0.98);
        }
        let mut dt_gate = AudioBleedGate::new();
        let mut dt_out = Vec::new();
        for (f_chunk, m_chunk) in far.chunks(FRAME_SAMPLES).zip(dt_mic.chunks(FRAME_SAMPLES)) {
            dt_gate.push_far(f_chunk);
            dt_out.extend(dt_gate.filter_me(m_chunk));
        }
        assert!(
            rms(&dt_out[1_600..]) > rms(&dt_mic[1_600..]) * 0.85,
            "double-talk must stay open: in={}, out={}, gated={}/{}",
            rms(&dt_mic[1_600..]),
            rms(&dt_out[1_600..]),
            dt_gate.gated_frames(),
            dt_gate.total_frames()
        );

        // 2. Headphones (zero coupling between far and near) -> 100% transparent.
        let mut hp_gate = AudioBleedGate::new();
        let mut hp_out = Vec::new();
        for (f_chunk, m_chunk) in far.chunks(FRAME_SAMPLES).zip(near.chunks(FRAME_SAMPLES)) {
            hp_gate.push_far(f_chunk);
            hp_out.extend(hp_gate.filter_me(m_chunk));
        }
        assert_eq!(
            hp_gate.gated_frames(),
            0,
            "headphones (uncorrelated near/far) must never be gated"
        );
        assert_eq!(hp_out, near);

        // 3. Solo soft Me (-40 dBFS) while Others is silent -> 100% untouched.
        let quiet_far = vec![0.0_f32; SAMPLE_RATE];
        let soft_me = synthetic_voice(SAMPLE_RATE, 0x5555, 0.015);
        let mut soft_gate = AudioBleedGate::new();
        let mut soft_out = Vec::new();
        for (f_chunk, m_chunk) in quiet_far
            .chunks(FRAME_SAMPLES)
            .zip(soft_me.chunks(FRAME_SAMPLES))
        {
            soft_gate.push_far(f_chunk);
            soft_out.extend(soft_gate.filter_me(m_chunk));
        }
        assert_eq!(soft_gate.gated_frames(), 0);
        assert_eq!(soft_out, soft_me);
    }

    #[test]
    fn audio_gate_reset_clears_stale_reference_after_pause() {
        let far = synthetic_voice(SAMPLE_RATE, 0xBEEF, 0.25);
        let mut gate = AudioBleedGate::new();
        gate.push_far(&far);
        gate.reset();
        // After reset, feeding the same signal on Me with no new far-end must pass through.
        let out = gate.filter_me(&far[..FRAME_SAMPLES * 2]);
        assert_eq!(gate.gated_frames(), 0);
        assert_eq!(out, far[..FRAME_SAMPLES * 2]);
    }

    #[test]
    fn transcript_filter_drops_bleed_preserves_backchannels_and_trims_double_talk_edges() {
        let mut filter = TranscriptBleedFilter::new();
        let retro = filter.record_others_and_find_retro_bleed(
            15_060,
            20_100,
            "Yes, loud and clear. Let us start with the release schedule for December.",
        );
        assert!(retro.is_empty());

        // 1. Pure bleed line within ±3 s -> Drop.
        assert_eq!(
            filter.filter_me(
                15_120,
                20_150,
                "Yes, loud and clear. Let us start with the release schedule for December."
            ),
            BleedDecision::Drop
        );

        // 2. Genuine short backchannel spoken 1.5 s AFTER Others ended -> Keep (outside ±600 ms).
        assert_eq!(
            filter.filter_me(21_600, 22_200, "Yes."),
            BleedDecision::Keep("Yes.".to_string())
        );

        // 3. Short bleed clip strictly overlapping Others with contiguous phrase -> Drop.
        assert_eq!(
            filter.filter_me(16_000, 17_200, "loud and clear"),
            BleedDecision::Drop
        );

        // 4. Double-talk with leading echoed sentence -> keep only Me's real sentence.
        let _ = filter.record_others_and_find_retro_bleed(
            114_600,
            120_180,
            "When the remote voice comes out of the Mac speakers, the microphone picks it right back up.",
        );
        assert_eq!(
            filter.filter_me(
                114_630,
                121_800,
                "When the remote voice comes out of the Mac speaker. Yeah, and then it duplicates your exact sentence under my name."
            ),
            BleedDecision::Keep(
                "Yeah, and then it duplicates your exact sentence under my name.".to_string()
            )
        );

        // 5. Genuine Me sentence overlapping Others with different words -> Keep untouched.
        assert_eq!(
            filter.filter_me(
                117_500,
                121_400,
                "Yeah, and then it duplicates your exact sentence under my name."
            ),
            BleedDecision::Keep(
                "Yeah, and then it duplicates your exact sentence under my name.".to_string()
            )
        );
    }

    #[test]
    fn transcript_filter_retroactively_flags_bleed_when_me_finishes_before_others() {
        let mut filter = TranscriptBleedFilter::new();
        // Me bleed chunk arrives first while Others is still speaking.
        let text = "Our first priority is fixing the local model download button.";
        assert_eq!(
            filter.filter_me(26_500, 30_000, text),
            BleedDecision::Keep(text.to_string())
        );
        filter.record_me(42, 26_500, 30_000, text);
        // Genuine earlier Me turn far away must NOT be flagged.
        filter.record_me(7, 9_000, 13_000, "Morning Sarah, glad to be here.");

        let retro = filter.record_others_and_find_retro_bleed(
            26_100,
            32_000,
            "Our first priority is fixing the local model download button in the Models tab.",
        );
        assert_eq!(retro, vec![42]);
    }
}

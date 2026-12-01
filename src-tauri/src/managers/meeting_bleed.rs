//! Acoustic bleed suppression for dual-track meeting recording (`Me` mic + `Others` system tap).
//!
//! Two complementary layers keep raw `mic.wav` untouched while suppressing laptop-speaker echo
//! from the `Me` transcript track:
//! 1. [`AudioBleedGate`]: per-frame normalized cross-correlation + energy-ratio gate against a
//!    1.0 s far-end (`Others`) reference ring buffer, applied only to the PCM copy fed into `Me`'s
//!    chunker/ASR. Preserves double-talk (`em/ef` rises and coherence drops), headphones
//!    (coherence stays near zero), and solo soft `Me` (`Others` below floor).
//! 2. [`TranscriptBleedFilter`]: real time-overlap (`>= 50%` of `Me` duration against `Others`
//!    extended by at most `500 ms` at the end) + in-order token bleed suppressor handling both
//!    `Others`-first and `Me`-first ASR completion order, plus sentence-boundary edge trimming
//!    when a double-talk chunk carries an echoed leading or trailing sentence from `Others`.

use std::collections::VecDeque;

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
/// Far-end wideband 16 kHz 30 ms frame-energy ring capacity (~1.02 s = 34 frames).
pub const WB_ENERGY_FRAMES: usize = 34;
/// Extra 30 ms frames searched after the locked acoustic delay to cover room RIR tails (~90 ms).
pub const RIR_TAIL_FRAMES: usize = 3;
/// Minimum far-end RMS to treat `Others` as acoustically active (-66 dBFS).
pub const FAR_ACTIVE_RMS: f32 = 0.0005;
/// Minimum near-end RMS worth evaluating (-66 dBFS); quieter frames pass unchanged.
pub const MIC_ACTIVE_RMS: f32 = 0.0005;
/// Peak normalized cross-correlation required to enter bleed gating.
pub const COHERENCE_ENTER: f32 = 0.52;
/// Lower coherence threshold allowed during short hangover to cover unvoiced echo transitions.
pub const COHERENCE_HOLD: f32 = 0.42;
/// Maximum consecutive 30 ms frames held in bleed state after a high-coherence frame (120 ms).
pub const HOLD_FRAMES: usize = 4;
/// Upper bound on `E_me / E_far(D*)` for bleed gating; higher ratios indicate near-end speech.
pub const ENERGY_RATIO_MAX: f32 = 0.65;
/// Lag agreement tolerance on the 4 kHz grid for consistent-lag coupling lock (±8 ms = 32 samples).
pub const LOCK_LAG_TOLERANCE_DEC: usize = 32;
/// Number of agreeing high-coherence frames required before latching acoustic speaker coupling.
pub const LOCK_CONFIRM_HITS: u32 = 3;
/// Wideband energy headroom multiplier above estimated speaker-to-mic energy gain while locked.
pub const COUPLED_GAIN_HEADROOM: f32 = 2.0;
/// Minimum wideband energy-ratio ceiling while coupled (protects soft fricatives at low bleed gain).
pub const COUPLED_MIN_RATIO: f32 = 0.12;
/// EMA smoothing factor for tracking wideband speaker-to-mic energy coupling gain.
pub const COUPLED_GAIN_ALPHA: f32 = 0.20;
/// High-purity coherence floor required to update `coupled_gain` or override `coupled_limit`
/// once speaker coupling is latched (prevents soft double-talk from poisoning `coupled_gain`).
pub const COUPLED_PURE_BLEED_RHO: f32 = 0.72;
/// Far-end wideband RMS required before counting silent-mic frames toward headphone unlatch (-34 dBFS).
pub const UNLATCH_FAR_RMS: f32 = 0.02;
/// Mic energy fraction of expected coupled bleed below which a frame counts as headphone silence.
pub const UNLATCH_RATIO_FRAC: f32 = 0.04;
/// Consecutive loud-far / silent-mic 30 ms frames to auto-unlatch coupling (300 ms = 10 frames).
pub const UNLATCH_SILENT_FRAMES: u32 = 10;

/// Maximum tail extension (`500 ms`) appended to an `Others` segment end to absorb acoustic delay
/// and VAD hangover when checking whether a `Me` segment overlaps it in time.
pub const BLEED_TAIL_MARGIN_MS: i64 = 500;
/// Minimum fraction of a `Me` segment's own duration that must overlap an extended `Others` span
/// (`[o.start_ms, o.end_ms + BLEED_TAIL_MARGIN_MS]`) before it may be dropped as bleed.
pub const MIN_TIME_OVERLAP_RATIO: f32 = 0.50;
/// Fraction of normalized `Me` tokens covered by overlapping `Others` segments to drop a `>= 4`-word line.
pub const DROP_OVERLAP_RATIO: f32 = 0.60;
/// Fraction of normalized tokens in a leading/trailing sentence required to trim echoed double-talk edges.
pub const EDGE_CLAUSE_OVERLAP_RATIO: f32 = 0.75;
/// Minimum word count for whole-line fuzzy drop or edge-clause trimming.
pub const MIN_FUZZY_WORDS: usize = 4;
/// Minimum exact contiguous word run required alongside in-order LCS overlap for bleed matching.
pub const MIN_CONTIGUOUS_RUN: usize = 2;
/// Bounded ring capacity for recent segments kept in memory by [`TranscriptBleedFilter`].
pub const MAX_HISTORY_SEGMENTS: usize = 64;

/// Energy + causal coherence gate comparing incoming `Me` mic PCM against the `Others` tap reference.
///
/// Only the copy sent to `Me`'s chunker passes through this gate; `mic.wav` always keeps the raw
/// microphone audio untouched.
pub struct AudioBleedGate {
    far_ref: VecDeque<f32>,
    far_pending: Vec<f32>,
    far_wb_energy: VecDeque<f32>,
    far_wb_accum: f32,
    far_wb_count: usize,
    me_recent_dec: VecDeque<f32>,
    me_pending: Vec<f32>,
    hold_left: usize,
    candidate_lag: Option<usize>,
    candidate_hits: u32,
    coupled_lag: Option<usize>,
    coupled_gain: f32,
    unlatch_silent_frames: u32,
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
            far_wb_energy: VecDeque::with_capacity(WB_ENERGY_FRAMES),
            far_wb_accum: 0.0,
            far_wb_count: 0,
            me_recent_dec: VecDeque::with_capacity(DEC_FRAME_LEN),
            me_pending: Vec::with_capacity(DECIMATION),
            hold_left: 0,
            candidate_lag: None,
            candidate_hits: 0,
            coupled_lag: None,
            coupled_gain: 0.0,
            unlatch_silent_frames: 0,
            gated_frames: 0,
            total_frames: 0,
        }
    }

    /// Clear buffered far-end/near-end history and coupling lock (e.g. on Pause/Resume).
    pub fn reset(&mut self) {
        self.far_ref.clear();
        self.far_pending.clear();
        self.far_wb_energy.clear();
        self.far_wb_accum = 0.0;
        self.far_wb_count = 0;
        self.me_recent_dec.clear();
        self.me_pending.clear();
        self.hold_left = 0;
        self.candidate_lag = None;
        self.candidate_hits = 0;
        self.coupled_lag = None;
        self.coupled_gain = 0.0;
        self.unlatch_silent_frames = 0;
    }

    /// Feed raw 16 kHz `Others` tap samples into the far-end reference ring buffer.
    pub fn push_far(&mut self, samples: &[f32]) {
        push_decimated(
            samples,
            &mut self.far_pending,
            &mut self.far_ref,
            REF_CAPACITY_DEC,
        );
        for &x in samples {
            self.far_wb_accum += x * x;
            self.far_wb_count += 1;
            if self.far_wb_count == FRAME_SAMPLES {
                if self.far_wb_energy.len() == WB_ENERGY_FRAMES {
                    self.far_wb_energy.pop_front();
                }
                self.far_wb_energy.push_back(self.far_wb_accum);
                self.far_wb_accum = 0.0;
                self.far_wb_count = 0;
            }
        }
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
            let raw_wb_e_me: f32 = chunk.iter().map(|&x| x * x).sum();
            let wb_e_me = if chunk.len() == FRAME_SAMPLES {
                raw_wb_e_me
            } else {
                raw_wb_e_me * (FRAME_SAMPLES as f32 / chunk.len() as f32)
            };
            self.total_frames += 1;
            if self.classify_current_window(wb_e_me) {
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

    /// Whether the consistent-lag acoustic coupling lock is currently latched (diagnostics / tests).
    #[allow(dead_code)]
    pub fn is_coupled(&self) -> bool {
        self.coupled_lag.is_some()
    }

    fn far_wb_frame_at(&self, frames_ago: usize) -> f32 {
        let len = self.far_wb_energy.len();
        if frames_ago < len {
            self.far_wb_energy[len - 1 - frames_ago]
        } else {
            0.0
        }
    }

    fn far_wb_direct_energy(&self, lag_dec: usize) -> f32 {
        let lag_frame = lag_dec / DEC_FRAME_LEN;
        self.far_wb_frame_at(lag_frame)
            .max(self.far_wb_frame_at(lag_frame + 1))
    }

    fn far_wb_window_energy(&self, lag_dec: usize) -> f32 {
        let lag_frame = lag_dec / DEC_FRAME_LEN;
        let mut best = 0.0_f32;
        for offset in 0..=RIR_TAIL_FRAMES {
            best = best.max(self.far_wb_frame_at(lag_frame + offset));
        }
        best
    }

    fn record_coupling_hit(&mut self, lag: usize, wb_gain_obs: f32, best_rho: f32) {
        if let Some(cur) = self.coupled_lag {
            if cur.abs_diff(lag) <= LOCK_LAG_TOLERANCE_DEC {
                // Only update coupling gain on high-purity bleed frames so occasional
                // double-talk frames with moderate correlation cannot ratchet `coupled_gain` up.
                if best_rho >= COUPLED_PURE_BLEED_RHO {
                    self.coupled_gain = (1.0 - COUPLED_GAIN_ALPHA) * self.coupled_gain
                        + COUPLED_GAIN_ALPHA * wb_gain_obs;
                }
                self.unlatch_silent_frames = 0;
                return;
            }
        }
        match self.candidate_lag {
            Some(cand) if cand.abs_diff(lag) <= LOCK_LAG_TOLERANCE_DEC => {
                self.candidate_hits += 1;
                if self.candidate_hits >= LOCK_CONFIRM_HITS {
                    self.coupled_lag = Some(lag);
                    self.coupled_gain = wb_gain_obs;
                    self.candidate_lag = None;
                    self.candidate_hits = 0;
                    self.unlatch_silent_frames = 0;
                }
            }
            _ => {
                self.candidate_lag = Some(lag);
                self.candidate_hits = 1;
            }
        }
    }

    fn classify_current_window(&mut self, wb_e_me: f32) -> bool {
        let far_wb_floor = FAR_ACTIVE_RMS * FAR_ACTIVE_RMS * FRAME_SAMPLES as f32;

        // Auto-unlatch coupling if the user plugs in headphones mid-meeting (loud Others,
        // yet near-zero mic echo for UNLATCH_SILENT_FRAMES consecutive frames).
        if let Some(d_star) = self.coupled_lag {
            let direct_far_wb = self.far_wb_direct_energy(d_star);
            let direct_far_rms = (direct_far_wb / FRAME_SAMPLES as f32).sqrt();
            if direct_far_rms >= UNLATCH_FAR_RMS {
                let expected_bleed = direct_far_wb * self.coupled_gain.max(0.01);
                if wb_e_me < expected_bleed * UNLATCH_RATIO_FRAC {
                    self.unlatch_silent_frames += 1;
                    if self.unlatch_silent_frames >= UNLATCH_SILENT_FRAMES {
                        self.coupled_lag = None;
                        self.coupled_gain = 0.0;
                        self.candidate_lag = None;
                        self.candidate_hits = 0;
                        self.unlatch_silent_frames = 0;
                    }
                } else {
                    self.unlatch_silent_frames = 0;
                }
            }
        }

        let wb_rms_me = (wb_e_me / FRAME_SAMPLES as f32).sqrt();
        if wb_rms_me < MIC_ACTIVE_RMS {
            self.hold_left = self.hold_left.saturating_sub(1);
            return false;
        }

        if self.me_recent_dec.len() >= DEC_FRAME_LEN && self.far_ref.len() >= DEC_FRAME_LEN {
            let mut me_win = [0.0_f32; DEC_FRAME_LEN];
            let mut me_sum = 0.0_f32;
            for (dst, &src) in me_win.iter_mut().zip(self.me_recent_dec.iter()) {
                *dst = src;
                me_sum += src;
            }
            let me_mean = me_sum / DEC_FRAME_LEN as f32;
            let mut e_me = 0.0_f32;
            for x in &mut me_win {
                *x -= me_mean;
                e_me += *x * *x;
            }
            let rms_me = (e_me / DEC_FRAME_LEN as f32).sqrt();

            if rms_me >= MIC_ACTIVE_RMS {
                let far_len = self.far_ref.len();
                let max_lag = MAX_LAG_DEC.min(far_len - DEC_FRAME_LEN);
                let far_floor_energy = FAR_ACTIVE_RMS * FAR_ACTIVE_RMS * DEC_FRAME_LEN as f32;

                let (s1, s2) = self.far_ref.as_slices();
                let eval_lag = |lag: usize| -> Option<(f32, f32)> {
                    let start = far_len - DEC_FRAME_LEN - lag;
                    let mut far_sum = 0.0_f32;
                    for i in 0..DEC_FRAME_LEN {
                        let idx = start + i;
                        far_sum += if idx < s1.len() {
                            s1[idx]
                        } else {
                            s2[idx - s1.len()]
                        };
                    }
                    let far_mean = far_sum / DEC_FRAME_LEN as f32;
                    let mut dot = 0.0_f32;
                    let mut e_far = 0.0_f32;
                    for (i, &m) in me_win.iter().enumerate() {
                        let idx = start + i;
                        let f = (if idx < s1.len() {
                            s1[idx]
                        } else {
                            s2[idx - s1.len()]
                        }) - far_mean;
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

                if best_e_far >= far_floor_energy {
                    let ratio = e_me / best_e_far;
                    if ratio > ENERGY_RATIO_MAX {
                        // Near-end speech is strong relative to far-end -> double-talk, open immediately.
                        self.hold_left = 0;
                        return false;
                    }

                    // Once speaker coupling is latched, near-end energy clearly above the learned
                    // coupled speaker envelope without high-purity echo coherence is soft double-talk.
                    if let Some(d_star) = self.coupled_lag {
                        let wb_e_far_win = self.far_wb_window_energy(d_star);
                        if wb_e_far_win >= far_wb_floor {
                            let wb_ratio = wb_e_me / wb_e_far_win;
                            let coupled_limit = (self.coupled_gain * COUPLED_GAIN_HEADROOM)
                                .clamp(COUPLED_MIN_RATIO, ENERGY_RATIO_MAX);
                            if wb_ratio > coupled_limit && best_rho < COUPLED_PURE_BLEED_RHO {
                                self.hold_left = 0;
                                return false;
                            }
                        }
                    }

                    if best_rho >= COHERENCE_ENTER {
                        let direct_far_wb = self.far_wb_direct_energy(best_lag);
                        let wb_gain_obs = if direct_far_wb >= far_wb_floor {
                            (wb_e_me / direct_far_wb).min(ENERGY_RATIO_MAX)
                        } else {
                            ratio.min(ENERGY_RATIO_MAX)
                        };
                        self.record_coupling_hit(best_lag, wb_gain_obs, best_rho);
                        self.hold_left = HOLD_FRAMES;
                        return true;
                    }

                    if self.hold_left > 0 && best_rho >= COHERENCE_HOLD {
                        self.hold_left -= 1;
                        return true;
                    }
                }
            }
        }

        // Wideband locked-coupling fallback: catches high-frequency fricatives/sibilants (> 2 kHz,
        // attenuated by 4 kHz decimation) and multi-tap room RIR tails while still opening
        // immediately when near-end double-talk exceeds expected coupled speaker energy.
        if let Some(d_star) = self.coupled_lag {
            let wb_e_far_win = self.far_wb_window_energy(d_star);
            if wb_e_far_win >= far_wb_floor {
                let wb_ratio = wb_e_me / wb_e_far_win;
                let coupled_limit = (self.coupled_gain * COUPLED_GAIN_HEADROOM)
                    .clamp(COUPLED_MIN_RATIO, ENERGY_RATIO_MAX);
                if wb_ratio <= coupled_limit {
                    return true;
                }
            }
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

/// Earlier-stored `Me` segment identified retroactively as acoustic bleed once the overlapping
/// `Others` segment finishes ASR.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RetroBleedSegment {
    pub seg_id: i64,
    pub start_ms: i64,
    pub end_ms: i64,
}

/// Decision returned by [`TranscriptBleedFilter::filter_me`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BleedDecision {
    /// Segment is genuine `Me` speech (possibly with an echoed leading/trailing clause trimmed).
    Keep(String),
    /// Segment is acoustic bleed of an overlapping `Others` turn and should be dropped.
    Drop,
}

/// Transcript-level time-overlap + in-order bleed-line suppressor handling both `Others`-first
/// and `Me`-first order.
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

    /// Evaluate an incoming `Me` transcript segment against overlapping `Others` segments.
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

    /// Record a new `Others` segment and return metadata for any earlier-stored `Me` segments that
    /// retroactively qualify as pure bleed against `recent_others`.
    pub fn record_others_and_find_retro_bleed(
        &mut self,
        start_ms: i64,
        end_ms: i64,
        text: &str,
    ) -> Vec<RetroBleedSegment> {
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
                to_remove.push(RetroBleedSegment {
                    seg_id: seg.seg_id,
                    start_ms: seg.start_ms,
                    end_ms: seg.end_ms,
                });
            } else {
                kept.push_back(seg);
            }
        }
        self.recent_me = kept;
        to_remove
    }

    fn overlapping_others(&self, start_ms: i64, end_ms: i64) -> Vec<&OthersSegment> {
        if end_ms <= start_ms {
            return Vec::new();
        }
        let mut list: Vec<&OthersSegment> = self
            .recent_others
            .iter()
            .filter(|o| span_overlap_ms(start_ms, end_ms, o) > 0)
            .collect();
        list.sort_by_key(|o| (o.start_ms, o.end_ms));
        list
    }

    fn matches_others(&self, start_ms: i64, end_ms: i64, me_tokens: &[String]) -> bool {
        let me_dur = end_ms - start_ms;
        if me_dur <= 0 {
            return false;
        }
        let overlapping = self.overlapping_others(start_ms, end_ms);
        if overlapping.is_empty() {
            return false;
        }
        if me_tokens.len() < MIN_FUZZY_WORDS {
            // Short 1..=3 word lines could be genuine backchannels ("Yes", "Sounds good") spoken
            // right after Others finishes. Require real time overlap (>= 50% of Me's duration
            // within Others' span + 500 ms tail) AND an exact contiguous phrase match.
            return overlapping.iter().any(|o| {
                let ov = span_overlap_ms(start_ms, end_ms, o);
                (ov as f32 / me_dur as f32) >= MIN_TIME_OVERLAP_RATIO
                    && contains_contiguous_subslice(&o.tokens, me_tokens)
            });
        }

        if !meets_time_overlap(start_ms, end_ms, &overlapping) {
            return false;
        }
        let oth_seq: Vec<&str> = overlapping
            .iter()
            .flat_map(|o| o.tokens.iter().map(String::as_str))
            .collect();
        ordered_overlap_matches(me_tokens, &oth_seq, DROP_OVERLAP_RATIO)
    }

    fn trim_edge_bleed_sentences(&self, start_ms: i64, end_ms: i64, text: &str) -> String {
        let sentences = split_sentences(text);
        if sentences.len() < 2 {
            return text.to_string();
        }
        let overlapping = self.overlapping_others(start_ms, end_ms);
        if overlapping.is_empty() {
            return text.to_string();
        }
        let oth_seq: Vec<&str> = overlapping
            .iter()
            .flat_map(|o| o.tokens.iter().map(String::as_str))
            .collect();

        let is_edge_bleed = |sentence: &str| -> bool {
            let toks = norm_tokens(sentence);
            if toks.len() < MIN_FUZZY_WORDS {
                return false;
            }
            ordered_overlap_matches(&toks, &oth_seq, EDGE_CLAUSE_OVERLAP_RATIO)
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

/// Intersection length (ms) of `[me_start, me_end]` with `[o.start_ms, o.end_ms + BLEED_TAIL_MARGIN_MS]`.
fn span_overlap_ms(me_start: i64, me_end: i64, o: &OthersSegment) -> i64 {
    let ov_start = me_start.max(o.start_ms);
    let ov_end = me_end.min(o.end_ms.saturating_add(BLEED_TAIL_MARGIN_MS));
    (ov_end - ov_start).max(0)
}

/// True when the union of extended `Others` spans covers at least `MIN_TIME_OVERLAP_RATIO`
/// (`50%`) of `[me_start, me_end]`.
fn meets_time_overlap(me_start: i64, me_end: i64, overlapping: &[&OthersSegment]) -> bool {
    let me_dur = me_end - me_start;
    if me_dur <= 0 || overlapping.is_empty() {
        return false;
    }
    let mut covered = 0i64;
    let mut cur_start: Option<i64> = None;
    let mut cur_end = 0i64;
    for o in overlapping {
        let s = me_start.max(o.start_ms);
        let e = me_end.min(o.end_ms.saturating_add(BLEED_TAIL_MARGIN_MS));
        if e <= s {
            continue;
        }
        match cur_start {
            None => {
                cur_start = Some(s);
                cur_end = e;
            }
            Some(cs) if s <= cur_end => {
                cur_end = cur_end.max(e);
                let _ = cs;
            }
            Some(cs) => {
                covered += cur_end - cs;
                cur_start = Some(s);
                cur_end = e;
            }
        }
    }
    if let Some(cs) = cur_start {
        covered += cur_end - cs;
    }
    (covered as f32 / me_dur as f32) >= MIN_TIME_OVERLAP_RATIO
}

/// True when `me_tokens` matches `oth_seq` in chronological word order (via LCS ratio) AND
/// shares at least one contiguous `MIN_CONTIGUOUS_RUN`-word phrase, preventing bag-of-words
/// false positives when `Me` reuses topic words in a different sentence order.
fn ordered_overlap_matches(me_tokens: &[String], oth_seq: &[&str], min_ratio: f32) -> bool {
    if me_tokens.is_empty() || oth_seq.is_empty() {
        return false;
    }
    let lcs = lcs_len(me_tokens, oth_seq);
    if (lcs as f32 / me_tokens.len() as f32) < min_ratio {
        return false;
    }
    longest_contiguous_match(me_tokens, oth_seq) >= MIN_CONTIGUOUS_RUN
}

fn lcs_len(a: &[String], b: &[&str]) -> usize {
    let mut prev = vec![0usize; b.len() + 1];
    let mut curr = vec![0usize; b.len() + 1];
    for aw in a {
        curr[0] = 0;
        for (j, &bw) in b.iter().enumerate() {
            curr[j + 1] = if aw.as_str() == bw {
                prev[j] + 1
            } else {
                prev[j + 1].max(curr[j])
            };
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}

fn longest_contiguous_match(a: &[String], b: &[&str]) -> usize {
    let mut prev = vec![0usize; b.len() + 1];
    let mut curr = vec![0usize; b.len() + 1];
    let mut best = 0usize;
    for aw in a {
        curr[0] = 0;
        for (j, &bw) in b.iter().enumerate() {
            if aw.as_str() == bw {
                let run = prev[j] + 1;
                curr[j + 1] = run;
                if run > best {
                    best = run;
                }
            } else {
                curr[j + 1] = 0;
            }
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    best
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
            let white = ((state >> 32) as f32 / (u32::MAX as f32 / 2.0)) - 1.0;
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
        assert_eq!(WB_ENERGY_FRAMES, 34);
        assert_eq!(RIR_TAIL_FRAMES, 3);
        assert!((FAR_ACTIVE_RMS - 0.0005).abs() < 1e-7);
        assert!((MIC_ACTIVE_RMS - 0.0005).abs() < 1e-7);
        assert!((COHERENCE_ENTER - 0.52).abs() < 1e-7);
        assert!((COHERENCE_HOLD - 0.42).abs() < 1e-7);
        assert_eq!(HOLD_FRAMES, 4);
        assert!((ENERGY_RATIO_MAX - 0.65).abs() < 1e-7);
        assert_eq!(LOCK_LAG_TOLERANCE_DEC, 32);
        assert_eq!(LOCK_CONFIRM_HITS, 3);
        assert!((COUPLED_GAIN_HEADROOM - 2.0).abs() < 1e-7);
        assert!((COUPLED_MIN_RATIO - 0.12).abs() < 1e-7);
        assert!((COUPLED_GAIN_ALPHA - 0.20).abs() < 1e-7);
        assert!((COUPLED_PURE_BLEED_RHO - 0.72).abs() < 1e-7);
        assert!((UNLATCH_FAR_RMS - 0.02).abs() < 1e-7);
        assert!((UNLATCH_RATIO_FRAC - 0.04).abs() < 1e-7);
        assert_eq!(UNLATCH_SILENT_FRAMES, 10);
        assert_eq!(BLEED_TAIL_MARGIN_MS, 500);
        assert!((MIN_TIME_OVERLAP_RATIO - 0.50).abs() < 1e-7);
        assert!((DROP_OVERLAP_RATIO - 0.60).abs() < 1e-7);
        assert!((EDGE_CLAUSE_OVERLAP_RATIO - 0.75).abs() < 1e-7);
        assert_eq!(MIN_FUZZY_WORDS, 4);
        assert_eq!(MIN_CONTIGUOUS_RUN, 2);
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
        assert!(!gate.is_coupled());
        assert_eq!(out, far[..FRAME_SAMPLES * 2]);
    }

    #[test]
    fn audio_gate_suppresses_high_freq_sibilant_soft_bleed_and_unlatches_on_headphones() {
        let delay = 560; // 35 ms at 16 kHz
        let gain = 0.2512_f32; // -12 dB
        let mut gate = AudioBleedGate::new();

        // Phase 1: 0.5 s voiced speech bleed latches consistent-lag coupling.
        let far_voiced = synthetic_voice(SAMPLE_RATE / 2, 0x4242, 0.22);
        let mut mic_voiced = vec![0.0_f32; far_voiced.len()];
        for i in delay..far_voiced.len() {
            mic_voiced[i] = far_voiced[i - delay] * gain;
        }
        for (f, m) in far_voiced
            .chunks(FRAME_SAMPLES)
            .zip(mic_voiced.chunks(FRAME_SAMPLES))
        {
            gate.push_far(f);
            let _ = gate.filter_me(m);
        }
        assert!(
            gate.is_coupled(),
            "consistent delayed bleed must latch speaker coupling"
        );

        // Phase 2: 6 kHz sibilant/fricative burst (completely cancelled by 4-sample 4 kHz boxcar
        // decimation since 6 kHz aliases to 2 kHz alternating signs) must still be gated via the
        // wideband 16 kHz frame-energy coupling path.
        let sib_len = FRAME_SAMPLES * 8;
        let far_sib: Vec<f32> = (0..sib_len)
            .map(|i| {
                let phase = 2.0 * std::f32::consts::PI * 6_000.0 * (i as f32) / SAMPLE_RATE as f32;
                0.08 * phase.sin()
            })
            .collect();
        let mut mic_sib = vec![0.0_f32; sib_len];
        for i in delay..sib_len {
            mic_sib[i] = far_sib[i - delay] * gain;
        }
        let mut sib_out = Vec::with_capacity(sib_len);
        for (f, m) in far_sib
            .chunks(FRAME_SAMPLES)
            .zip(mic_sib.chunks(FRAME_SAMPLES))
        {
            gate.push_far(f);
            sib_out.extend(gate.filter_me(m));
        }
        assert!(
            rms(&sib_out[delay..]) < rms(&mic_sib[delay..]) * 0.10,
            "6 kHz sibilant bleed must be suppressed while coupled: in={}, out={}",
            rms(&mic_sib[delay..]),
            rms(&sib_out[delay..])
        );

        // Phase 3: Quiet -40 dBFS Others bleed (-52 dBFS at mic) must also be gated.
        let soft_len = FRAME_SAMPLES * 8;
        let far_soft = synthetic_voice(soft_len, 0x7777, 0.015);
        let mut mic_soft = vec![0.0_f32; soft_len];
        for i in delay..soft_len {
            mic_soft[i] = far_soft[i - delay] * gain;
        }
        let mut soft_out = Vec::with_capacity(soft_len);
        for (f, m) in far_soft
            .chunks(FRAME_SAMPLES)
            .zip(mic_soft.chunks(FRAME_SAMPLES))
        {
            gate.push_far(f);
            soft_out.extend(gate.filter_me(m));
        }
        assert!(
            rms(&soft_out[delay..]) < rms(&mic_soft[delay..]) * 0.15,
            "quiet -40 dBFS bleed must be suppressed: in={}, out={}",
            rms(&mic_soft[delay..]),
            rms(&soft_out[delay..])
        );

        // Phase 4: Mid-meeting headphone plug-in (loud Others, zero mic echo for >300 ms) must
        // auto-unlatch coupling so subsequent headphone speech is never suppressed.
        let far_hp = synthetic_voice(FRAME_SAMPLES * 14, 0x8888, 0.25);
        let silent_mic = vec![0.0_f32; far_hp.len()];
        for (f, m) in far_hp
            .chunks(FRAME_SAMPLES)
            .zip(silent_mic.chunks(FRAME_SAMPLES))
        {
            gate.push_far(f);
            let _ = gate.filter_me(m);
        }
        assert!(
            !gate.is_coupled(),
            "loud Others with silent mic (>300 ms) must auto-unlatch coupling on headphone switch"
        );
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
        assert_eq!(
            retro,
            vec![RetroBleedSegment {
                seg_id: 42,
                start_ms: 26_500,
                end_ms: 30_000,
            }]
        );
    }

    #[test]
    fn transcript_filter_keeps_reordered_and_scattered_word_bag_matches() {
        let mut filter = TranscriptBleedFilter::new();
        let _ = filter.record_others_and_find_retro_bleed(
            10_000,
            15_000,
            "First check the logs then restart the server.",
        );
        // Same bag of words in opposite order -> genuine Me reply, MUST BE KEPT.
        let reordered = "Restart the server first, then check the logs.";
        assert_eq!(
            filter.filter_me(10_500, 14_800, reordered),
            BleedDecision::Keep(reordered.to_string())
        );

        let _ = filter.record_others_and_find_retro_bleed(
            20_000,
            26_000,
            "Should we cut the beta release before the design review on Thursday?",
        );
        let swapped_clauses =
            "On Thursday the design review happens before we cut the beta release.";
        assert_eq!(
            filter.filter_me(20_400, 25_600, swapped_clauses),
            BleedDecision::Keep(swapped_clauses.to_string())
        );

        // Scattered words appearing in order without any contiguous 2-word match -> KEPT.
        let _ = filter.record_others_and_find_retro_bleed(
            30_000,
            36_000,
            "We really need to review the whole plan and make sure everything stays on track today.",
        );
        let scattered = "We need the plan stays today.";
        assert_eq!(
            filter.filter_me(30_200, 34_000, scattered),
            BleedDecision::Keep(scattered.to_string())
        );
    }

    #[test]
    fn transcript_filter_requires_real_time_overlap_for_replies_live_and_retro() {
        let others_ship = "We should ship the build on Friday after the review.";
        let reply_ship = "Okay, so we ship on Friday.";
        let others_week = "Do you think we can do that by the end of the week?";
        let reply_week = "Yes, I think we can do that by the end of the week.";

        // 1. Live path: replies spoken AFTER Others ends -> KEEP (even within 500 ms gap,
        //    since overlap with [o.start, o.end + 500] is strictly < 50% of Me's duration).
        let mut live = TranscriptBleedFilter::new();
        let _ = live.record_others_and_find_retro_bleed(10_000, 15_000, others_ship);
        let _ = live.record_others_and_find_retro_bleed(20_000, 25_000, others_week);

        assert_eq!(
            live.filter_me(15_200, 17_200, reply_ship),
            BleedDecision::Keep(reply_ship.to_string()),
            "reply after Others must be kept"
        );
        assert_eq!(
            live.filter_me(25_100, 27_500, reply_week),
            BleedDecision::Keep(reply_week.to_string()),
            "end-of-week reply after Others must be kept"
        );

        // 2. Live path: same text OVERLAPPING Others in time (>= 50% of Me's duration) -> DROP.
        assert_eq!(
            live.filter_me(11_000, 14_500, reply_ship),
            BleedDecision::Drop,
            "overlapping echo of Others must be dropped"
        );
        assert_eq!(
            live.filter_me(20_500, 24_800, reply_week),
            BleedDecision::Drop,
            "overlapping end-of-week echo must be dropped"
        );

        // 3. Exact 50% overlap and 500 ms tail boundary pins.
        //    Others = 10_000..15_000 -> extended 10_000..15_500.
        //    Me = 14_500..16_600 (dur=2100, ov=1000 -> 47.6% < 50%) -> KEEP.
        assert_eq!(
            live.filter_me(14_500, 16_600, reply_ship),
            BleedDecision::Keep(reply_ship.to_string())
        );
        //    Me = 14_500..16_400 (dur=1900, ov=1000 -> 52.6% >= 50%) -> DROP.
        assert_eq!(
            live.filter_me(14_500, 16_400, reply_ship),
            BleedDecision::Drop
        );
        //    Me = 15_600..16_600 (starts 600 ms after Others end, beyond 500 ms tail) -> KEEP.
        assert_eq!(
            live.filter_me(15_600, 16_600, reply_ship),
            BleedDecision::Keep(reply_ship.to_string())
        );

        // 4. Retro path: Me arrives before Others.
        //    id 101: reply after Others -> MUST BE KEPT (not returned in retro).
        //    id 102: same text overlapping Others -> MUST BE RETRO-DELETED.
        //    id 103: end-of-week reply after Others -> MUST BE KEPT.
        //    id 104: end-of-week overlapping Others -> MUST BE RETRO-DELETED.
        let mut retro = TranscriptBleedFilter::new();
        retro.record_me(101, 15_200, 17_200, reply_ship);
        retro.record_me(102, 11_000, 14_500, reply_ship);
        retro.record_me(103, 25_100, 27_500, reply_week);
        retro.record_me(104, 20_500, 24_800, reply_week);

        let removed_ship = retro.record_others_and_find_retro_bleed(10_000, 15_000, others_ship);
        assert_eq!(
            removed_ship,
            vec![RetroBleedSegment {
                seg_id: 102,
                start_ms: 11_000,
                end_ms: 14_500,
            }],
            "retro path must keep post-Others reply (101) and delete overlapping echo (102)"
        );

        let removed_week = retro.record_others_and_find_retro_bleed(20_000, 25_000, others_week);
        assert_eq!(
            removed_week,
            vec![RetroBleedSegment {
                seg_id: 104,
                start_ms: 20_500,
                end_ms: 24_800,
            }],
            "retro path must keep post-Others end-of-week reply (103) and delete overlapping echo (104)"
        );
    }

    #[test]
    fn coupled_lock_fallback_passes_soft_double_talk_above_coupled_limit() {
        let delay = 560; // 35 ms at 16 kHz
        let gain = 0.2512_f32; // -12 dB bleed (energy gain ~0.063 -> coupled_limit ~0.158)
        let mut gate = AudioBleedGate::new();

        // Phase 1: latch coupling on pure -12 dB bleed.
        let far_lock = synthetic_voice(SAMPLE_RATE / 2, 0xA5A5, 0.24);
        let mut mic_lock = vec![0.0_f32; far_lock.len()];
        for i in delay..far_lock.len() {
            mic_lock[i] = far_lock[i - delay] * gain;
        }
        for (f, m) in far_lock
            .chunks(FRAME_SAMPLES)
            .zip(mic_lock.chunks(FRAME_SAMPLES))
        {
            gate.push_far(f);
            let _ = gate.filter_me(m);
        }
        assert!(
            gate.is_coupled(),
            "pure delayed bleed must latch speaker coupling first"
        );

        // Phase 2: soft near-end double-talk whose energy ratio (~0.30) sits strictly BELOW
        // ENERGY_RATIO_MAX (0.65) so the coherence branch does not early-return, yet strictly
        // ABOVE coupled_limit (~0.158). Must pass through the coupled-lock fallback unmuted.
        let dt_len = FRAME_SAMPLES * 20;
        let far_dt = synthetic_voice(dt_len, 0x3333, 0.24);
        let soft_near = synthetic_voice(dt_len, 0x7771, 0.13);
        let mut mic_dt = soft_near.clone();
        for i in delay..dt_len {
            mic_dt[i] = (mic_dt[i] + far_dt[i - delay] * gain).clamp(-0.98, 0.98);
        }
        let gated_before = gate.gated_frames();
        let mut dt_out = Vec::with_capacity(dt_len);
        for (f, m) in far_dt
            .chunks(FRAME_SAMPLES)
            .zip(mic_dt.chunks(FRAME_SAMPLES))
        {
            gate.push_far(f);
            dt_out.extend(gate.filter_me(m));
        }
        let gated_during_dt = gate.gated_frames() - gated_before;
        assert!(
            rms(&dt_out[delay..]) > rms(&mic_dt[delay..]) * 0.80,
            "soft double-talk above coupled_limit must pass unmuted: in={}, out={}, gated={}/20",
            rms(&mic_dt[delay..]),
            rms(&dt_out[delay..]),
            gated_during_dt
        );
        assert!(
            gated_during_dt <= 3,
            "soft double-talk above coupled_limit must not be muted by coupled fallback (gated={gated_during_dt}/20)"
        );
    }
}

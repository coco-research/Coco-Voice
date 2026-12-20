//! Me track for a meeting: a second [`AudioRecorder`] on the input device the
//! user already picked, opened with [`VadPolicy::Disabled`], appending every
//! 16 kHz sample to `{app_data_dir}/meetings/{id}/mic.wav`.
//!
//! Dictation keeps its own recorder and its own `RecordingState`. Nothing here
//! calls `try_start_recording` or touches that state. The one thing this module
//! shares with dictation is the microphone, so a device change is refused by
//! [`crate::managers::audio::mic_change_refusal`] for as long as the Me track
//! holds it.
//!
//! VAD off is the point. With an offline or streaming policy the recorder drops
//! noise frames (`recorder.rs`), so the Me file would lose its place on the
//! meeting clock. Silero runs only in the chunker.

#![cfg(feature = "meetings")]

use anyhow::{anyhow, Result};
use cpal::traits::{DeviceTrait, HostTrait};
use log::{info, warn};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, RwLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use tauri::AppHandle;

use crate::audio_toolkit::audio::AppendWav;
use crate::audio_toolkit::{
    get_cpal_host, list_input_devices, AudioRecorder, StreamErrorKind, VadPolicy,
};
use crate::settings::get_settings;

/// mic.wav is 16 kHz mono 16-bit, the meeting format. The recorder resamples
/// the device to this rate before the audio callback sees a frame.
pub const TRACK_RATE: u32 = 16_000;

/// Silent samples per millisecond in mic.wav. Exact at 16 kHz, so a gap of
/// N milliseconds is `N * SAMPLES_PER_MS` zeros in the file.
const SAMPLES_PER_MS: u64 = TRACK_RATE as u64 / 1_000;
const _: () = assert!(TRACK_RATE % 1_000 == 0, "TRACK_RATE must be whole kHz");

/// Upper bound on one silence append, so a long gap is written in pieces
/// (32 KiB each) instead of one buffer.
const SILENCE_CHUNK: usize = 16_000;

/// How many Me tracks hold the microphone. Process-wide because the device is:
/// dictation opens the same one, so a swap restarts both streams and drops
/// whatever was in flight. One meeting at a time is the rule, so this is 0 or 1
/// in practice; a count keeps it exact if a start is retried.
static MIC_HOLDERS: AtomicUsize = AtomicUsize::new(0);

/// True while a meeting's Me track holds the microphone.
pub fn mic_recording_active() -> bool {
    MIC_HOLDERS.load(Ordering::SeqCst) > 0
}

/// The microphone is one device, and dictation and the Me track both open and
/// close streams on it. Without this gate the check-then-act pairs ("is a
/// device change allowed?" then restart, and "hold the microphone" then open)
/// can interleave, so a take starts between the check and the restart and its
/// buffer is dropped. The gate makes each pair one step.
///
/// Lock order is the AudioManager `state` lock, then this gate. Nothing in this
/// module takes `state`, so the order cannot invert.
static MIC_GATE: Mutex<()> = Mutex::new(());

/// Serializes microphone open/close across dictation and the Me track. A
/// poisoned lock is recovered: the gate guards no data of its own.
pub(crate) fn lock_mic_gate() -> std::sync::MutexGuard<'static, ()> {
    MIC_GATE.lock().unwrap_or_else(|e| e.into_inner())
}

/// A stretch where the Me track kept no audio, in milliseconds since the Me
/// track started, on a monotonic clock (`Instant`). Because `MicTrack::resume`
/// fills the hole with silence, `start_ms` and `end_ms` are also sample
/// positions in `mic.wav`, the same timeline the Others track's file uses (its
/// position is samples since it started).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MicGap {
    pub start_ms: u64,
    pub end_ms: u64,
}

/* ──────────────────────────────────────────────────────────────── */

/// The sample path and its bookkeeping, kept free of cpal and Tauri so a test
/// can drive it with generated PCM.
struct MicTrack {
    wav: AppendWav,
    /// The meeting clock. Gaps are measured from here.
    started: Instant,
    /// Set while the recorder is closed or dead: samples are dropped, and the
    /// hole is what the gap records. `resume` fills it with silence, so the
    /// file falls no further behind the meeting clock.
    paused: bool,
    gaps: Vec<MicGap>,
    /// Silence already written for the open gap, so a retried resume after a
    /// failed write adds only what is still missing.
    padded: u64,
}

impl MicTrack {
    fn started_at(wav: AppendWav, started: Instant) -> Self {
        Self {
            wav,
            started,
            paused: false,
            gaps: Vec::new(),
            padded: 0,
        }
    }

    fn elapsed_ms(&self) -> u64 {
        u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    /// What the cpal callback calls, once per 16 kHz frame, while the recorder
    /// runs `VadPolicy::Disabled` (every frame forwarded, silence included).
    /// While paused the samples are dropped; `resume` fills the hole with
    /// silence so a file position stays a meeting time. f32 to i16 is the whole
    /// conversion: the stream is already 16 kHz mono.
    fn push(&mut self, samples: &[f32]) -> Result<()> {
        if self.paused {
            return Ok(());
        }
        let pcm: Vec<i16> = samples
            .iter()
            .map(|s| (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16)
            .collect();
        self.wav.append(&pcm)
    }

    /// Stop keeping samples and open a gap at the current meeting time.
    fn pause(&mut self) {
        if self.paused {
            return;
        }
        self.paused = true;
        self.padded = 0;
        let at = self.elapsed_ms();
        self.gaps.push(MicGap {
            start_ms: at,
            end_ms: at,
        });
    }

    /// Close the open gap at the current meeting time and write the gap out as
    /// silence, so a later sample sits at the same offset in `mic.wav` as it
    /// does on the meeting clock. Called on a reopen and on stop, so `gaps()` is
    /// right whether the track came back or not.
    fn resume(&mut self) -> Result<()> {
        if !self.paused {
            return Ok(());
        }
        // Write first, then close the gap: a failed write leaves the track
        // paused with its gap open, so the caller's error state stays true.
        let now = self.elapsed_ms();
        let start = self.gaps.last().map_or(now, |gap| gap.start_ms);
        let end = now.max(start);
        let mut silence = ((end - start) * SAMPLES_PER_MS).saturating_sub(self.padded);
        let zeros = [0i16; SILENCE_CHUNK];
        while silence > 0 {
            let n = silence.min(SILENCE_CHUNK as u64) as usize;
            self.wav.append(&zeros[..n])?;
            silence -= n as u64;
            self.padded += n as u64;
        }
        if let Some(gap) = self.gaps.last_mut() {
            gap.end_ms = end;
        }
        self.paused = false;
        Ok(())
    }
}

enum FrameOutcome {
    Written,
    Paused,
    WriteFailed,
}

/// One recorder frame: keep it, or on the first write error pause the track
/// (which records the gap) and set the error text. A paused track returns
/// without touching the writer, so the failure is logged once, not per frame.
fn record_frame(
    track: &Mutex<MicTrack>,
    error: &Mutex<Option<String>>,
    frame: &[f32],
) -> FrameOutcome {
    let mut track = track.lock().unwrap_or_else(|e| e.into_inner());
    if track.paused {
        return FrameOutcome::Paused;
    }
    if let Err(e) = track.push(frame) {
        let reason = format!("{e:#}");
        track.pause();
        drop(track);
        *error.lock().unwrap_or_else(|e| e.into_inner()) = Some(reason.clone());
        warn!("meeting mic paused after a write error: {reason}");
        return FrameOutcome::WriteFailed;
    }
    FrameOutcome::Written
}

/// One enumerated input, without the cpal handle, so the choice can be tested.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ListedMic {
    pub name: String,
    pub is_default: bool,
}

/// Which input Me will open. `index` is into the list that was passed in;
/// `None` means the recorder's own default device.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct MicChoice {
    pub name: Option<String>,
    pub fell_back: bool,
    pub index: Option<usize>,
}

/// `selected` missing from the list, or the list itself failing, is a fallback
/// to the default. No selected mic is not a fallback: the default was the choice.
pub(crate) fn choose_mic(selected: Option<&str>, listed: Result<&[ListedMic], ()>) -> MicChoice {
    let Ok(devices) = listed else {
        return MicChoice {
            name: None,
            fell_back: selected.is_some(),
            index: None,
        };
    };
    let default_name = devices
        .iter()
        .find(|device| device.is_default)
        .map(|device| device.name.clone());
    if let Some(wanted) = selected {
        if let Some((index, device)) = devices
            .iter()
            .enumerate()
            .find(|(_, device)| device.name == wanted)
        {
            return MicChoice {
                name: Some(device.name.clone()),
                fell_back: false,
                index: Some(index),
            };
        }
        return MicChoice {
            name: default_name,
            fell_back: true,
            index: None,
        };
    }
    MicChoice {
        name: default_name,
        fell_back: false,
        index: None,
    }
}

fn resolve_input(selected: Option<&str>) -> (Option<cpal::Device>, MicChoice) {
    let devices = match list_input_devices() {
        Ok(devices) => devices,
        Err(e) => {
            if selected.is_some() {
                warn!("meeting mic: device list failed, using the default: {e}");
            }
            return (None, choose_mic(selected, Err(())));
        }
    };
    let listed: Vec<ListedMic> = devices
        .iter()
        .map(|device| ListedMic {
            name: device.name.clone(),
            is_default: device.is_default,
        })
        .collect();
    let choice = choose_mic(selected, Ok(&listed));
    if choice.fell_back {
        warn!("meeting mic fell back to the default input");
    }
    let device = choice
        .index
        .and_then(|index| devices.into_iter().nth(index).map(|device| device.device));
    (device, choice)
}

/* ──────────────────────────────────────────────────────────────── */

type MicFrameHook = Arc<dyn Fn(&[f32]) + Send + Sync>;
type MicErrorHook = Arc<dyn Fn(StreamErrorKind) + Send + Sync>;

trait LiveMicStream: Send {
    fn close(&mut self) -> Result<()>;
}

impl LiveMicStream for AudioRecorder {
    fn close(&mut self) -> Result<()> {
        AudioRecorder::close(self)
            .map_err(|e| anyhow!("Failed to close the meeting microphone: {e}"))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum DeviceProbe {
    Present { sample_rate: Option<u32> },
    Missing(String),
}

type OpenedMic = (Box<dyn LiveMicStream>, MicChoice, Option<u32>);

trait MicStreamOps: Send + Sync {
    fn open_stream(
        &self,
        selected: Option<&str>,
        on_frame: MicFrameHook,
        on_error: MicErrorHook,
    ) -> Result<OpenedMic>;
    fn probe_device(&self, selected: Option<&str>, active_mic: Option<&str>) -> DeviceProbe;
}

struct CpalMicOps;

impl MicStreamOps for CpalMicOps {
    fn open_stream(
        &self,
        selected: Option<&str>,
        on_frame: MicFrameHook,
        on_error: MicErrorHook,
    ) -> Result<OpenedMic> {
        let (device, choice) = resolve_input(selected);
        let mut recorder = AudioRecorder::new()
            .map_err(|e| anyhow!("Failed to create the meeting recorder: {e}"))?
            .with_audio_callback(move |frame: &[f32]| on_frame(frame))
            .with_stream_error_callback(move |kind| on_error(kind));
        recorder
            .open(device)
            .map_err(|e| anyhow!("Failed to open the meeting microphone: {e}"))?;
        recorder
            .start(VadPolicy::Disabled)
            .map_err(|e| anyhow!("Failed to start the meeting microphone: {e}"))?;
        let rate = recorder.sample_rate();
        Ok((Box::new(recorder), choice, rate))
    }

    fn probe_device(&self, selected: Option<&str>, active_mic: Option<&str>) -> DeviceProbe {
        let rate = |d: &cpal::Device| d.default_input_config().ok().map(|c| c.sample_rate().0);
        let Ok(devices) = list_input_devices() else {
            return match get_cpal_host().default_input_device() {
                Some(d) => DeviceProbe::Present {
                    sample_rate: rate(&d),
                },
                None => DeviceProbe::Missing("no input device available".into()),
            };
        };
        if let Some(wanted) = selected.filter(|w| active_mic == Some(*w)) {
            return match devices.iter().find(|d| d.name == wanted) {
                Some(d) => DeviceProbe::Present {
                    sample_rate: rate(&d.device),
                },
                None => DeviceProbe::Missing(format!("microphone '{wanted}' disconnected")),
            };
        }
        match devices.iter().find(|d| d.is_default) {
            Some(d) if active_mic.is_some_and(|a| a != d.name) => {
                DeviceProbe::Missing(format!("default input device changed to '{}'", d.name))
            }
            Some(d) => DeviceProbe::Present {
                sample_rate: rate(&d.device),
            },
            None => DeviceProbe::Missing("no input device available".into()),
        }
    }
}

/// (poll_interval, initial_backoff, max_backoff) for the non-realtime watcher.
type WatchTimings = (Duration, Duration, Duration);
const DEFAULT_WATCH: WatchTimings = (
    Duration::from_secs(2),
    Duration::from_millis(250),
    Duration::from_secs(5),
);

struct WatchSignal {
    stopped: bool,
    pending_error: Option<(u64, String)>,
    wake_seq: u64,
}

// The meeting controller (PR6) constructs this; until then only tests use it.
#[allow(dead_code)]
pub struct MeetingMic {
    path: PathBuf,
    /// The device the user picked, or `None` for the system default (the
    /// recorder resolves that itself, cheaply).
    device_name: Option<String>,
    track: Arc<Mutex<MicTrack>>,
    /// `None` while paused. Rebuilt, never reused: the recorder caches its
    /// stream config by device name, so reusing it after a rate change would
    /// hand back the old rate.
    recorder: Arc<Mutex<Option<Box<dyn LiveMicStream>>>>,
    /// Why the Me track is paused, for the meeting screen. Shared with the
    /// audio callback, which sets it on the first write error.
    error: Arc<Mutex<Option<String>>>,
    held: AtomicBool,
    /// The input actually opened. Set when the stream starts.
    mic_name: Arc<Mutex<Option<String>>>,
    sample_rate: Arc<Mutex<Option<u32>>>,
    fell_back: Arc<AtomicBool>,
    write_failed: Arc<AtomicBool>,
    user_paused: Arc<RwLock<bool>>,
    on_samples: Arc<Mutex<Option<Arc<dyn Fn(&[f32]) + Send + Sync>>>>,
    ops: Arc<dyn MicStreamOps>,
    watch_cfg: WatchTimings,
    watch_sig: Arc<Mutex<WatchSignal>>,
    watch_cvar: Arc<Condvar>,
    stream_gen: Arc<AtomicU64>,
    watcher: Mutex<Option<JoinHandle<()>>>,
    is_watcher_handle: bool,
}

#[allow(dead_code)]
impl MeetingMic {
    /// Create `{app_data_dir}/meetings/{id}/mic.wav` and open the second
    /// recorder on the user's selected input with VAD disabled.
    ///
    /// `Err` only when the meeting folder or the file cannot be created: with
    /// no file there is no track. A device that refuses to open is not an
    /// error, because nothing else in the meeting may stop for it: the track
    /// comes back paused, with a gap, and `error()` says why.
    pub fn open(app: &AppHandle, meeting_id: i64) -> Result<Self> {
        let dir = crate::portable::app_data_dir(app)?
            .join("meetings")
            .join(meeting_id.to_string());
        fs::create_dir_all(&dir)?;
        let mic = Self::from_wav(
            dir.join("mic.wav"),
            get_settings(app).selected_microphone.clone(),
            Instant::now(),
        )?;
        mic.arm();
        info!(
            "meeting {meeting_id}: me track at {} (VAD off)",
            mic.path().display()
        );
        Ok(mic)
    }

    pub(crate) fn from_wav(
        path: PathBuf,
        device_name: Option<String>,
        started: Instant,
    ) -> Result<Self> {
        Self::from_wav_with_ops(
            path,
            device_name,
            started,
            Arc::new(CpalMicOps),
            DEFAULT_WATCH,
        )
    }

    fn from_wav_with_ops(
        path: PathBuf,
        device_name: Option<String>,
        started: Instant,
        ops: Arc<dyn MicStreamOps>,
        watch_cfg: WatchTimings,
    ) -> Result<Self> {
        let wav = AppendWav::create(&path)?;
        Ok(Self {
            path,
            device_name,
            track: Arc::new(Mutex::new(MicTrack::started_at(wav, started))),
            recorder: Arc::new(Mutex::new(None)),
            error: Arc::new(Mutex::new(None)),
            held: AtomicBool::new(false),
            mic_name: Arc::new(Mutex::new(None)),
            sample_rate: Arc::new(Mutex::new(None)),
            fell_back: Arc::new(AtomicBool::new(false)),
            write_failed: Arc::new(AtomicBool::new(false)),
            user_paused: Arc::new(RwLock::new(false)),
            on_samples: Arc::new(Mutex::new(None)),
            ops,
            watch_cfg,
            watch_sig: Arc::new(Mutex::new(WatchSignal {
                stopped: false,
                pending_error: None,
                wake_seq: 0,
            })),
            watch_cvar: Arc::new(Condvar::new()),
            stream_gen: Arc::new(AtomicU64::new(0)),
            watcher: Mutex::new(None),
            is_watcher_handle: false,
        })
    }

    /// Lightweight clone sharing all live state (but not `held` / `watcher`)
    /// for the non-realtime recovery thread.
    fn watch_handle(&self) -> Self {
        Self {
            path: self.path.clone(),
            device_name: self.device_name.clone(),
            track: Arc::clone(&self.track),
            recorder: Arc::clone(&self.recorder),
            error: Arc::clone(&self.error),
            held: AtomicBool::new(false),
            mic_name: Arc::clone(&self.mic_name),
            sample_rate: Arc::clone(&self.sample_rate),
            fell_back: Arc::clone(&self.fell_back),
            write_failed: Arc::clone(&self.write_failed),
            user_paused: Arc::clone(&self.user_paused),
            on_samples: Arc::clone(&self.on_samples),
            ops: Arc::clone(&self.ops),
            watch_cfg: self.watch_cfg,
            watch_sig: Arc::clone(&self.watch_sig),
            watch_cvar: Arc::clone(&self.watch_cvar),
            stream_gen: Arc::clone(&self.stream_gen),
            watcher: Mutex::new(None),
            is_watcher_handle: true,
        }
    }

    fn is_stopped(&self) -> bool {
        self.watch_sig
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .stopped
    }

    /// Samples that were written to mic.wav. The meeting session feeds its chunker.
    pub(crate) fn set_on_samples(&self, hook: Arc<dyn Fn(&[f32]) + Send + Sync>) {
        *self
            .on_samples
            .lock()
            .unwrap_or_else(|err| err.into_inner()) = Some(hook);
    }

    /// Hold the microphone and start the stream under the mic gate. A device
    /// that refuses pauses the track; it does not fail the rest of the meeting.
    pub(crate) fn arm(&self) {
        {
            let _gate = lock_mic_gate();
            self.hold_microphone();
            if let Err(e) = self.start_stream() {
                self.fail(&e);
            }
        }
        self.start_watcher();
    }

    fn start_watcher(&self) {
        let mut slot = self.watcher.lock().unwrap_or_else(|e| e.into_inner());
        if slot.is_some() || self.is_stopped() {
            return;
        }
        let mic = self.watch_handle();
        *slot = Some(thread::spawn(move || watch_loop(mic)));
    }

    pub fn mic_name(&self) -> Option<String> {
        self.mic_name
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    pub fn fell_back(&self) -> bool {
        self.fell_back.load(Ordering::Relaxed)
    }

    pub fn write_failed(&self) -> bool {
        self.write_failed.load(Ordering::Relaxed)
    }

    /// Push one frame by hand, with no device. The callback below reaches this
    /// through `record_frame`; frames arrive untouched because the recorder
    /// runs `VadPolicy::Disabled`, and tests feed generated PCM here.
    pub fn set_user_paused(&self, paused: bool) {
        *self.user_paused.write().unwrap_or_else(|p| p.into_inner()) = paused;
    }

    pub fn is_user_paused(&self) -> bool {
        *self.user_paused.read().unwrap_or_else(|p| p.into_inner())
    }

    pub fn push(&self, samples: &[f32]) -> Result<()> {
        let paused = self.user_paused.read().unwrap_or_else(|p| p.into_inner());
        if *paused {
            return Ok(());
        }
        self.track
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(samples)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Gaps recorded so far, in order. This is what the meeting screen shows,
    /// and what a later PR writes beside the segments.
    pub fn gaps(&self) -> Vec<MicGap> {
        self.track
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .gaps
            .clone()
    }

    pub fn is_paused(&self) -> bool {
        self.track.lock().unwrap_or_else(|p| p.into_inner()).paused
    }

    /// Why the Me track is paused, if it is.
    pub fn error(&self) -> Option<String> {
        self.error.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    /// The stream died: device unplugged, cpal error, or a Bluetooth profile
    /// switch the recorder did not survive. Pause, keep the gap, let go of the
    /// recorder. Others keeps running; `reopen` brings Me back.
    pub fn on_stream_died(&self, reason: &str) {
        {
            let _gate = lock_mic_gate();
            self.close_stream();
        }
        self.fail(&anyhow!("{reason}"));
    }

    /// Like `on_stream_died`, but checks `stream_gen` under the mic gate so an
    /// error queued from an older generation cannot close or pause a stream
    /// opened concurrently by `reopen`.
    fn on_stream_died_gen(&self, expected_gen: u64, reason: &str) -> bool {
        let _gate = lock_mic_gate();
        if self.stream_gen.load(Ordering::SeqCst) != expected_gen {
            return false;
        }
        self.close_stream();
        self.fail(&anyhow!("{reason}"));
        true
    }

    /// The input rate changed under the recorder (a Bluetooth headset dropping
    /// to 8 or 16 kHz when its mic opens). Rebuild the recorder at the new rate
    /// and record a gap; Others is untouched.
    pub fn on_input_rate_changed(&self, new_rate: u32) -> Result<()> {
        info!("meeting mic input rate changed to {new_rate} Hz; reopening and marking a gap");
        self.on_stream_died(&format!("input sample rate changed to {new_rate} Hz"));
        self.reopen()
    }

    fn on_input_rate_changed_gen(&self, gen: u64, new_rate: u32) -> Result<()> {
        if self.on_stream_died_gen(gen, &format!("input sample rate changed to {new_rate} Hz")) {
            self.reopen()
        } else {
            Ok(())
        }
    }

    /// Reopen after a pause and close the gap. On failure the track stays
    /// paused and the gap stays open, so a later success covers the whole hole.
    pub fn reopen(&self) -> Result<()> {
        let restarted = {
            let _gate = lock_mic_gate();
            if self.is_stopped() {
                return Err(anyhow!("meeting mic stopped"));
            }
            self.close_stream();
            self.start_stream()
        };
        if self.is_stopped() {
            let _gate = lock_mic_gate();
            self.close_stream();
            return Err(anyhow!("meeting mic stopped"));
        }
        match restarted {
            Ok(()) => {
                *self.error.lock().unwrap_or_else(|p| p.into_inner()) = None;
                // Drop the track lock before `fail`, which takes it again.
                let resumed = self
                    .track
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .resume();
                if let Err(e) = resumed {
                    self.fail(&e);
                    return Err(e);
                }
                Ok(())
            }
            Err(e) => {
                self.fail(&e);
                Err(e)
            }
        }
    }

    /// Stop the recorder and let go of the microphone. The file stays; the last
    /// one-second flush is the durable point.
    pub fn stop(&self) {
        // Wake and join the watcher BEFORE taking the mic gate so an in-flight
        // reopen attempt cannot deadlock with stop().
        {
            let mut sig = self.watch_sig.lock().unwrap_or_else(|e| e.into_inner());
            sig.stopped = true;
            sig.wake_seq = sig.wake_seq.wrapping_add(1);
            self.watch_cvar.notify_all();
        }
        // Drop the watcher-slot lock before joining so a concurrent arm/stop
        // never blocks on the slot lock while the watcher unwinds.
        let handle = self
            .watcher
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
        // Close first, then release: the reverse order would advertise the
        // device as free while the old stream still holds it. Both under the
        // gate so a device change cannot land in between.
        {
            let _gate = lock_mic_gate();
            self.close_stream();
            self.release_microphone();
        }
        let mut track = self.track.lock().unwrap_or_else(|p| p.into_inner());
        if let Err(e) = track.resume() {
            self.write_failed.store(true, Ordering::Relaxed);
            warn!("meeting mic resume failed: {e:#}");
            *self.error.lock().unwrap_or_else(|p| p.into_inner()) =
                Some(format!("mic.wav is short of the last gap: {e:#}"));
        }
        if let Err(e) = track.wav.flush() {
            self.write_failed.store(true, Ordering::Relaxed);
            warn!("meeting mic flush failed: {e:#}");
            *self.error.lock().unwrap_or_else(|p| p.into_inner()) =
                Some(format!("mic.wav final flush failed: {e:#}"));
        }
    }

    /* ---------- device ------------------------------------------------------ */

    /// Open the second recorder with VAD off and start it. Callers hold
    /// `lock_mic_gate()`. A fresh recorder every time: its config cache is
    /// keyed by device name, so a Bluetooth rate change must not reuse the old one.
    fn start_stream(&self) -> Result<()> {
        let track = Arc::clone(&self.track);
        let error = Arc::clone(&self.error);
        let failed = Arc::clone(&self.write_failed);
        let user_paused = Arc::clone(&self.user_paused);
        let on_samples = Arc::clone(&self.on_samples);
        let gen = self.stream_gen.fetch_add(1, Ordering::SeqCst) + 1;
        let stream_gen = Arc::clone(&self.stream_gen);
        let watch_sig = Arc::clone(&self.watch_sig);
        let watch_cvar = Arc::clone(&self.watch_cvar);
        let on_error: MicErrorHook = Arc::new(move |kind: StreamErrorKind| {
            if stream_gen.load(Ordering::SeqCst) != gen {
                return;
            }
            let mut sig = watch_sig.lock().unwrap_or_else(|e| e.into_inner());
            if !sig.stopped && sig.pending_error.is_none() {
                sig.pending_error = Some((gen, kind.reason().to_string()));
                sig.wake_seq = sig.wake_seq.wrapping_add(1);
                watch_cvar.notify_all();
            }
        });
        let (stream, choice, rate) = self.ops.open_stream(
            self.device_name.as_deref(),
            Arc::new(move |frame: &[f32]| {
                let paused = user_paused.read().unwrap_or_else(|p| p.into_inner());
                if *paused {
                    return;
                }
                // Runs on the recorder's consumer thread, not the cpal callback.
                // Never panic: a poisoned lock is recovered. The first write
                // error pauses the track and records why, so `is_paused()` and
                // `error()` agree with the file. A paused track is skipped, so
                // that log line appears once, not once per frame.
                match record_frame(&track, &error, frame) {
                    FrameOutcome::Written => {
                        if let Some(hook) = on_samples
                            .lock()
                            .unwrap_or_else(|err| err.into_inner())
                            .clone()
                        {
                            hook(frame);
                        }
                    }
                    FrameOutcome::WriteFailed => {
                        failed.store(true, Ordering::Relaxed);
                    }
                    FrameOutcome::Paused => {}
                }
            }),
            on_error,
        )?;
        *self.mic_name.lock().unwrap_or_else(|err| err.into_inner()) = choice.name;
        *self.sample_rate.lock().unwrap_or_else(|e| e.into_inner()) = rate;
        self.fell_back.store(choice.fell_back, Ordering::Relaxed);
        *self.recorder.lock().unwrap_or_else(|p| p.into_inner()) = Some(stream);
        Ok(())
    }

    /// Pause the Me track and record the hole. Nothing else stops: the Others
    /// track, dictation, and the meeting row are not ours to stop.
    fn fail(&self, reason: &anyhow::Error) {
        self.track.lock().unwrap_or_else(|p| p.into_inner()).pause();
        *self.error.lock().unwrap_or_else(|p| p.into_inner()) = Some(format!("{reason:#}"));
        warn!("meeting mic paused: {reason:#}");
    }

    fn close_stream(&self) {
        self.stream_gen.fetch_add(1, Ordering::SeqCst);
        if let Some(mut recorder) = self
            .recorder
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            if let Err(e) = recorder.close() {
                warn!("meeting mic close failed: {e}");
            }
        }
    }

    fn hold_microphone(&self) {
        if !self.held.swap(true, Ordering::SeqCst) {
            MIC_HOLDERS.fetch_add(1, Ordering::SeqCst);
        }
    }

    fn release_microphone(&self) {
        if self.held.swap(false, Ordering::SeqCst) {
            let _ = MIC_HOLDERS.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                Some(n.saturating_sub(1))
            });
        }
    }
}

impl Drop for MeetingMic {
    /// A meeting that never calls `stop` must not leave the microphone flagged
    /// as held, or no device change would ever be allowed again.
    fn drop(&mut self) {
        if !self.is_watcher_handle {
            self.stop();
        }
    }
}

fn watch_loop(mic: MeetingMic) {
    let (poll_interval, init_backoff, max_backoff) = mic.watch_cfg;
    let mut backoff = init_backoff;
    let mut next_reopen = mic.is_paused().then(|| Instant::now() + backoff);
    let mut last_probe = Instant::now();

    loop {
        let pending_err = {
            let mut sig = mic.watch_sig.lock().unwrap_or_else(|e| e.into_inner());
            if sig.stopped {
                return;
            }
            sig.pending_error.take()
        };
        if let Some((gen, reason)) = pending_err {
            if mic.on_stream_died_gen(gen, &reason) {
                backoff = init_backoff;
                next_reopen = Some(Instant::now() + backoff);
            }
        }
        if mic.is_stopped() {
            return;
        }

        if mic.is_paused() {
            if !mic.write_failed() {
                let now = Instant::now();
                match next_reopen {
                    None => {
                        next_reopen = Some(now + backoff);
                    }
                    Some(due) if now >= due => match mic.reopen() {
                        Ok(()) => {
                            let done = Instant::now();
                            last_probe = done;
                            backoff = backoff.saturating_mul(2).min(max_backoff);
                            next_reopen = Some(done + backoff);
                        }
                        Err(_) => {
                            backoff = backoff.saturating_mul(2).min(max_backoff);
                            next_reopen = Some(Instant::now() + backoff);
                        }
                    },
                    Some(_) => {}
                }
            }
        } else if last_probe.elapsed() >= poll_interval {
            last_probe = Instant::now();
            // start_stream publishes the generation before opening the device and the
            // name and rate afterwards. Snapshot all three under the same gate.
            let (gen, active_mic, active_rate) = {
                let _gate = lock_mic_gate();
                (
                    mic.stream_gen.load(Ordering::SeqCst),
                    mic.mic_name(),
                    *mic.sample_rate.lock().unwrap_or_else(|e| e.into_inner()),
                )
            };
            match mic
                .ops
                .probe_device(mic.device_name.as_deref(), active_mic.as_deref())
            {
                DeviceProbe::Missing(reason) => {
                    if mic.on_stream_died_gen(gen, &reason) {
                        backoff = init_backoff;
                        next_reopen = Some(Instant::now() + backoff);
                    }
                }
                DeviceProbe::Present {
                    sample_rate: Some(r),
                } if active_rate.is_some_and(|o| o != r) => {
                    backoff = init_backoff;
                    next_reopen = mic
                        .on_input_rate_changed_gen(gen, r)
                        .is_err()
                        .then(|| Instant::now() + backoff);
                    last_probe = Instant::now();
                }
                DeviceProbe::Present { .. } => {
                    backoff = init_backoff;
                    next_reopen = None;
                }
            }
        }

        let wait = if mic.is_paused() {
            if mic.write_failed() {
                poll_interval
            } else {
                next_reopen.map_or(backoff, |t| t.saturating_duration_since(Instant::now()))
            }
        } else {
            poll_interval.saturating_sub(last_probe.elapsed())
        };
        let sig = mic.watch_sig.lock().unwrap_or_else(|e| e.into_inner());
        if sig.stopped {
            return;
        }
        if sig.pending_error.is_some() {
            continue;
        }
        if !wait.is_zero() {
            let seq = sig.wake_seq;
            let (guard, _) = mic
                .watch_cvar
                .wait_timeout_while(sig, wait, |s| {
                    !s.stopped && s.pending_error.is_none() && s.wake_seq == seq
                })
                .unwrap_or_else(|e| e.into_inner());
            if guard.stopped {
                return;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::audio_toolkit::read_wav_samples;
    use crate::managers::audio::{
        mic_change_refusal, take_allowed, RecordingState, MIC_CHANGE_DURING_MEETING,
        MIC_CHANGE_DURING_TAKE,
    };
    use std::time::Duration;

    /// A Me track on a temp file, no device. It holds the microphone the way
    /// `open` does.
    fn mic(dir: &Path) -> MeetingMic {
        let mic = MeetingMic::from_wav(dir.join("mic.wav"), None, Instant::now()).unwrap();
        mic.hold_microphone();
        mic
    }

    fn read_back(mic: &MeetingMic) -> Vec<f32> {
        {
            let mut track = mic.track.lock().unwrap();
            track.wav.flush().unwrap();
        }
        read_wav_samples(mic.path()).unwrap()
    }

    fn tone(seconds: f32) -> Vec<f32> {
        let n = (TRACK_RATE as f32 * seconds) as usize;
        (0..n)
            .map(|i| {
                (i as f32 * 2.0 * std::f32::consts::PI * 220.0 / TRACK_RATE as f32).sin() * 0.5
            })
            .collect()
    }

    /// Push as 30 ms frames, the size the recorder's resampler hands the
    /// callback.
    fn feed(mic: &MeetingMic, input: &[f32]) {
        for frame in input.chunks(480) {
            mic.push(frame).unwrap();
        }
    }

    #[test]
    fn meeting_mic_does_not_take_dictation_state() {
        let dir = tempfile::tempdir().unwrap();
        let mic = mic(dir.path());

        let speech = tone(1.0);
        feed(&mic, &speech);
        let got = read_back(&mic);
        assert_eq!(got.len(), speech.len(), "samples did not land in mic.wav");

        // The Me track is a second recorder: it never enters the dictation
        // state, so `try_start_recording` still sees Idle and answers with a
        // take, not "Already recording".
        let dictation = RecordingState::Idle;
        assert!(
            take_allowed(&dictation),
            "a dictation take would be refused while the meeting records"
        );
    }

    #[test]
    fn meeting_mic_keeps_silence() {
        let dir = tempfile::tempdir().unwrap();
        let mic = mic(dir.path());

        let mut input = tone(1.0);
        input.extend(std::iter::repeat(0.0).take(5 * TRACK_RATE as usize));
        input.extend(tone(1.0));
        // VAD disabled means the callback hands over every frame. Nothing here
        // may drop the silent ones.
        feed(&mic, &input);

        let got = read_back(&mic);
        assert_eq!(
            got.len(),
            input.len(),
            "the WAV lost samples: {} of {}",
            got.len(),
            input.len()
        );
        let silence = TRACK_RATE as usize..6 * TRACK_RATE as usize;
        assert!(
            got[silence].iter().all(|s| *s == 0.0),
            "the 5 s of silence were dropped or altered"
        );
        assert!(!mic.is_paused());
    }

    #[test]
    fn mic_change_refused_while_meeting_records() {
        let dir = tempfile::tempdir().unwrap();
        let dictation = RecordingState::Idle;

        // Between takes dictation allows the swap...
        assert!(mic_change_refusal(&dictation, false).is_none());
        // ...a meeting adds its own refusal beside that rule.
        assert_eq!(
            mic_change_refusal(&dictation, true),
            Some(MIC_CHANGE_DURING_MEETING)
        );
        // A take is still refused mid-dictation, for the older reason.
        let take = RecordingState::Recording {
            binding_id: "transcribe".to_string(),
        };
        assert_eq!(
            mic_change_refusal(&take, false),
            Some(MIC_CHANGE_DURING_TAKE)
        );

        // And a live Me track really raises the flag the manager reads.
        let mic = mic(dir.path());
        assert!(
            mic_recording_active(),
            "the meeting never flagged the microphone as held"
        );
        mic.stop();
    }

    #[test]
    fn me_track_gap_is_recorded_when_the_stream_dies() {
        let dir = tempfile::tempdir().unwrap();
        // Back-date the meeting clock so the gap has a real start: the meeting
        // began five seconds ago and one second of audio is in the file.
        let started = Instant::now()
            .checked_sub(Duration::from_secs(5))
            .unwrap_or_else(Instant::now);
        let mic = MeetingMic::from_wav(dir.path().join("mic.wav"), None, started).unwrap();
        mic.hold_microphone();
        let speech = tone(1.0);
        feed(&mic, &speech);

        mic.on_stream_died("device unplugged");
        assert!(mic.is_paused());
        let reason = mic.error().unwrap_or_default();
        assert!(reason.contains("device unplugged"), "error is {reason:?}");

        // A paused track keeps nothing, and does not mistake the hole for audio.
        feed(&mic, &tone(1.0));
        let got = read_back(&mic);
        assert_eq!(got.len(), speech.len(), "a paused Me track wrote audio");

        mic.stop();
        let gaps = mic.gaps();
        assert_eq!(gaps.len(), 1, "the dead stream left no gap: {gaps:?}");
        assert!(
            (4_000..=6_500).contains(&gaps[0].start_ms),
            "gap starts at {} ms, not where the audio stopped",
            gaps[0].start_ms
        );
        assert!(gaps[0].end_ms >= gaps[0].start_ms);
        assert!(
            gaps[0].end_ms - gaps[0].start_ms < 1_500,
            "gap is longer than the pause: {gaps:?}"
        );
    }

    #[test]
    fn paused_time_is_padded_so_the_file_keeps_the_meeting_clock() {
        let dir = tempfile::tempdir().unwrap();
        // The meeting began two seconds ago, so a gap opened now closes well
        // past the 1 000 ms start pinned below.
        let started = Instant::now()
            .checked_sub(Duration::from_secs(2))
            .unwrap_or_else(Instant::now);
        let mic = MeetingMic::from_wav(dir.path().join("mic.wav"), None, started).unwrap();
        mic.hold_microphone();

        let speech = tone(1.0);
        feed(&mic, &speech);
        {
            let mut track = mic.track.lock().unwrap();
            track.pause();
            if let Some(gap) = track.gaps.last_mut() {
                gap.start_ms = 1_000;
            }
            track.resume().unwrap();
        }

        let gaps = mic.gaps();
        assert_eq!(gaps.len(), 1, "expected one gap: {gaps:?}");
        // 16 kHz is 16 samples per millisecond, so the hole is that long in
        // the file too: audio after it sits at the meeting time, like Others.
        let expected = 16_000 + ((gaps[0].end_ms - gaps[0].start_ms) * 16) as usize;
        let got = read_back(&mic);
        assert_eq!(
            got.len(),
            expected,
            "paused time left no silence in mic.wav: gap {:?}",
            gaps[0]
        );
        mic.stop();
    }

    #[test]
    fn write_error_pauses_the_me_track_and_sets_the_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("readonly.wav");
        AppendWav::create(&path).unwrap();
        // `from_file` accepts a read-only handle (the empty header already
        // matches the file), and the next append fails at the write.
        let file = std::fs::OpenOptions::new().read(true).open(&path).unwrap();
        let wav = AppendWav::from_file(file).unwrap();
        let track = Mutex::new(MicTrack::started_at(wav, Instant::now()));
        let error = Mutex::new(None);

        // One 30 ms frame, the size the recorder hands the callback.
        record_frame(&track, &error, &tone(0.03));

        let track = track.lock().unwrap();
        assert!(track.paused, "a failed write left the Me track live");
        assert_eq!(track.gaps.len(), 1, "the write error left no gap");
        assert_eq!(
            track.gaps[0].end_ms, track.gaps[0].start_ms,
            "the gap was closed while the track is still paused"
        );
        drop(track);
        let reason = error.lock().unwrap().clone().unwrap_or_default();
        assert!(
            reason.contains("wav write failed"),
            "error text is {reason:?}"
        );
    }

    #[test]
    fn mic_fallback_is_reported() {
        let listed = [
            ListedMic {
                name: "Built-in".into(),
                is_default: true,
            },
            ListedMic {
                name: "Headset".into(),
                is_default: false,
            },
        ];
        let missing = choose_mic(Some("Gone"), Ok(&listed));
        assert!(missing.fell_back);
        assert_eq!(missing.name.as_deref(), Some("Built-in"));
        assert!(missing.index.is_none());

        let failed = choose_mic(Some("Headset"), Err(()));
        assert!(failed.fell_back, "enumeration failure must be reported");
        assert!(failed.name.is_none());

        let found = choose_mic(Some("Headset"), Ok(&listed));
        assert!(!found.fell_back);
        assert_eq!(found.index, Some(1));

        let unset = choose_mic(None, Ok(&listed));
        assert!(!unset.fell_back);
        assert_eq!(unset.name.as_deref(), Some("Built-in"));
    }

    #[test]
    fn meeting_mic_pause_drains_in_flight_push() {
        let dir = tempfile::tempdir().unwrap();
        let mic = Arc::new(mic(dir.path()));
        let samples = tone(0.03);

        // Hold `track` so a concurrent `push` blocks between the pause check and WAV write.
        let track_guard = mic.track.lock().unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let push_mic = Arc::clone(&mic);
        let push_samples = samples.clone();
        let push_handle = std::thread::spawn(move || {
            let _ = entered_tx.send(());
            push_mic.push(&push_samples).unwrap();
        });
        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("push thread started");
        // Wait until the push thread holds the `user_paused` read guard (and is blocked
        // on `track.lock()`). Never keep the write lock while polling: drop any `Ok` guard
        // immediately and yield.
        let wait_start = Instant::now();
        loop {
            match mic.user_paused.try_write() {
                Err(std::sync::TryLockError::WouldBlock) => break,
                Ok(guard) => drop(guard),
                Err(std::sync::TryLockError::Poisoned(err)) => drop(err.into_inner()),
            }
            assert!(
                wait_start.elapsed() < Duration::from_secs(2),
                "push thread did not acquire user_paused read guard within 2s"
            );
            std::thread::yield_now();
        }

        let (paused_tx, paused_rx) = std::sync::mpsc::channel();
        let pause_mic = Arc::clone(&mic);
        let pause_handle = std::thread::spawn(move || {
            pause_mic.set_user_paused(true);
            let _ = paused_tx.send(());
        });

        let pause_returned_early = paused_rx.recv_timeout(Duration::from_millis(120)).is_ok();
        let samples_at_early_return = if pause_returned_early {
            read_wav_samples(mic.path()).unwrap().len()
        } else {
            0
        };

        drop(track_guard);
        push_handle.join().unwrap();
        if !pause_returned_early {
            paused_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("set_user_paused(true) did not complete after push drained");
        }
        pause_handle.join().unwrap();

        let samples_after_push = read_back(&mic).len();
        assert!(
            !pause_returned_early,
            "set_user_paused(true) returned while an in-flight push was blocked before writing \
             (WAV had {samples_at_early_return} samples at pause return and {samples_after_push} after)"
        );

        // Any push after set_user_paused(true) returns writes 0 samples.
        mic.push(&samples).unwrap();
        assert_eq!(read_back(&mic).len(), samples_after_push);
        mic.stop();
    }

    struct FakeLiveStream(Arc<AtomicUsize>);
    impl LiveMicStream for FakeLiveStream {
        fn close(&mut self) -> Result<()> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    type BlockGate = (std::sync::mpsc::Sender<()>, std::sync::mpsc::Receiver<()>);

    struct FakeMicOps {
        opens: AtomicUsize,
        closes: Arc<AtomicUsize>,
        fail_reopens: AtomicBool,
        state: Mutex<(u32, DeviceProbe, Vec<u32>)>,
        probe_tx: Mutex<Option<std::sync::mpsc::Sender<()>>>,
        probe_release: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
        hooks: Mutex<(Option<MicFrameHook>, Option<MicErrorHook>)>,
        block_open: Mutex<Option<BlockGate>>,
    }

    impl FakeMicOps {
        fn new(rate: u32) -> Arc<Self> {
            let probe = DeviceProbe::Present {
                sample_rate: Some(rate),
            };
            Arc::new(Self {
                opens: AtomicUsize::new(0),
                closes: Arc::new(AtomicUsize::new(0)),
                fail_reopens: AtomicBool::new(false),
                state: Mutex::new((rate, probe, Vec::new())),
                probe_tx: Mutex::new(None),
                probe_release: Mutex::new(None),
                hooks: Mutex::new((None, None)),
                block_open: Mutex::new(None),
            })
        }
        fn set_rate(&self, rate: u32) {
            let mut s = self.state.lock().unwrap();
            s.0 = rate;
            s.1 = DeviceProbe::Present {
                sample_rate: Some(rate),
            };
        }
        fn emit_error(&self, kind: StreamErrorKind) {
            if let Some(cb) = self.hooks.lock().unwrap().1.clone() {
                cb(kind);
            }
        }
        fn emit_frames(&self, samples: &[f32]) {
            if let Some(cb) = self.hooks.lock().unwrap().0.clone() {
                samples.chunks(480).for_each(|f| cb(f));
            }
        }
    }

    impl MicStreamOps for FakeMicOps {
        fn open_stream(
            &self,
            _selected: Option<&str>,
            on_frame: MicFrameHook,
            on_error: MicErrorHook,
        ) -> Result<OpenedMic> {
            if self.opens.fetch_add(1, Ordering::SeqCst) > 0 {
                if let Some((entered, release)) = self.block_open.lock().unwrap().take() {
                    let _ = entered.send(());
                    let _ = release.recv_timeout(Duration::from_secs(2));
                }
                if self.fail_reopens.load(Ordering::SeqCst) {
                    return Err(anyhow!("no input device found"));
                }
            }
            let rate = {
                let mut s = self.state.lock().unwrap();
                let r = s.0;
                s.2.push(r);
                r
            };
            *self.hooks.lock().unwrap() = (Some(on_frame), Some(on_error));
            let choice = MicChoice {
                name: Some("Headset".into()),
                fell_back: false,
                index: None,
            };
            Ok((
                Box::new(FakeLiveStream(Arc::clone(&self.closes))),
                choice,
                Some(rate),
            ))
        }
        fn probe_device(&self, _selected: Option<&str>, _active_mic: Option<&str>) -> DeviceProbe {
            let state = self.state.lock().unwrap();
            let probe = state.1.clone();
            let release = self.probe_release.lock().unwrap().take();
            if let Some(tx) = self.probe_tx.lock().unwrap().take() {
                let _ = tx.send(());
            }
            drop(state);
            if let Some(rx) = release {
                rx.recv_timeout(Duration::from_secs(2)).unwrap();
            }
            probe
        }
    }

    fn wait_until(mut pred: impl FnMut() -> bool) -> bool {
        let t0 = Instant::now();
        while t0.elapsed() < Duration::from_secs(1) {
            if pred() {
                return true;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        pred()
    }

    fn test_mic(dir: &Path, ops: Arc<FakeMicOps>, poll: u64, init: u64, max: u64) -> MeetingMic {
        let cfg = (
            Duration::from_millis(poll),
            Duration::from_millis(init),
            Duration::from_millis(max),
        );
        let mic =
            MeetingMic::from_wav_with_ops(dir.join("mic.wav"), None, Instant::now(), ops, cfg)
                .unwrap();
        mic.arm();
        mic
    }

    #[test]
    fn stream_error_pauses_me_with_reason_and_opens_gap() {
        let dir = tempfile::tempdir().unwrap();
        let ops = FakeMicOps::new(48_000);
        ops.fail_reopens.store(true, Ordering::SeqCst);
        let mic = test_mic(dir.path(), ops.clone(), 5_000, 200, 400);
        ops.emit_frames(&tone(0.1));
        assert!(!read_back(&mic).is_empty());
        ops.emit_error(StreamErrorKind::DeviceNotAvailable);
        assert!(wait_until(|| mic.is_paused()));
        assert!(mic
            .error()
            .unwrap_or_default()
            .contains("device no longer available"));
        let gaps = mic.gaps();
        assert_eq!(gaps.len(), 1);
        assert_eq!(gaps[0].start_ms, gaps[0].end_ms);
        mic.stop();
    }

    #[test]
    fn reopen_after_stream_error_closes_gap_and_resumes_recording() {
        let dir = tempfile::tempdir().unwrap();
        let ops = FakeMicOps::new(48_000);
        let mic = test_mic(dir.path(), ops.clone(), 5_000, 20, 80);
        ops.emit_frames(&tone(0.1));
        ops.emit_error(StreamErrorKind::DeviceNotAvailable);
        assert!(wait_until(
            || ops.opens.load(Ordering::SeqCst) >= 2 && !mic.is_paused()
        ));
        assert!(mic.error().is_none());
        let gaps = mic.gaps();
        assert_eq!(gaps.len(), 1);
        assert!(gaps[0].end_ms > gaps[0].start_ms, "reopen must close gap");
        let before = read_back(&mic).len();
        let second = tone(0.1);
        ops.emit_frames(&second);
        assert_eq!(read_back(&mic).len(), before + second.len());
        mic.stop();
    }

    #[test]
    fn detected_rate_change_reopens_at_new_rate_with_gap() {
        let dir = tempfile::tempdir().unwrap();
        let ops = FakeMicOps::new(48_000);
        let mic = test_mic(dir.path(), ops.clone(), 20, 20, 80);
        ops.set_rate(16_000);
        assert!(wait_until(|| {
            ops.state.lock().unwrap().2.as_slice() == [48_000, 16_000] && !mic.is_paused()
        }));
        assert_eq!(mic.gaps().len(), 1);
        mic.stop();
    }

    #[test]
    fn others_track_keeps_writing_through_me_error_rate_change_and_reopen() {
        let dir = tempfile::tempdir().unwrap();
        let others_path = dir.path().join("system.wav");
        let mut others = AppendWav::create(&others_path).unwrap();
        let ops = FakeMicOps::new(48_000);
        let mic = test_mic(dir.path(), ops.clone(), 20, 20, 80);
        let chunk = vec![1_000_i16; 480];
        let mut written = 0usize;
        ops.emit_error(StreamErrorKind::BackendSpecific);
        assert!(wait_until(|| {
            others.append(&chunk).unwrap();
            written += chunk.len();
            ops.opens.load(Ordering::SeqCst) >= 2 && !mic.is_paused()
        }));
        ops.set_rate(16_000);
        assert!(wait_until(|| {
            others.append(&chunk).unwrap();
            written += chunk.len();
            ops.opens.load(Ordering::SeqCst) >= 3 && !mic.is_paused()
        }));
        others.flush().unwrap();
        assert_eq!(read_wav_samples(&others_path).unwrap().len(), written);
        assert_eq!(mic.gaps().len(), 2);
        mic.stop();
    }

    #[test]
    fn failing_reopen_keeps_me_paused_with_bounded_backoff_and_stop_returns() {
        let dir = tempfile::tempdir().unwrap();
        let ops = FakeMicOps::new(48_000);
        ops.fail_reopens.store(true, Ordering::SeqCst);
        let mic = Arc::new(test_mic(dir.path(), ops.clone(), 5_000, 25, 80));
        ops.emit_error(StreamErrorKind::DeviceNotAvailable);
        assert!(wait_until(|| ops.opens.load(Ordering::SeqCst) >= 2));
        std::thread::sleep(Duration::from_millis(120));
        let retries = ops.opens.load(Ordering::SeqCst) - 1;
        assert!(
            (1..=5).contains(&retries),
            "retries must be bounded, got {retries}"
        );
        assert!(mic.is_paused() && mic.error().is_some() && mic.gaps().len() == 1);

        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *ops.block_open.lock().unwrap() = Some((entered_tx, release_rx));
        assert!(entered_rx.recv_timeout(Duration::from_secs(1)).is_ok());
        let (stopped_tx, stopped_rx) = std::sync::mpsc::channel();
        let stop_mic = Arc::clone(&mic);
        let stopper = std::thread::spawn(move || {
            stop_mic.stop();
            let _ = stopped_tx.send(());
        });
        std::thread::sleep(Duration::from_millis(15));
        let _ = release_tx.send(());
        assert!(
            stopped_rx.recv_timeout(Duration::from_secs(1)).is_ok(),
            "stop() hung during retry"
        );
        stopper.join().unwrap();
    }

    #[test]
    fn paused_after_successful_reopen_stays_bounded_by_backoff() {
        const BACKOFF_MS: u64 = 25;
        let dir = tempfile::tempdir().unwrap();
        let ops = FakeMicOps::new(48_000);
        // Short poll_interval (5ms) with 25ms init_backoff and 80ms max_backoff:
        // if a successful reopen leaves (or immediately returns to) paused state,
        // the watcher must still wait for backoff instead of spinning with next_reopen = None.
        // Wait for the first reopen event (up to 2 s) instead of a fixed sleep so
        // scheduler jitter on a loaded runner cannot trigger a false 0-reopen failure,
        // then stay paused for 8 backoff periods to check the anti-spin upper bound.
        let mic = Arc::new(test_mic(dir.path(), ops.clone(), 5, BACKOFF_MS, 80));
        let keep_paused = Arc::new(AtomicBool::new(true));
        let pauser_flag = Arc::clone(&keep_paused);
        let pauser_mic = Arc::clone(&mic);
        let pauser = std::thread::spawn(move || {
            while pauser_flag.load(Ordering::SeqCst) {
                {
                    let mut t = pauser_mic.track.lock().unwrap_or_else(|e| e.into_inner());
                    if !t.paused {
                        t.pause();
                    }
                }
                std::thread::yield_now();
            }
        });
        let t0 = Instant::now();
        let deadline = t0 + Duration::from_secs(2);
        let mut reopened = false;
        loop {
            if ops.opens.load(Ordering::SeqCst) >= 2 {
                reopened = true;
                break;
            }
            if Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        std::thread::sleep(Duration::from_millis(8 * BACKOFF_MS));
        let reopens = ops.opens.load(Ordering::SeqCst).saturating_sub(1);
        let elapsed_ms = t0.elapsed().as_millis();
        keep_paused.store(false, Ordering::SeqCst);
        pauser.join().unwrap();
        mic.stop();
        assert!(reopened, "watcher never reopened within 2 s");
        let max_reopens = (elapsed_ms / u128::from(BACKOFF_MS)) + 1;
        assert!(
            (reopens as u128) <= max_reopens,
            "reopens ({reopens}) over {elapsed_ms} ms with {BACKOFF_MS} ms backoff must stay <= {max_reopens}"
        );
    }

    fn assert_stale_probe_ignored(probe: DeviceProbe) {
        let dir = tempfile::tempdir().unwrap();
        let ops = FakeMicOps::new(48_000);
        let mic = test_mic(dir.path(), ops.clone(), 20, 25, 80);
        let (tx, rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        {
            // Arm the signal with the result so an earlier probe cannot consume it.
            let mut state = ops.state.lock().unwrap();
            state.1 = probe;
            *ops.probe_tx.lock().unwrap() = Some(tx.clone());
            *ops.probe_release.lock().unwrap() = Some(release_rx);
        }
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        // The watcher must take its snapshot before we hold the gate for the reopen.
        let gate = lock_mic_gate();
        release_tx.send(()).unwrap();

        // Replace stream 1 while the watcher still needs the gate to close it.
        mic.close_stream();
        mic.start_stream().unwrap();
        assert_eq!(ops.closes.load(Ordering::SeqCst), 1);
        ops.set_rate(48_000);
        *ops.probe_tx.lock().unwrap() = Some(tx);
        drop(gate);

        // A second probe proves the watcher finished handling the stale result.
        rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(ops.closes.load(Ordering::SeqCst), 1);
        assert_eq!(ops.opens.load(Ordering::SeqCst), 2);
        assert!(!mic.is_paused() && mic.error().is_none() && mic.gaps().is_empty());
        let before = read_back(&mic).len();
        let frames = tone(0.1);
        ops.emit_frames(&frames);
        assert_eq!(read_back(&mic).len(), before + frames.len());
        mic.stop();
    }

    #[test]
    fn probe_missing_after_concurrent_reopen_does_not_close_new_stream() {
        assert_stale_probe_ignored(DeviceProbe::Missing("fixture missing".into()));
    }

    #[test]
    fn probe_rate_change_after_concurrent_reopen_does_not_close_new_stream() {
        assert_stale_probe_ignored(DeviceProbe::Present {
            sample_rate: Some(16_000),
        });
    }

    #[test]
    fn probe_during_reopen_open_window_reads_the_new_streams_rate() {
        let dir = tempfile::tempdir().unwrap();
        let ops = FakeMicOps::new(48_000);
        let mic = Arc::new(test_mic(dir.path(), ops.clone(), 20, 25, 80));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *ops.block_open.lock().unwrap() = Some((entered_tx, release_rx));

        let reopening = Arc::clone(&mic);
        let reopener = std::thread::spawn(move || reopening.reopen().unwrap());
        entered_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        assert_eq!(ops.closes.load(Ordering::SeqCst), 1);
        ops.set_rate(16_000);
        // Hold the open between the generation bump and rate publication for five polls.
        std::thread::sleep(Duration::from_millis(100));
        release_tx.send(()).unwrap();
        reopener.join().unwrap();

        // The second signal means the watcher handled the first probe's result.
        let (tx, rx) = std::sync::mpsc::channel();
        for _ in 0..2 {
            *ops.probe_tx.lock().unwrap() = Some(tx.clone());
            rx.recv_timeout(Duration::from_secs(2)).unwrap();
        }
        assert_eq!(ops.closes.load(Ordering::SeqCst), 1);
        assert_eq!(ops.opens.load(Ordering::SeqCst), 2);
        assert_eq!(ops.state.lock().unwrap().2.as_slice(), [48_000, 16_000]);
        assert!(!mic.is_paused() && mic.error().is_none() && mic.gaps().is_empty());
        let before = read_back(&mic).len();
        let frames = tone(0.1);
        ops.emit_frames(&frames);
        assert_eq!(read_back(&mic).len(), before + frames.len());
        mic.stop();
    }

    #[test]
    fn stale_gen_error_after_concurrent_reopen_does_not_close_new_stream() {
        let dir = tempfile::tempdir().unwrap();
        let ops = FakeMicOps::new(48_000);
        let mic = test_mic(dir.path(), ops.clone(), 5_000, 25, 80);
        let stale_err_hook = ops.hooks.lock().unwrap().1.clone().unwrap();
        assert_eq!(ops.opens.load(Ordering::SeqCst), 1);
        assert_eq!(ops.closes.load(Ordering::SeqCst), 0);

        // Hold the mic gate while firing gen-1's error so the watcher dequeues
        // pending_error (gen 1) and blocks waiting for the mic gate.
        let gate = lock_mic_gate();
        ops.emit_error(StreamErrorKind::DeviceNotAvailable);
        assert!(wait_until(|| {
            mic.watch_sig.lock().unwrap().pending_error.is_none()
        }));
        std::thread::sleep(Duration::from_millis(20));

        // While holding the gate (modeling a concurrent reopen winning the gate),
        // close stream 1 and open stream 2 at a newer generation, then release the gate.
        mic.close_stream();
        mic.start_stream().unwrap();
        assert_eq!(ops.opens.load(Ordering::SeqCst), 2);
        assert_eq!(ops.closes.load(Ordering::SeqCst), 1);
        drop(gate);

        // Give the watcher time to acquire the gate and process the stale gen-1 event.
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(
            ops.closes.load(Ordering::SeqCst),
            1,
            "stale gen-1 error must not close the newer stream 2"
        );
        assert!(
            !mic.is_paused() && mic.error().is_none() && mic.gaps().is_empty(),
            "stale gen-1 error must not pause or open a gap on the newer stream"
        );

        // Also block a real reopen() in block_open and fire the saved stale gen-1 hook:
        // neither the in-flight nor newly opened stream 3 may be closed or gapped.
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        *ops.block_open.lock().unwrap() = Some((entered_tx, release_rx));
        let mic = Arc::new(mic);
        let reopen_mic = Arc::clone(&mic);
        let reopener = std::thread::spawn(move || reopen_mic.reopen().unwrap());
        assert!(entered_rx.recv_timeout(Duration::from_secs(1)).is_ok());
        stale_err_hook(StreamErrorKind::BackendSpecific);
        let _ = release_tx.send(());
        reopener.join().unwrap();
        std::thread::sleep(Duration::from_millis(40));
        assert_eq!(ops.opens.load(Ordering::SeqCst), 3);
        assert_eq!(ops.closes.load(Ordering::SeqCst), 2);
        assert!(!mic.is_paused() && mic.gaps().is_empty());

        let before = read_back(&mic).len();
        ops.emit_frames(&tone(0.1));
        assert!(read_back(&mic).len() > before);
        mic.stop();
    }
}

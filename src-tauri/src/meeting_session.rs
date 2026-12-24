//! Meeting lifecycle: start, stop, finish, rollback, and the tap. `meeting_feed` writes each track.
//!
//! The tap starts before the row. A refusal leaves no row and no file. A write
//! error finalises with what already reached disk.

#![cfg(feature = "meetings")]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex, RwLock};
use std::thread::JoinHandle;

use tauri::{AppHandle, Manager};

use crate::audio_toolkit::audio::AppendWav;
use crate::managers::meeting_bleed::AudioBleedGate;
use crate::managers::meeting_capture::MeetingMic;
use crate::managers::meeting_chunker::{
    plan_meeting_model, MeetingStartRefusal, CHANNEL_ME, CHANNEL_OTHERS,
};
use crate::managers::meetings::{DeleteOutcome, MeetingsStore};
use crate::managers::model::ModelManager;
use crate::managers::transcription::{TranscriptionManager, MEETING_STOP_WAIT};
use crate::meeting_controller::{
    MeetingEnd, MeetingRecorders, MeetingRefusal, MeetingWarning, SessionPoll, StartedMeeting,
};
use crate::meeting_feed::{chunker, push_warning, spawn_worker, Feed, TranscribeFn};

const SILENT_AFTER_SECS: u64 = 10;

fn poison<T>(err: std::sync::PoisonError<T>) -> T {
    err.into_inner()
}

fn refuse_io(err: impl std::fmt::Display) -> MeetingRefusal {
    log::warn!("meeting start failed: {err}");
    MeetingRefusal::SystemAudioUnavailable
}

trait SessionMic: Send + Sync {
    fn set_user_paused(&self, paused: bool);
    fn write_failed(&self) -> bool;
    fn stop(&self);
}

impl SessionMic for MeetingMic {
    fn set_user_paused(&self, paused: bool) {
        MeetingMic::set_user_paused(self, paused);
    }

    fn write_failed(&self) -> bool {
        MeetingMic::write_failed(self)
    }

    fn stop(&self) {
        MeetingMic::stop(self);
    }
}

struct Active {
    id: i64,
    feed: Arc<Feed>,
    worker: Option<JoinHandle<()>>,
    mic: Option<Arc<dyn SessionMic>>,
    #[cfg(target_os = "macos")]
    tap: Option<crate::meetings_tap::SystemAudioSession>,
    mic_only: bool,
    fake: bool,
    store: MeetingsStore,
    paused: bool,
}

impl Drop for Active {
    fn drop(&mut self) {
        self.feed.tx.lock().unwrap_or_else(poison).take();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct TapHold {
    #[cfg(target_os = "macos")]
    gate: Arc<Mutex<TapBuf>>,
    #[cfg(target_os = "macos")]
    tap: crate::meetings_tap::SystemAudioSession,
}

#[cfg(target_os = "macos")]
struct TapBuf {
    pending: Vec<f32>,
    feed: Option<Arc<Feed>>,
}

/// Real recorders. Tests call [`MeetingSession::start_for_test`] and push samples.
pub struct MeetingSession {
    app: Option<AppHandle>,
    active: Mutex<Option<Active>>,
    test_root: Option<PathBuf>,
    test_models: Option<(String, Vec<String>)>,
    test_transcribe: Option<TranscribeFn>,
    test_pin: Option<Arc<dyn Fn(&str) + Send + Sync>>,
    test_load: Option<Arc<dyn Fn(i64, &str) + Send + Sync>>,
    test_clear: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(test)]
    test_stop: Option<Arc<dyn Fn() + Send + Sync>>,
    #[cfg(all(test, target_os = "macos"))]
    test_tap_start:
        Option<Arc<dyn Fn() -> Result<(), crate::meetings_tap::TapError> + Send + Sync>>,
    #[cfg(test)]
    test_mic_armed: Option<Arc<std::sync::atomic::AtomicUsize>>,
    #[cfg(test)]
    test_mic: Option<Arc<dyn SessionMic>>,
}

impl MeetingSession {
    pub fn new(app: AppHandle) -> Self {
        Self {
            app: Some(app),
            active: Mutex::new(None),
            test_root: None,
            test_models: None,
            test_transcribe: None,
            test_pin: None,
            test_load: None,
            test_clear: None,
            #[cfg(test)]
            test_stop: None,
            #[cfg(all(test, target_os = "macos"))]
            test_tap_start: None,
            #[cfg(test)]
            test_mic_armed: None,
            #[cfg(test)]
            test_mic: None,
        }
    }

    #[cfg(test)]
    fn for_test(
        root: PathBuf,
        selected: &str,
        downloaded: Vec<String>,
        transcribe: TranscribeFn,
        pin: Arc<dyn Fn(&str) + Send + Sync>,
        clear: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            app: None,
            active: Mutex::new(None),
            test_root: Some(root),
            test_models: Some((selected.to_string(), downloaded)),
            test_transcribe: Some(transcribe),
            test_pin: Some(pin),
            test_load: None,
            test_clear: Some(clear),
            test_stop: None,
            #[cfg(target_os = "macos")]
            test_tap_start: None,
            test_mic_armed: None,
            test_mic: None,
        }
    }

    #[cfg(test)]
    fn with_test_stop(mut self, stop: Arc<dyn Fn() + Send + Sync>) -> Self {
        self.test_stop = Some(stop);
        self
    }

    #[cfg(test)]
    fn with_test_load(mut self, load: Arc<dyn Fn(i64, &str) + Send + Sync>) -> Self {
        self.test_load = Some(load);
        self
    }

    #[cfg(all(test, target_os = "macos"))]
    fn with_fake_tap(
        mut self,
        tap: Arc<dyn Fn() -> Result<(), crate::meetings_tap::TapError> + Send + Sync>,
    ) -> Self {
        self.test_tap_start = Some(tap);
        self
    }

    #[cfg(test)]
    fn with_mic_arm_counter(mut self, counter: Arc<std::sync::atomic::AtomicUsize>) -> Self {
        self.test_mic_armed = Some(counter);
        self
    }

    #[cfg(test)]
    fn with_test_mic(mut self, mic: Arc<dyn SessionMic>) -> Self {
        self.test_mic = Some(mic);
        self
    }

    /// `tap_ok` false is a denied System Audio Recording permission: no row, no file.
    #[cfg(test)]
    pub fn start_for_test(&self, tap_ok: bool) -> Result<i64, MeetingRefusal> {
        self.begin(tap_ok, false).map(|started| started.id)
    }

    #[cfg(test)]
    pub fn push_me(&self, samples: &[f32]) {
        if let Some(active) = self.active.lock().unwrap_or_else(poison).as_ref() {
            active.feed.push_me(samples);
        }
    }

    #[cfg(test)]
    pub fn push_others(&self, samples: &[f32]) {
        if let Some(active) = self.active.lock().unwrap_or_else(poison).as_ref() {
            active.feed.push_others(samples);
        }
    }

    #[cfg(test)]
    pub fn set_heard(&self, heard: bool) {
        if let Some(active) = self.active.lock().unwrap_or_else(poison).as_ref() {
            active.feed.heard.store(heard, Ordering::Relaxed);
        }
    }

    #[cfg(test)]
    pub fn end(&self, reason: MeetingEnd) -> Vec<MeetingWarning> {
        let id = self
            .active
            .lock()
            .unwrap_or_else(poison)
            .as_ref()
            .map(|active| active.id);
        match id {
            Some(id) => self.stop_id(id, reason),
            None => Vec::new(),
        }
    }

    /// Drop the tracks without finalising, the way a crash leaves the row.
    #[cfg(test)]
    pub fn abandon(&self) {
        self.clear_runtime();
        self.active.lock().unwrap_or_else(poison).take();
    }

    fn begin(&self, tap_ok: bool, mic_only: bool) -> Result<StartedMeeting, MeetingRefusal> {
        let model = self.model_plan()?;
        let live = self.app.is_some() && self.test_root.is_none();
        if live && !mic_only {
            #[cfg(not(target_os = "macos"))]
            {
                let _ = (model, tap_ok);
                return Err(MeetingRefusal::SystemAudioUnavailable);
            }
        }
        self.pin_model(&model);
        match self.open_tracks(&model, tap_ok, live, mic_only) {
            Ok(started) => Ok(started),
            Err(err) => {
                self.clear_runtime();
                Err(err)
            }
        }
    }

    fn hold_tap(&self) -> Result<Option<TapHold>, MeetingRefusal> {
        #[cfg(not(target_os = "macos"))]
        {
            Err(MeetingRefusal::SystemAudioUnavailable)
        }
        #[cfg(target_os = "macos")]
        {
            let plist = bundle_plist()?;
            let gate = Arc::new(Mutex::new(TapBuf {
                pending: Vec::new(),
                feed: None,
            }));
            let sink_gate = Arc::clone(&gate);
            let sink: crate::meetings_tap::TapSink = Box::new(move |samples| {
                let mut buf = sink_gate.lock().unwrap_or_else(poison);
                if let Some(feed) = buf.feed.clone() {
                    drop(buf);
                    feed.push_others(samples);
                } else {
                    buf.pending.extend_from_slice(samples);
                }
            });
            match crate::meetings_tap::SystemAudioSession::start(&plist, sink) {
                Ok(tap) => Ok(Some(TapHold { gate, tap })),
                Err(err) => Err(map_tap(err)),
            }
        }
    }

    fn model_plan(&self) -> Result<String, MeetingRefusal> {
        if let Some((selected, downloaded)) = &self.test_models {
            return plan_meeting_model(selected, downloaded, &|_| None).map_err(|err| match err {
                MeetingStartRefusal::OnlyVoxtral { model_id } => {
                    MeetingRefusal::NoLongAudioModel { model_id }
                }
            });
        }
        let app = self
            .app
            .as_ref()
            .ok_or(MeetingRefusal::SystemAudioUnavailable)?;
        let selected = crate::settings::get_settings(app).selected_model;
        let mm = app.try_state::<Arc<ModelManager>>();
        let downloaded: Vec<String> = mm
            .as_ref()
            .map(|models| {
                models
                    .get_available_models()
                    .into_iter()
                    .filter(|model| model.is_downloaded)
                    .map(|model| model.id)
                    .collect()
            })
            .unwrap_or_default();
        plan_meeting_model(&selected, &downloaded, &|id| {
            mm.as_ref()
                .and_then(|models| models.get_model_info(id))
                .map(|model| model.engine_type)
        })
        .map_err(|err| match err {
            MeetingStartRefusal::OnlyVoxtral { model_id } => {
                MeetingRefusal::NoLongAudioModel { model_id }
            }
        })
    }

    fn pin_model(&self, model_id: &str) {
        if let Some(pin) = &self.test_pin {
            pin(model_id);
        }
        if let Some(app) = &self.app {
            if let Some(tm) = app.try_state::<Arc<TranscriptionManager>>() {
                tm.pin_meeting_model(model_id);
            }
        }
        crate::managers::meetings::set_meeting_active(true);
        crate::meetings::set_meeting_recording(true);
    }

    /// Kick off the meeting model load once the row, tap, WAVs, and mic are ready (M-c1).
    fn load_meeting_model(&self, meeting_id: i64, model_id: &str) {
        if let Some(load) = &self.test_load {
            load(meeting_id, model_id);
        }
        if let Some(app) = &self.app {
            if let Some(tm) = app.try_state::<Arc<TranscriptionManager>>() {
                tm.start_meeting_model_load(meeting_id, model_id);
            }
        }
    }

    fn clear_runtime(&self) {
        crate::managers::meetings::set_meeting_active(false);
        crate::meetings::set_meeting_recording(false);
        if let Some(clear) = &self.test_clear {
            clear();
        }
        if let Some(app) = &self.app {
            if let Some(tm) = app.try_state::<Arc<TranscriptionManager>>() {
                tm.clear_meeting_pin();
            }
        }
    }

    fn root(&self) -> Result<PathBuf, MeetingRefusal> {
        if let Some(root) = &self.test_root {
            return Ok(root.clone());
        }
        let app = self
            .app
            .as_ref()
            .ok_or(MeetingRefusal::SystemAudioUnavailable)?;
        crate::portable::app_data_dir(app).map_err(refuse_io)
    }

    fn stop_id(&self, id: i64, reason: MeetingEnd) -> Vec<MeetingWarning> {
        let active = {
            let mut slot = self.active.lock().unwrap_or_else(poison);
            match slot.as_ref() {
                Some(active) if active.id == id => slot.take(),
                _ => return Vec::new(),
            }
        };
        let Some(active) = active else {
            return Vec::new();
        };
        #[cfg(test)]
        if let Some(stop) = &self.test_stop {
            stop();
        }
        if let Some(app) = &self.app {
            if let Some(tm) = app.try_state::<Arc<TranscriptionManager>>() {
                tm.begin_meeting_stop(MEETING_STOP_WAIT);
            }
        }
        let warnings = finish_active(active, reason, self.app.as_ref());
        self.clear_runtime();
        warnings
    }

    fn poll_id(&self, id: i64, elapsed_secs: u64) -> SessionPoll {
        let slot = self.active.lock().unwrap_or_else(poison);
        let Some(active) = slot.as_ref() else {
            return SessionPoll::default();
        };
        if active.id != id {
            return SessionPoll::default();
        }
        let mut warnings = active.feed.warnings.lock().unwrap_or_else(poison).clone();
        if active.mic_only {
            warnings.retain(|warning| *warning != MeetingWarning::SystemAudioSilent);
        } else {
            let heard = heard_audio(active);
            if heard {
                warnings.retain(|warning| *warning != MeetingWarning::SystemAudioSilent);
            } else if elapsed_secs >= SILENT_AFTER_SECS
                && !warnings.contains(&MeetingWarning::SystemAudioSilent)
            {
                warnings.push(MeetingWarning::SystemAudioSilent);
            }
        }
        *active.feed.warnings.lock().unwrap_or_else(poison) = warnings.clone();
        let write_failed = active.feed.write_failed.load(Ordering::Relaxed)
            || active.mic.as_ref().is_some_and(|mic| mic.write_failed());
        let mic_name = active.feed.mic_name.lock().unwrap_or_else(poison).clone();
        SessionPoll {
            mic_name,
            warnings,
            write_failed,
        }
    }
    fn pause_id(&self, id: i64) {
        let handles = {
            let mut slot = self.active.lock().unwrap_or_else(poison);
            slot.as_mut()
                .filter(|active| active.id == id && !active.paused)
                .map(|active| {
                    active.paused = true;
                    (Arc::clone(&active.feed), active.mic.clone())
                })
        };
        if let Some((feed, mic)) = handles {
            feed.set_paused(true);
            if let Some(mic) = mic {
                mic.set_user_paused(true);
            }
            feed.finish_chunkers();
        }
    }

    fn resume_id(&self, id: i64) {
        let handles = {
            let mut slot = self.active.lock().unwrap_or_else(poison);
            slot.as_mut()
                .filter(|active| active.id == id)
                .map(|active| {
                    active.paused = false;
                    (Arc::clone(&active.feed), active.mic.clone())
                })
        };
        if let Some((feed, mic)) = handles {
            // Reset VAD/chunker state without advancing sample counters: mic.wav and
            // system.wav drop paused frames, so segment ms must stay aligned with WAV offsets.
            feed.reset_chunkers_after_pause();
            if let Some(mic) = mic {
                mic.set_user_paused(false);
            }
            feed.set_paused(false);
        }
    }
}

impl MeetingRecorders for MeetingSession {
    fn start(&self) -> Result<StartedMeeting, MeetingRefusal> {
        self.begin(true, false)
    }

    fn start_mic_only(&self) -> Result<StartedMeeting, MeetingRefusal> {
        self.begin(true, true)
    }

    fn stop(&self, meeting_id: i64, reason: MeetingEnd) -> Vec<MeetingWarning> {
        self.stop_id(meeting_id, reason)
    }

    fn poll(&self, meeting_id: i64, elapsed_secs: u64) -> SessionPoll {
        self.poll_id(meeting_id, elapsed_secs)
    }

    fn pause(&self, meeting_id: i64) {
        self.pause_id(meeting_id);
    }

    fn resume(&self, meeting_id: i64) {
        self.resume_id(meeting_id);
    }
}

#[cfg(target_os = "macos")]
impl TapBuf {
    /// Attach the live feed and drop pre-arm tap samples captured while DB/WAV/mic were
    /// still opening so `Others` (`system.wav`) and `Me` (`mic.wav`) share one `t = 0` clock.
    fn arm_aligned(&mut self, feed: &Arc<Feed>) -> usize {
        self.feed = Some(Arc::clone(feed));
        let dropped = self.pending.len();
        self.pending.clear();
        dropped
    }
}

#[cfg(target_os = "macos")]
impl TapHold {
    fn arm(&self, feed: &Arc<Feed>) {
        let mut buf = self.gate.lock().unwrap_or_else(poison);
        let _ = buf.arm_aligned(feed);
    }
}

fn release_hold(hold: Option<TapHold>) {
    #[cfg(target_os = "macos")]
    if let Some(hold) = hold {
        let _ = hold.tap.stop();
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = hold;
    }
}

fn rollback(store: &MeetingsStore, id: i64, dir: &Path) {
    match store.delete_meeting(id) {
        Ok(DeleteOutcome::Deleted) => {}
        Ok(DeleteOutcome::DeletedAudioLeft { dir: left, error }) => {
            log::warn!("meeting {id} rollback left {}: {error}", left.display());
        }
        Err(err) => {
            log::warn!("meeting {id} rollback failed: {err}");
            let _ = std::fs::remove_dir_all(dir);
        }
    }
}

fn heard_audio(active: &Active) -> bool {
    #[cfg(target_os = "macos")]
    if let Some(tap) = &active.tap {
        if tap.has_heard_audio() {
            return true;
        }
    }
    active.feed.heard.load(Ordering::Relaxed)
}

fn finish_active(
    mut active: Active,
    reason: MeetingEnd,
    app: Option<&AppHandle>,
) -> Vec<MeetingWarning> {
    if let Some(mic) = active.mic.take() {
        mic.stop();
    }
    let mut warnings = active.feed.warnings.lock().unwrap_or_else(poison).clone();
    #[cfg(target_os = "macos")]
    if let Some(tap) = active.tap.take() {
        match tap.stop() {
            Ok(()) => {}
            Err(crate::meetings_tap::TapError::Silent) => {
                if !warnings.contains(&MeetingWarning::SystemAudioSilent) {
                    warnings.push(MeetingWarning::SystemAudioSilent);
                }
            }
            Err(err) => log::warn!("meeting tap stop: {}", err.code()),
        }
    }
    if !active.mic_only && active.fake && !active.feed.heard.load(Ordering::Relaxed) {
        if !warnings.contains(&MeetingWarning::SystemAudioSilent) {
            warnings.push(MeetingWarning::SystemAudioSilent);
        }
    }
    active.feed.finish_chunkers();
    active.feed.tx.lock().unwrap_or_else(poison).take();
    if let Some(worker) = active.worker.take() {
        let _ = worker.join();
    }
    flush_one(&active.feed.system_wav, &active.feed.write_failed);
    if let Some(wav) = active.feed.me_wav.lock().unwrap_or_else(poison).as_mut() {
        if let Err(err) = wav.flush() {
            active.feed.write_failed.store(true, Ordering::Relaxed);
            log::error!("meeting wav flush failed: {err}");
        }
    }
    if active.feed.write_failed.load(Ordering::Relaxed) {
        log::error!(
            "meeting {} write failed; finalising with audio already on disk",
            active.id
        );
    }
    if let Err(err) = active
        .store
        .finalise(active.id, matches!(reason, MeetingEnd::Slept))
    {
        log::error!("meeting {} finalise failed", active.id);
        let _ = err;
    } else if let Some(app) = app {
        crate::meeting_history_ops::run_transcript_retention(app, &active.store);
    }
    if warnings.contains(&MeetingWarning::SystemAudioSilent) {
        if let Err(err) = active.store.mark_system_audio_silent(active.id) {
            log::error!("meeting {} mark_system_audio_silent failed", active.id);
            let _ = err;
        }
    }
    warnings
}

fn flush_one(wav: &Mutex<AppendWav>, failed: &AtomicBool) {
    if let Err(err) = wav.lock().unwrap_or_else(poison).flush() {
        failed.store(true, Ordering::Relaxed);
        log::error!("meeting wav flush failed: {err}");
    }
}

fn arm_mic(
    app: &AppHandle,
    meeting_id: i64,
    feed: Arc<Feed>,
    session_origin: std::time::Instant,
) -> anyhow::Result<MeetingMic> {
    let dir = crate::portable::app_data_dir(app)?
        .join("meetings")
        .join(meeting_id.to_string());
    let selected = crate::settings::get_settings(app).selected_microphone;
    let mic = MeetingMic::from_wav(dir.join("mic.wav"), selected, session_origin)?;
    let hooked = Arc::clone(&feed);
    mic.set_on_samples(Arc::new(move |samples| {
        hooked.push_me_chunker(samples);
    }));
    mic.arm();
    Ok(mic)
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn usage_string_missing_reason(plist_path: &std::path::Path, readable: bool) -> String {
    let reason = if readable {
        "no usage key in Contents/Info.plist"
    } else {
        "Info.plist not readable"
    };
    format!(
        "system_audio_usage_string_missing: {reason} ({})",
        plist_path.display()
    )
}

#[cfg(target_os = "macos")]
fn bundle_plist_path() -> std::path::PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|exe| {
            exe.parent()
                .and_then(|dir| dir.parent())
                .map(|contents| contents.join("Info.plist"))
        })
        .unwrap_or_else(|| std::path::PathBuf::from("Contents/Info.plist"))
}

#[cfg(target_os = "macos")]
fn log_usage_string_missing(plist_path: &std::path::Path, readable: bool) -> MeetingRefusal {
    log::error!("{}", usage_string_missing_reason(plist_path, readable));
    MeetingRefusal::SystemAudioUsageStringMissing
}

#[cfg(target_os = "macos")]
fn bundle_plist() -> Result<String, MeetingRefusal> {
    let plist = bundle_plist_path();
    std::fs::read_to_string(&plist).map_err(|_| log_usage_string_missing(&plist, false))
}

#[cfg(target_os = "macos")]
fn map_tap(err: crate::meetings_tap::TapError) -> MeetingRefusal {
    match err {
        crate::meetings_tap::TapError::UsageStringMissing => {
            let plist = bundle_plist_path();
            log_usage_string_missing(&plist, true)
        }
        crate::meetings_tap::TapError::PermissionDenied => {
            MeetingRefusal::SystemAudioPermissionDenied
        }
        crate::meetings_tap::TapError::Silent => MeetingRefusal::SystemAudioUnavailable,
        crate::meetings_tap::TapError::Device(message) => {
            log::warn!("meeting system audio failed to start: {message}");
            MeetingRefusal::SystemAudioUnavailable
        }
        crate::meetings_tap::TapError::CoreAudio { cause, call, code } => {
            let mapped = match cause {
                crate::meetings_tap::TapFailureCause::Permission => {
                    crate::meeting_controller::SystemAudioFailureCause::Permission
                }
                crate::meetings_tap::TapFailureCause::Device => {
                    crate::meeting_controller::SystemAudioFailureCause::Device
                }
            };
            log::warn!(
                "meeting system audio failed to start: call={call} cause={mapped:?} code={code}"
            );
            MeetingRefusal::SystemAudioTapFailed {
                cause: mapped,
                call: call.to_string(),
                code,
            }
        }
    }
}

#[cfg(not(target_os = "macos"))]
struct TapHold;

impl MeetingSession {
    fn open_tracks(
        &self,
        model: &str,
        tap_ok: bool,
        live: bool,
        mic_only: bool,
    ) -> Result<StartedMeeting, MeetingRefusal> {
        if !mic_only && !tap_ok {
            return Err(MeetingRefusal::SystemAudioPermissionDenied);
        }
        let me_chunker = chunker(self.app.as_ref(), CHANNEL_ME, !live).map_err(|err| {
            log::warn!("meeting silero model failed to load: {err}");
            MeetingRefusal::SystemAudioUnavailable
        })?;
        let others_chunker = chunker(self.app.as_ref(), CHANNEL_OTHERS, !live).map_err(|err| {
            log::warn!("meeting silero model failed to load: {err}");
            MeetingRefusal::SystemAudioUnavailable
        })?;
        let hold = if mic_only {
            None
        } else if live {
            self.hold_tap()?
        } else {
            #[cfg(all(test, target_os = "macos"))]
            if let Some(fake_tap) = &self.test_tap_start {
                fake_tap().map_err(map_tap)?;
            }
            None
        };
        let root = self.root()?;
        let store = MeetingsStore::open(&root).map_err(refuse_io)?;
        let id = match store.start_meeting("Meeting", model) {
            Ok(id) => id,
            Err(err) => {
                release_hold(hold);
                return Err(refuse_io(err));
            }
        };
        let dir = root.join("meetings").join(id.to_string());
        if let Err(err) = std::fs::create_dir_all(&dir) {
            rollback(&store, id, &dir);
            release_hold(hold);
            return Err(refuse_io(err));
        }
        let system = match AppendWav::create(&dir.join("system.wav")) {
            Ok(wav) => wav,
            Err(err) => {
                rollback(&store, id, &dir);
                release_hold(hold);
                return Err(refuse_io(err));
            }
        };
        let me_wav = if live {
            None
        } else {
            match AppendWav::create(&dir.join("mic.wav")) {
                Ok(wav) => Some(wav),
                Err(err) => {
                    rollback(&store, id, &dir);
                    release_hold(hold);
                    return Err(refuse_io(err));
                }
            }
        };
        let (tx, rx) = mpsc::channel();
        let feed = Arc::new(Feed {
            system_wav: Mutex::new(system),
            me_wav: Mutex::new(me_wav),
            me: Mutex::new(me_chunker),
            others: Mutex::new(others_chunker),
            bleed_gate: Mutex::new(AudioBleedGate::new()),
            tx: Mutex::new(Some(tx)),
            write_failed: AtomicBool::new(false),
            heard: AtomicBool::new(false),
            pause_gate: RwLock::new(false),
            warnings: Mutex::new(Vec::new()),
            mic_name: Mutex::new(None),
        });
        let session_origin = std::time::Instant::now();
        let mic: Option<Arc<dyn SessionMic>> = if live {
            match self
                .app
                .as_ref()
                .map(|app| arm_mic(app, id, Arc::clone(&feed), session_origin))
            {
                Some(Ok(mic)) => {
                    if mic.fell_back() {
                        push_warning(&feed, MeetingWarning::MicFellBackToDefault);
                    }
                    *feed.mic_name.lock().unwrap_or_else(poison) = mic.mic_name();
                    Some(Arc::new(mic))
                }
                Some(Err(err)) => {
                    rollback(&store, id, &dir);
                    release_hold(hold);
                    return Err(refuse_io(err));
                }
                None => None,
            }
        } else {
            #[cfg(test)]
            if let Some(counter) = &self.test_mic_armed {
                counter.fetch_add(1, Ordering::SeqCst);
            }
            #[cfg(test)]
            {
                self.test_mic.clone()
            }
            #[cfg(not(test))]
            {
                None
            }
        };
        // Arm the tap onto the shared feed right after the mic opens, discarding pre-arm
        // tap samples so both tracks share `session_origin` (`t = 0`).
        #[cfg(target_os = "macos")]
        if let Some(hold) = hold.as_ref() {
            hold.arm(&feed);
        }
        // Tracks, row, WAVs, and mic are all open; nothing past this point can refuse (M-c1, F1).
        self.load_meeting_model(id, model);
        let worker = spawn_worker(
            store.clone(),
            id,
            rx,
            self.test_transcribe.clone(),
            self.app.clone(),
        );
        let started = StartedMeeting {
            id,
            mic_name: feed.mic_name.lock().unwrap_or_else(poison).clone(),
            warnings: feed.warnings.lock().unwrap_or_else(poison).clone(),
            mic_only,
        };
        *self.active.lock().unwrap_or_else(poison) = Some(Active {
            id,
            feed,
            worker: Some(worker),
            mic,
            #[cfg(target_os = "macos")]
            tap: hold.map(|hold| hold.tap),
            mic_only,
            fake: !live,
            store,
            paused: false,
        });
        Ok(started)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::audio_toolkit::read_wav_samples;
    use crate::managers::meetings::{test_lock, MeetingsStore};
    use crate::managers::transcription::TranscriptionManager;
    use crate::meeting_controller::{MeetingRefusal, MeetingWarning};

    const PARAKEET: &str = "handy-computer/parakeet-tdt-0.6b-v3-gguf";

    struct Harness {
        session: MeetingSession,
        dir: tempfile::TempDir,
        _app: tauri::App<tauri::test::MockRuntime>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    fn harness() -> Harness {
        let _lock = test_lock();
        let dir = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_builder()
            .plugin(tauri_plugin_store::Builder::default().build())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let tm = Arc::new(TranscriptionManager::new_for_test(app.handle().clone()));
        tm.install_fake_engine(PARAKEET);
        let transcribe_tm = Arc::clone(&tm);
        let pin_tm = Arc::clone(&tm);
        let clear_tm = Arc::clone(&tm);
        let session = MeetingSession::for_test(
            dir.path().to_path_buf(),
            PARAKEET,
            vec![PARAKEET.to_string()],
            Arc::new(move |audio| {
                transcribe_tm
                    .transcribe_meeting_chunk(audio)
                    .map_err(|err| err.to_string())
            }),
            Arc::new(move |model| pin_tm.pin_meeting_model(model)),
            Arc::new(move || clear_tm.clear_meeting_pin()),
        );
        Harness {
            session,
            dir,
            _app: app,
            _lock,
        }
    }

    fn track(dir: &std::path::Path, id: i64, name: &str) -> std::path::PathBuf {
        dir.join("meetings").join(id.to_string()).join(name)
    }

    #[test]
    fn sleep_finalises_meeting() {
        let harness = harness();
        let id = harness.session.start_for_test(true).unwrap();
        harness.session.push_me(&[0.0; 480]);
        harness.session.push_others(&[0.0; 480]);
        harness
            .session
            .end(crate::meeting_controller::MeetingEnd::Slept);
        assert!(!crate::meetings::meeting_is_recording());
        assert!(!set_meeting_active_now());
        let store = MeetingsStore::open(harness.dir.path()).unwrap();
        let row = store.meeting(id).unwrap();
        assert!(row.ended_at.is_some(), "sleep left ended_at null");
        assert_eq!(row.status, "transcript_ready");
        assert!(row.title.contains("Mac slept"), "title was {}", row.title);
        assert!(track(harness.dir.path(), id, "mic.wav").exists());
        assert!(track(harness.dir.path(), id, "system.wav").exists());
        let mic_len = std::fs::metadata(track(harness.dir.path(), id, "mic.wav"))
            .unwrap()
            .len();
        harness.session.push_me(&[0.0; 480]);
        assert_eq!(
            std::fs::metadata(track(harness.dir.path(), id, "mic.wav"))
                .unwrap()
                .len(),
            mic_len,
            "a stopped track kept accepting samples"
        );
    }

    fn set_meeting_active_now() -> bool {
        crate::managers::meetings::meeting_is_active()
    }

    #[test]
    fn stop_releases_a_leased_feed_records_a_gap_and_dispatches_notes() {
        use crate::meeting_controller::{MeetingController, MeetingState};
        use std::time::{Duration, Instant};

        struct Recorders(Arc<MeetingSession>);
        impl MeetingRecorders for Recorders {
            fn start(&self) -> Result<StartedMeeting, MeetingRefusal> {
                self.0.start()
            }

            fn stop(&self, id: i64, reason: MeetingEnd) -> Vec<MeetingWarning> {
                self.0.stop(id, reason)
            }
        }

        let _guard = test_lock();
        let dir = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let tm = Arc::new(TranscriptionManager::new_for_test(app.handle().clone()));
        tm.lease_engine_for_test(PARAKEET);
        let (entered, waiting) = mpsc::channel();
        let transcriber = Arc::clone(&tm);
        let stop_tm = Arc::clone(&tm);
        let wait = Duration::from_millis(40);
        let session = Arc::new(
            MeetingSession::for_test(
                dir.path().to_path_buf(),
                PARAKEET,
                vec![PARAKEET.into()],
                Arc::new(move |samples| {
                    let _ = entered.send(());
                    transcriber
                        .transcribe_meeting_chunk(samples)
                        .map_err(|err| err.to_string())
                }),
                Arc::new(|_| {}),
                Arc::new(|| {}),
            )
            .with_test_stop(Arc::new(move || stop_tm.begin_meeting_stop(wait))),
        );
        let controller = Arc::new(MeetingController::new(Box::new(Recorders(Arc::clone(
            &session,
        )))));
        controller.open_consent();
        let id = controller.confirm_start().unwrap().meeting_id.unwrap();
        session.push_others(&vec![0.5; 16_000 * 31]);
        waiting.recv_timeout(Duration::from_secs(1)).unwrap();
        let (queue, queued) = mpsc::channel();
        let start = Instant::now();
        let stopping = controller.stop_in_background(
            |_| {},
            move |id| {
                queue.send(id).unwrap();
            },
        );
        assert_eq!(stopping.state, MeetingState::Stopping);
        let queued_id = queued.recv_timeout(wait + Duration::from_secs(1));
        tm.release_engine_lease_for_test(PARAKEET);

        assert_eq!(queued_id.unwrap(), Some(id));
        assert!(start.elapsed() < wait + Duration::from_secs(1));
        assert_eq!(controller.state(), MeetingState::Idle);
        let store = MeetingsStore::open(dir.path()).unwrap();
        assert_eq!(store.meeting(id).unwrap().status, "transcript_ready");
        assert!(store
            .segments(id)
            .unwrap()
            .iter()
            .any(|segment| segment.text.is_empty()));
    }

    #[test]
    fn stop_flushes_and_unfinished_row_recovers() {
        let harness = harness();
        let samples = vec![0.0_f32; 960];
        let id = harness.session.start_for_test(true).unwrap();
        harness.session.push_me(&samples);
        harness.session.push_others(&samples);
        harness
            .session
            .end(crate::meeting_controller::MeetingEnd::Stopped);
        let store = MeetingsStore::open(harness.dir.path()).unwrap();
        let row = store.meeting(id).unwrap();
        assert!(row.ended_at.is_some());
        assert_eq!(row.status, "transcript_ready");
        let me = read_wav_samples(&track(harness.dir.path(), id, "mic.wav")).unwrap();
        let system = read_wav_samples(&track(harness.dir.path(), id, "system.wav")).unwrap();
        assert_eq!(me.len(), samples.len());
        assert_eq!(system.len(), samples.len());

        let id2 = harness.session.start_for_test(true).unwrap();
        harness.session.push_me(&samples);
        harness.session.push_others(&samples);
        let mic = track(harness.dir.path(), id2, "mic.wav");
        let system_path = track(harness.dir.path(), id2, "system.wav");
        let mic_bytes = std::fs::read(&mic).unwrap();
        let system_bytes = std::fs::read(&system_path).unwrap();
        harness.session.abandon();
        let store = MeetingsStore::open(harness.dir.path()).unwrap();
        assert_eq!(store.meeting(id2).unwrap().status, "recording");
        assert_eq!(store.recover_unfinished().unwrap(), 1);
        let recovered = store.meeting(id2).unwrap();
        assert_eq!(recovered.status, "transcript_ready");
        assert!(recovered.ended_at.is_some());
        assert_eq!(std::fs::read(&mic).unwrap(), mic_bytes);
        assert_eq!(std::fs::read(&system_path).unwrap(), system_bytes);
    }

    #[test]
    fn tap_denied_leaves_no_row_or_file() {
        let harness = harness();
        let err = harness.session.start_for_test(false).unwrap_err();
        assert_eq!(err, MeetingRefusal::SystemAudioPermissionDenied);
        assert!(!harness.dir.path().join("meetings").exists());
        assert!(!crate::managers::meetings::meeting_is_active());
    }

    #[test]
    fn silero_unavailable_in_live_start_leaves_no_row_or_file() {
        let harness = harness();
        let err = harness
            .session
            .open_tracks(PARAKEET, true, true, false)
            .err()
            .expect("live start without Silero must fail");
        assert_eq!(err, MeetingRefusal::SystemAudioUnavailable);
        assert!(!harness.dir.path().join("meetings").exists());
    }

    #[test]
    fn silent_tap_raises_warning() {
        let harness = harness();
        let id = harness.session.start_for_test(true).unwrap();
        let early = harness.session.poll_id(id, 10);
        assert!(early.warnings.contains(&MeetingWarning::SystemAudioSilent));
        harness.session.set_heard(true);
        let heard = harness.session.poll_id(id, 11);
        assert!(!heard.warnings.contains(&MeetingWarning::SystemAudioSilent));
        harness.session.set_heard(false);
        let warnings = harness
            .session
            .end(crate::meeting_controller::MeetingEnd::Stopped);
        assert!(warnings.contains(&MeetingWarning::SystemAudioSilent));
        let store = MeetingsStore::open(harness.dir.path()).unwrap();
        let row = store.meeting(id).unwrap();
        assert_eq!(row.status, "transcript_ready");
        assert!(row.ended_at.is_some());
    }

    #[test]
    fn start_notes_records_both_tracks_feeds_live_segments_and_stop_saves_meeting() {
        let _lock = test_lock();
        let dir = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_builder()
            .plugin(tauri_plugin_store::Builder::default().build())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let tm = Arc::new(TranscriptionManager::new_for_test(app.handle().clone()));
        tm.install_fake_engine(PARAKEET);
        let calls = Arc::new(Mutex::new(0usize));
        let calls_ref = Arc::clone(&calls);
        let pin_tm = Arc::clone(&tm);
        let clear_tm = Arc::clone(&tm);
        let session = Arc::new(MeetingSession::for_test(
            dir.path().to_path_buf(),
            PARAKEET,
            vec![PARAKEET.to_string()],
            Arc::new(move |_audio| {
                let mut n = calls_ref.lock().unwrap();
                *n += 1;
                Ok(format!("segment-{}", *n))
            }),
            Arc::new(move |model| pin_tm.pin_meeting_model(model)),
            Arc::new(move || clear_tm.clear_meeting_pin()),
        ));

        struct ArcRecorders(Arc<MeetingSession>);
        impl MeetingRecorders for ArcRecorders {
            fn start(&self) -> Result<StartedMeeting, MeetingRefusal> {
                self.0.start()
            }
            fn stop(&self, id: i64, reason: MeetingEnd) -> Vec<MeetingWarning> {
                self.0.stop(id, reason)
            }
            fn poll(&self, id: i64, elapsed: u64) -> SessionPoll {
                self.0.poll(id, elapsed)
            }
        }

        let controller = crate::meeting_controller::MeetingController::new(Box::new(ArcRecorders(
            Arc::clone(&session),
        )));
        assert_eq!(
            controller.open_consent().state,
            crate::meeting_controller::MeetingState::ConsentOpen
        );
        let started = controller.confirm_start().unwrap();
        assert_eq!(
            started.state,
            crate::meeting_controller::MeetingState::Recording
        );
        let id = started.meeting_id.expect("numeric meeting id");

        // Speech burst (amplitude 0.25 > energy threshold) followed by silence on both Me & Others
        let mut speech = vec![0.25_f32; 480 * 12];
        speech.extend(std::iter::repeat_n(0.0_f32, 480 * 20));
        session.push_me(&speech);
        session.push_others(&speech);

        let stopped = controller.stop();
        assert_eq!(stopped.state, crate::meeting_controller::MeetingState::Idle);
        assert_eq!(stopped.meeting_id, Some(id));

        let store = MeetingsStore::open(dir.path()).unwrap();
        let row = store.meeting(id).unwrap();
        assert_eq!(row.status, "transcript_ready");
        assert!(row.ended_at.is_some());

        let me_wav = read_wav_samples(&track(dir.path(), id, "mic.wav")).unwrap();
        let sys_wav = read_wav_samples(&track(dir.path(), id, "system.wav")).unwrap();
        assert_eq!(me_wav.len(), speech.len());
        assert_eq!(sys_wav.len(), speech.len());

        let segs = store.segments(id).unwrap();
        assert_eq!(
            segs.len(),
            2,
            "expected 1 Me + 1 Others segment, got {segs:?}"
        );
        let channels: Vec<&str> = segs.iter().map(|s| s.channel.as_str()).collect();
        assert!(channels.contains(&"me") && channels.contains(&"others"));
        assert!(segs.iter().all(|s| s.text.starts_with("segment-")));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn r3_step4_fake_tap_bad_obj_and_hog_reach_confirm_start_as_named_refusal() {
        use crate::meeting_controller::{MeetingState, SystemAudioFailureCause};
        use crate::meetings_tap::map_os_call;
        use cidre::core_audio::hardware_err;
        use cidre::os;

        struct ArcRecorders(Arc<MeetingSession>);
        impl MeetingRecorders for ArcRecorders {
            fn start(&self) -> Result<StartedMeeting, MeetingRefusal> {
                self.0.start()
            }
            fn stop(&self, id: i64, reason: MeetingEnd) -> Vec<MeetingWarning> {
                self.0.stop(id, reason)
            }
            fn poll(&self, id: i64, elapsed: u64) -> SessionPoll {
                self.0.poll(id, elapsed)
            }
        }

        let cases = [
            (
                "create_process_tap",
                hardware_err::BAD_OBJ,
                SystemAudioFailureCause::Device,
                "!obj",
            ),
            (
                "create_process_tap",
                hardware_err::PERMISSIONS,
                SystemAudioFailureCause::Permission,
                "!hog",
            ),
            (
                "device_start",
                os::Error::new(i32::from_be_bytes(*b"!dev")).unwrap(),
                SystemAudioFailureCause::Device,
                "!dev",
            ),
        ];

        for (call_name, os_err, expected_cause, expected_fcc) in cases {
            let mut h = harness();
            h.session = h
                .session
                .with_fake_tap(Arc::new(move || Err(map_os_call(call_name, os_err))));
            let controller = crate::meeting_controller::MeetingController::new(Box::new(
                ArcRecorders(Arc::new(h.session)),
            ));
            controller.open_consent();
            let err = controller
                .confirm_start()
                .expect_err("failing tap must refuse confirm_start");
            match err {
                MeetingRefusal::SystemAudioTapFailed { cause, call, code } => {
                    assert_eq!(cause, expected_cause);
                    assert_eq!(call, call_name);
                    assert!(
                        code.contains(expected_fcc),
                        "expected {expected_fcc} in code {code:?}"
                    );
                }
                other => panic!("expected SystemAudioTapFailed, got {other:?}"),
            }
            assert_eq!(controller.state(), MeetingState::ConsentOpen);
            assert!(!h.dir.path().join("meetings").exists());
            assert!(!crate::managers::meetings::meeting_is_active());
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn r3_mic_only_start_arms_mic_while_failed_normal_tap_refuses_and_arms_nothing() {
        use std::sync::atomic::AtomicUsize;

        use crate::meeting_controller::{MeetingState, SystemAudioFailureCause};
        use crate::meetings_tap::map_os_call;
        use cidre::core_audio::hardware_err;

        struct ArcRecorders(Arc<MeetingSession>);
        impl MeetingRecorders for ArcRecorders {
            fn start(&self) -> Result<StartedMeeting, MeetingRefusal> {
                self.0.start()
            }
            fn start_mic_only(&self) -> Result<StartedMeeting, MeetingRefusal> {
                self.0.start_mic_only()
            }
            fn stop(&self, id: i64, reason: MeetingEnd) -> Vec<MeetingWarning> {
                self.0.stop(id, reason)
            }
            fn poll(&self, id: i64, elapsed: u64) -> SessionPoll {
                self.0.poll(id, elapsed)
            }
        }

        let tap_calls = Arc::new(AtomicUsize::new(0));
        let tap_calls_cb = Arc::clone(&tap_calls);
        let mic_arms = Arc::new(AtomicUsize::new(0));

        let mut h = harness();
        h.session = h
            .session
            .with_fake_tap(Arc::new(move || {
                tap_calls_cb.fetch_add(1, Ordering::SeqCst);
                Err(map_os_call("create_process_tap", hardware_err::BAD_OBJ))
            }))
            .with_mic_arm_counter(Arc::clone(&mic_arms));
        let session = Arc::new(h.session);
        let controller = crate::meeting_controller::MeetingController::new(Box::new(ArcRecorders(
            Arc::clone(&session),
        )));

        controller.open_consent();
        // 1. Normal start with a failing tap returns the named refusal and arms nothing.
        let err = controller
            .confirm_start()
            .expect_err("normal start must refuse on failing tap");
        assert!(matches!(
            err,
            MeetingRefusal::SystemAudioTapFailed {
                cause: SystemAudioFailureCause::Device,
                ref call,
                ref code,
            } if call == "create_process_tap" && code.contains("!obj")
        ));
        assert_eq!(tap_calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            mic_arms.load(Ordering::SeqCst),
            0,
            "failed normal start must not arm mic"
        );
        assert_eq!(controller.state(), MeetingState::ConsentOpen);
        assert!(!h.dir.path().join("meetings").exists());

        // 2. Mic-only start skips the tap, arms the mic, and carries mic_only: true.
        let started = controller
            .confirm_start_mic_only()
            .expect("mic-only start must succeed even when system-audio tap would fail");
        assert_eq!(started.state, MeetingState::Recording);
        assert!(started.mic_only, "status must carry mic_only: true");
        assert_eq!(
            tap_calls.load(Ordering::SeqCst),
            1,
            "mic-only start must skip the system-audio tap"
        );
        assert_eq!(
            mic_arms.load(Ordering::SeqCst),
            1,
            "mic-only start must arm the mic"
        );
        let id = started.meeting_id.expect("meeting row id");
        assert!(
            !session
                .poll_id(id, 15)
                .warnings
                .contains(&MeetingWarning::SystemAudioSilent),
            "mic-only meeting must not raise SystemAudioSilent"
        );
        session.push_me(&[0.0; 480]);
        let stopped = controller.stop();
        assert_eq!(stopped.state, MeetingState::Idle);
        assert!(stopped.mic_only);
        assert!(track(h.dir.path(), id, "mic.wav").exists());
    }

    #[test]
    fn ac_b19n_stop_persists_system_audio_silent_and_list_from_store_exposes_it() {
        // 1. Silent system audio + Stop -> system_audio_silent == true in list_from_store and JSON.
        {
            let h1 = harness();
            let id1 = h1.session.start_for_test(true).unwrap();
            let w1 = h1
                .session
                .end(crate::meeting_controller::MeetingEnd::Stopped);
            assert!(w1.contains(&MeetingWarning::SystemAudioSilent));
            let store1 = MeetingsStore::open(h1.dir.path()).unwrap();
            assert!(store1.system_audio_silent(id1).unwrap());
            let items1 = crate::meetings_list::list_from_store(&store1).unwrap();
            let item1 = items1
                .iter()
                .find(|it| it.id == id1)
                .expect("saved meeting");
            assert!(item1.system_audio_silent);
            let val1 = serde_json::to_value(item1).unwrap();
            assert_eq!(
                val1["system_audio_silent"],
                serde_json::Value::Bool(true),
                "MeetingListItem JSON must expose system_audio_silent: true after silent Stop"
            );
            println!(
                "AC_B19N_REAL_STOP_ITEM_JSON={}",
                serde_json::to_string(item1).unwrap()
            );
        }

        // 2. Heard system audio + Stop -> system_audio_silent == false.
        {
            let h2 = harness();
            let id2 = h2.session.start_for_test(true).unwrap();
            h2.session.set_heard(true);
            let w2 = h2
                .session
                .end(crate::meeting_controller::MeetingEnd::Stopped);
            assert!(!w2.contains(&MeetingWarning::SystemAudioSilent));
            let store2 = MeetingsStore::open(h2.dir.path()).unwrap();
            assert!(!store2.system_audio_silent(id2).unwrap());
            let items2 = crate::meetings_list::list_from_store(&store2).unwrap();
            let item2 = items2
                .iter()
                .find(|it| it.id == id2)
                .expect("saved meeting");
            assert!(!item2.system_audio_silent);
            assert_eq!(
                serde_json::to_value(item2).unwrap()["system_audio_silent"],
                serde_json::Value::Bool(false)
            );
        }

        // 3. Silent system audio + Slept -> system_audio_silent == true.
        {
            let h3 = harness();
            let id3 = h3.session.start_for_test(true).unwrap();
            let w3 = h3.session.end(crate::meeting_controller::MeetingEnd::Slept);
            assert!(w3.contains(&MeetingWarning::SystemAudioSilent));
            let store3 = MeetingsStore::open(h3.dir.path()).unwrap();
            assert!(store3.system_audio_silent(id3).unwrap());
            let items3 = crate::meetings_list::list_from_store(&store3).unwrap();
            let item3 = items3
                .iter()
                .find(|it| it.id == id3)
                .expect("saved meeting");
            assert!(item3.system_audio_silent);
            assert_eq!(
                serde_json::to_value(item3).unwrap()["system_audio_silent"],
                serde_json::Value::Bool(true)
            );
        }

        // 4. Mic-only start + Stop -> system_audio_silent == false.
        {
            let h4 = harness();
            let started4 = h4.session.start_mic_only().unwrap();
            let id4 = started4.id;
            let w4 = h4
                .session
                .end(crate::meeting_controller::MeetingEnd::Stopped);
            assert!(!w4.contains(&MeetingWarning::SystemAudioSilent));
            let store4 = MeetingsStore::open(h4.dir.path()).unwrap();
            assert!(!store4.system_audio_silent(id4).unwrap());
            let items4 = crate::meetings_list::list_from_store(&store4).unwrap();
            let item4 = items4
                .iter()
                .find(|it| it.id == id4)
                .expect("saved meeting");
            assert!(!item4.system_audio_silent);
            assert_eq!(
                serde_json::to_value(item4).unwrap()["system_audio_silent"],
                serde_json::Value::Bool(false)
            );
        }
    }

    #[test]
    fn t_i1_usage_string_missing_reason_names_code_and_path() {
        let plist = std::path::Path::new("/Applications/Coco Voice.app/Contents/Info.plist");

        let missing_key = usage_string_missing_reason(plist, true);
        assert!(missing_key.contains("system_audio_usage_string_missing"));
        assert!(missing_key.contains("no usage key in Contents/Info.plist"));
        assert!(missing_key.contains("/Applications/Coco Voice.app/Contents/Info.plist"));

        let unreadable = usage_string_missing_reason(plist, false);
        assert!(unreadable.contains("system_audio_usage_string_missing"));
        assert!(unreadable.contains("Info.plist not readable"));
        assert!(unreadable.contains("/Applications/Coco Voice.app/Contents/Info.plist"));
    }

    /// T-mc2 (M-c1, session part, F1): `start_for_test(true)` invokes `test_load`
    /// exactly once with the new meeting id and pinned model, after the row exists
    /// in SQLite, and keeps the meeting started with tracks open.
    #[test]
    fn t_mc2_session_open_tracks_calls_test_load_once_after_id_exists() {
        let _lock = test_lock();
        let dir = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_builder()
            .plugin(tauri_plugin_store::Builder::default().build())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let tm = Arc::new(TranscriptionManager::new_for_test(app.handle().clone()));
        let pin_tm = Arc::clone(&tm);
        let clear_tm = Arc::clone(&tm);
        let transcribe_tm = Arc::clone(&tm);
        let load_calls: Arc<Mutex<Vec<(i64, String, bool)>>> = Arc::new(Mutex::new(Vec::new()));
        let load_calls_ref = Arc::clone(&load_calls);
        let root_for_check = dir.path().to_path_buf();

        let session = MeetingSession::for_test(
            dir.path().to_path_buf(),
            PARAKEET,
            vec![PARAKEET.to_string()],
            Arc::new(move |audio| {
                transcribe_tm
                    .transcribe_meeting_chunk(audio)
                    .map_err(|err| err.to_string())
            }),
            Arc::new(move |model| pin_tm.pin_meeting_model(model)),
            Arc::new(move || clear_tm.clear_meeting_pin()),
        )
        .with_test_load(Arc::new(move |meeting_id, model_id| {
            let row_exists = MeetingsStore::open(&root_for_check)
                .ok()
                .and_then(|store| store.meeting(meeting_id).ok())
                .is_some();
            load_calls_ref
                .lock()
                .unwrap()
                .push((meeting_id, model_id.to_string(), row_exists));
        }));

        let id = session.start_for_test(true).expect("meeting should start");
        let recorded = load_calls.lock().unwrap().clone();
        assert_eq!(recorded, vec![(id, PARAKEET.to_string(), true)]);
        assert!(crate::managers::meetings::meeting_is_active());
        assert!(track(dir.path(), id, "mic.wav").exists());
        assert!(track(dir.path(), id, "system.wav").exists());

        session.end(crate::meeting_controller::MeetingEnd::Stopped);
    }

    /// T-mc2b (M-c1, F1): a refused start (`start_for_test(false)`) makes zero
    /// `test_load` calls and clears the meeting pin.
    #[test]
    fn t_mc2b_refused_start_makes_zero_load_calls_and_clears_pin() {
        let _lock = test_lock();
        let dir = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_builder()
            .plugin(tauri_plugin_store::Builder::default().build())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let tm = Arc::new(TranscriptionManager::new_for_test(app.handle().clone()));
        let pin_tm = Arc::clone(&tm);
        let clear_tm = Arc::clone(&tm);
        let transcribe_tm = Arc::clone(&tm);
        let load_calls: Arc<Mutex<Vec<(i64, String)>>> = Arc::new(Mutex::new(Vec::new()));
        let load_calls_ref = Arc::clone(&load_calls);

        let session = MeetingSession::for_test(
            dir.path().to_path_buf(),
            PARAKEET,
            vec![PARAKEET.to_string()],
            Arc::new(move |audio| {
                transcribe_tm
                    .transcribe_meeting_chunk(audio)
                    .map_err(|err| err.to_string())
            }),
            Arc::new(move |model| pin_tm.pin_meeting_model(model)),
            Arc::new(move || clear_tm.clear_meeting_pin()),
        )
        .with_test_load(Arc::new(move |meeting_id, model_id| {
            load_calls_ref
                .lock()
                .unwrap()
                .push((meeting_id, model_id.to_string()));
        }));

        let err = session
            .start_for_test(false)
            .expect_err("denied tap must refuse start");
        assert_eq!(err, MeetingRefusal::SystemAudioPermissionDenied);
        assert!(
            load_calls.lock().unwrap().is_empty(),
            "refused start must make zero load calls"
        );
        assert!(
            !crate::managers::meetings::meeting_is_active(),
            "refused start must clear meeting active / pin state"
        );
    }

    const LIVE_CANARY_ID: &str =
        "handy-computer/canary-180m-flash-gguf/canary-180m-flash-Q8_0.gguf";
    const LIVE_PARAKEET_Q8_ID: &str = "handy-computer/parakeet-ultra-gguf/parakeet-ultra-Q8_0.gguf";

    /// Resolve a read-only GGUF file in the shared Hugging Face hub cache without
    /// downloading or copying anything.
    fn find_hf_cache_relative(hub_dir: &Path, repo_id: &str, filename: &str) -> String {
        let rel_base = format!("models--{}/snapshots", repo_id.replace('/', "--"));
        let snapshots = hub_dir.join(&rel_base);
        std::fs::read_dir(&snapshots)
            .ok()
            .and_then(|entries| {
                entries.filter_map(|entry| entry.ok()).find_map(|entry| {
                    let candidate = entry.path().join(filename);
                    if candidate.is_file() {
                        let rev = entry.file_name();
                        Some(format!("{rel_base}/{}/{filename}", rev.to_string_lossy()))
                    } else {
                        None
                    }
                })
            })
            .unwrap_or_else(|| {
                panic!(
                    "missing {filename} under {}; download the model into the shared HF cache first",
                    snapshots.display()
                )
            })
    }

    fn seed_hf_catalog_model(
        id: &str,
        name: &str,
        relative_filename: String,
    ) -> crate::managers::model::ModelInfo {
        crate::managers::model::ModelInfo {
            id: id.to_string(),
            name: name.to_string(),
            description: "Read-only HF cache fixture".to_string(),
            filename: relative_filename,
            source: crate::managers::model::ModelSource::Local,
            size_mb: 0,
            is_downloaded: true,
            is_downloading: false,
            partial_size: 0,
            is_directory: false,
            engine_type: crate::managers::model::EngineType::TranscribeCpp,
            accuracy_score: 0.9,
            speed_score: 0.9,
            supports_translation: false,
            is_recommended: false,
            measured_best: None,
            supported_languages: vec!["en".to_string()],
            supports_language_selection: true,
            is_custom: false,
            supports_streaming: false,
            supports_language_detection: true,
        }
    }

    /// T-mc1 shared runner (F2, C2): real `TranscriptionManager` with NO
    /// pre-installed engine, real `ModelManager::for_test_in_dir` seeded read-only
    /// from the shared HF cache, started via `MeetingSession::start_for_test(true)`
    /// with `test_pin`, `test_load`, and `test_transcribe` wired to the real manager.
    fn run_live_meeting_cold_start(target_model_id: &str) {
        let _lock = test_lock();
        let hub_dir = std::env::var("HOME")
            .map(PathBuf::from)
            .expect("HOME is set")
            .join(".cache/huggingface/hub");

        let mut models = std::collections::HashMap::new();
        for (id, name, repo_id, file) in [
            (
                LIVE_CANARY_ID,
                "Canary 180M Flash Q8_0",
                "handy-computer/canary-180m-flash-gguf",
                "canary-180m-flash-Q8_0.gguf",
            ),
            (
                LIVE_PARAKEET_Q8_ID,
                "Parakeet Ultra Q8_0",
                "handy-computer/parakeet-ultra-gguf",
                "parakeet-ultra-Q8_0.gguf",
            ),
        ] {
            let rel = find_hf_cache_relative(&hub_dir, repo_id, file);
            models.insert(id.to_string(), seed_hf_catalog_model(id, name, rel));
        }

        let app = tauri::test::mock_builder()
            .plugin(tauri_plugin_store::Builder::default().build())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let mm = Arc::new(ModelManager::for_test_in_dir(hub_dir, models));
        let tm = Arc::new(TranscriptionManager::new_for_test_with_models(
            app.handle().clone(),
            mm,
        ));
        assert!(
            !tm.is_model_loaded(),
            "T-mc1 must start cold with no engine pre-installed"
        );

        let dir = tempfile::tempdir().expect("create meeting tempdir");
        let fixture_dir = tempfile::tempdir().expect("create say fixture tempdir");
        let aiff = fixture_dir.path().join("fixture.aiff");
        let wav = fixture_dir.path().join("fixture.wav");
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

        let speech = read_wav_samples(&wav).expect("read 16 kHz fixture wav");
        let mut audio = vec![0.0_f32; 16_000];
        audio.extend(speech);
        audio.resize(audio.len() + 32_000, 0.0);

        let chunk_errors: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let chunk_errors_ref = Arc::clone(&chunk_errors);
        let pin_tm = Arc::clone(&tm);
        let load_tm = Arc::clone(&tm);
        let clear_tm = Arc::clone(&tm);
        let transcribe_tm = Arc::clone(&tm);

        let session = MeetingSession::for_test(
            dir.path().to_path_buf(),
            target_model_id,
            vec![LIVE_CANARY_ID.to_string(), LIVE_PARAKEET_Q8_ID.to_string()],
            Arc::new(move |samples| {
                let res = transcribe_tm
                    .transcribe_meeting_chunk(samples)
                    .map_err(|err| err.to_string());
                if let Err(err) = &res {
                    chunk_errors_ref.lock().unwrap().push(err.clone());
                }
                res
            }),
            Arc::new(move |model| pin_tm.pin_meeting_model(model)),
            Arc::new(move || clear_tm.clear_meeting_pin()),
        )
        .with_test_load(Arc::new(move |meeting_id, model_id| {
            load_tm.start_meeting_model_load(meeting_id, model_id);
        }));

        let id = session.start_for_test(true).expect("start cold meeting");
        for slice in audio.chunks(512) {
            session.push_me(slice);
        }
        session.end(crate::meeting_controller::MeetingEnd::Stopped);

        let errs = chunk_errors.lock().unwrap().clone();
        assert!(
            errs.iter().all(|e| !e.contains("Model is not loaded")),
            "cold-start meeting chunk hit unloaded engine: {errs:?}"
        );
        assert!(errs.is_empty(), "cold-start chunk errors: {errs:?}");
        assert_eq!(
            tm.get_current_model().as_deref(),
            Some(target_model_id),
            "current model must equal the pinned catalog id"
        );

        let store = MeetingsStore::open(dir.path()).expect("reopen meetings store");
        let segments = store.segments(id).expect("read stored segments");
        let joined = segments
            .iter()
            .map(|seg| seg.text.trim())
            .filter(|text| !text.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        assert!(
            !joined.is_empty(),
            "expected non-empty transcribed text from cold-start meeting, got segments={segments:?}"
        );
    }

    #[test]
    #[ignore = "live: needs macOS say/afconvert and cached Canary 180M Flash GGUF"]
    fn live_meeting_cold_start_canary() {
        run_live_meeting_cold_start(LIVE_CANARY_ID);
    }

    #[test]
    #[ignore = "live: needs macOS say/afconvert and cached Parakeet Ultra Q8_0 GGUF"]
    fn live_meeting_cold_start_parakeet_q8() {
        run_live_meeting_cold_start(LIVE_PARAKEET_Q8_ID);
    }

    #[test]
    fn pause_gates_mic_and_system_tap_and_resume_continues_same_meeting() {
        let _lock = test_lock();
        let dir = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_builder()
            .plugin(tauri_plugin_store::Builder::default().build())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let tm = Arc::new(TranscriptionManager::new_for_test(app.handle().clone()));
        tm.install_fake_engine(PARAKEET);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let pin_tm = Arc::clone(&tm);
        let clear_tm = Arc::clone(&tm);
        let session = Arc::new(MeetingSession::for_test(
            dir.path().to_path_buf(),
            PARAKEET,
            vec![PARAKEET.to_string()],
            Arc::new(move |_audio| {
                let n = calls_ref.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(format!("seg-{n}"))
            }),
            Arc::new(move |model| pin_tm.pin_meeting_model(model)),
            Arc::new(move || clear_tm.clear_meeting_pin()),
        ));

        struct PauseRecorders(Arc<MeetingSession>);
        impl MeetingRecorders for PauseRecorders {
            fn start(&self) -> Result<StartedMeeting, MeetingRefusal> {
                self.0.start()
            }
            fn stop(&self, id: i64, reason: MeetingEnd) -> Vec<MeetingWarning> {
                self.0.stop(id, reason)
            }
            fn poll(&self, id: i64, elapsed: u64) -> SessionPoll {
                self.0.poll(id, elapsed)
            }
            fn pause(&self, id: i64) {
                self.0.pause(id);
            }
            fn resume(&self, id: i64) {
                self.0.resume(id);
            }
        }

        let controller = crate::meeting_controller::MeetingController::new(Box::new(
            PauseRecorders(Arc::clone(&session)),
        ));
        controller.open_consent();
        let started = controller.confirm_start().unwrap();
        let id = started.meeting_id.expect("meeting id");

        let mut speech = vec![0.25_f32; 480 * 16];
        speech.extend(std::iter::repeat_n(0.0_f32, 480 * 20));

        // Pause immediately and push speech + silence on BOTH mic and system tap.
        let paused = controller.pause();
        assert_eq!(
            paused.state,
            crate::meeting_controller::MeetingState::Paused
        );
        session.push_me(&speech);
        session.push_others(&speech);
        // Give the worker thread a moment to process anything that mistakenly queued.
        std::thread::sleep(std::time::Duration::from_millis(80));

        let mic_path = track(dir.path(), id, "mic.wav");
        let sys_path = track(dir.path(), id, "system.wav");
        let me_paused_frames = read_wav_samples(&mic_path).unwrap().len();
        let sys_paused_frames = read_wav_samples(&sys_path).unwrap().len();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let segs_while_paused = store.segments(id).unwrap().len();
        let transcribe_calls_while_paused = calls.load(Ordering::SeqCst);

        assert_eq!(
            me_paused_frames, 0,
            "mic.wav received {me_paused_frames} frames while paused"
        );
        assert_eq!(
            sys_paused_frames, 0,
            "system.wav received {sys_paused_frames} frames while paused"
        );
        assert_eq!(
            segs_while_paused, 0,
            "meetings.db received {segs_while_paused} segments while paused"
        );
        assert_eq!(
            transcribe_calls_while_paused, 0,
            "transcriber ran {transcribe_calls_while_paused} time(s) while paused"
        );

        // Resume and push speech + silence on both tracks: same meeting_id, one file per source.
        let resumed = controller.resume();
        assert_eq!(
            resumed.state,
            crate::meeting_controller::MeetingState::Recording
        );
        assert_eq!(resumed.meeting_id, Some(id));
        session.push_me(&speech);
        session.push_others(&speech);

        let stopped = controller.stop();
        assert_eq!(stopped.state, crate::meeting_controller::MeetingState::Idle);
        assert_eq!(stopped.meeting_id, Some(id));

        let all_meetings = store.list_meetings().unwrap();
        assert_eq!(all_meetings.len(), 1);
        assert_eq!(all_meetings[0].id, id);

        let mut files: Vec<String> =
            std::fs::read_dir(dir.path().join("meetings").join(id.to_string()))
                .unwrap()
                .filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().to_string())
                .collect();
        files.sort();
        assert_eq!(files, vec!["mic.wav".to_string(), "system.wav".to_string()]);

        assert_eq!(read_wav_samples(&mic_path).unwrap().len(), speech.len());
        assert_eq!(read_wav_samples(&sys_path).unwrap().len(), speech.len());
        assert_eq!(store.segments(id).unwrap().len(), 2);
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn pause_drains_in_flight_push_so_no_samples_land_after_pause_returns() {
        let _lock = test_lock();
        let dir = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_builder()
            .plugin(tauri_plugin_store::Builder::default().build())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let tm = Arc::new(TranscriptionManager::new_for_test(app.handle().clone()));
        tm.install_fake_engine(PARAKEET);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let pin_tm = Arc::clone(&tm);
        let clear_tm = Arc::clone(&tm);
        let session = Arc::new(MeetingSession::for_test(
            dir.path().to_path_buf(),
            PARAKEET,
            vec![PARAKEET.to_string()],
            Arc::new(move |_audio| {
                let n = calls_ref.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(format!("seg-{n}"))
            }),
            Arc::new(move |model| pin_tm.pin_meeting_model(model)),
            Arc::new(move || clear_tm.clear_meeting_pin()),
        ));

        let id = session.start_for_test(true).unwrap();
        let feed = Arc::clone(&session.active.lock().unwrap().as_ref().unwrap().feed);

        let mut speech = vec![0.25_f32; 480 * 16];
        speech.extend(std::iter::repeat_n(0.0_f32, 480 * 20));
        let sys_path = track(dir.path(), id, "system.wav");

        // Block an in-flight push between the pause check and the WAV write by holding
        // `system_wav`. In `push_others`, `feed.heard` flips true right after the pause
        // check and right before locking `system_wav`.
        let wav_guard = feed.system_wav.lock().unwrap();
        let push_feed = Arc::clone(&feed);
        let push_speech = speech.clone();
        let push_handle = std::thread::spawn(move || {
            push_feed.push_others(&push_speech);
        });

        let wait_start = std::time::Instant::now();
        while !feed.heard.load(Ordering::Acquire) {
            assert!(
                wait_start.elapsed() < std::time::Duration::from_secs(2),
                "push_others never reached the write lock"
            );
            std::thread::yield_now();
        }

        // Run Pause on another thread while the push is blocked between check and write.
        let (paused_tx, paused_rx) = mpsc::channel();
        let pause_session = Arc::clone(&session);
        let pause_handle = std::thread::spawn(move || {
            pause_session.pause_id(id);
            let _ = paused_tx.send(());
        });

        let pause_returned_early = paused_rx
            .recv_timeout(std::time::Duration::from_millis(120))
            .is_ok();
        let wav_samples_when_pause_returned_early = if pause_returned_early {
            read_wav_samples(&sys_path).unwrap().len()
        } else {
            0
        };

        drop(wav_guard);
        push_handle.join().unwrap();
        if !pause_returned_early {
            paused_rx
                .recv_timeout(std::time::Duration::from_secs(2))
                .expect("pause_id did not complete after in-flight push finished");
        }
        pause_handle.join().unwrap();

        {
            feed.system_wav.lock().unwrap().flush().unwrap();
        }
        let samples_after_pause = read_wav_samples(&sys_path).unwrap().len();
        assert!(
            !pause_returned_early,
            "pause_id returned while an in-flight push was still blocked before writing \
             (WAV had {wav_samples_when_pause_returned_early} samples at pause return and \
             {samples_after_pause} samples after the in-flight push wrote)"
        );

        // Once pause_id has returned, no subsequent audio may reach WAV or chunker.
        std::thread::sleep(std::time::Duration::from_millis(80));
        let calls_at_pause = calls.load(Ordering::SeqCst);
        let wav_at_pause = read_wav_samples(&sys_path).unwrap().len();

        session.push_others(&speech);
        session.push_me(&speech);
        std::thread::sleep(std::time::Duration::from_millis(80));
        {
            feed.system_wav.lock().unwrap().flush().unwrap();
            if let Some(wav) = feed.me_wav.lock().unwrap().as_mut() {
                wav.flush().unwrap();
            }
        }
        assert_eq!(
            read_wav_samples(&sys_path).unwrap().len(),
            wav_at_pause,
            "system.wav grew after pause_id returned"
        );
        assert_eq!(
            read_wav_samples(&track(dir.path(), id, "mic.wav"))
                .unwrap()
                .len(),
            0,
            "mic.wav received samples after pause_id returned"
        );
        assert_eq!(
            calls.load(Ordering::SeqCst),
            calls_at_pause,
            "chunker/transcriber ran after pause_id returned"
        );

        session.end(MeetingEnd::Stopped);
    }

    #[test]
    fn pause_and_resume_call_set_user_paused_outside_active_lock() {
        let _lock = test_lock();
        let dir = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_builder()
            .plugin(tauri_plugin_store::Builder::default().build())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let tm = Arc::new(TranscriptionManager::new_for_test(app.handle().clone()));
        tm.install_fake_engine(PARAKEET);
        let pin_tm = Arc::clone(&tm);
        let clear_tm = Arc::clone(&tm);

        struct ReentrantMicStub {
            session: Mutex<Option<Arc<MeetingSession>>>,
            events: Arc<Mutex<Vec<(bool, bool, bool)>>>,
        }

        impl SessionMic for ReentrantMicStub {
            fn set_user_paused(&self, paused: bool) {
                let session = self
                    .session
                    .lock()
                    .unwrap()
                    .clone()
                    .expect("session wired before pause");
                let (acquired, feed_paused) = match session.active.try_lock() {
                    Ok(guard) => {
                        drop(guard);
                        // Now take a real blocking lock to prove no deadlock occurs.
                        let active = session.active.lock().unwrap();
                        let feed_paused =
                            active.as_ref().map(|a| a.feed.is_paused()).unwrap_or(false);
                        drop(active);
                        (true, feed_paused)
                    }
                    Err(std::sync::TryLockError::WouldBlock) => (false, false),
                    Err(std::sync::TryLockError::Poisoned(err)) => {
                        drop(err.into_inner());
                        (true, false)
                    }
                };
                self.events
                    .lock()
                    .unwrap()
                    .push((paused, acquired, feed_paused));
            }

            fn write_failed(&self) -> bool {
                false
            }

            fn stop(&self) {}
        }

        let events = Arc::new(Mutex::new(Vec::new()));
        let stub = Arc::new(ReentrantMicStub {
            session: Mutex::new(None),
            events: Arc::clone(&events),
        });
        let session = Arc::new(
            MeetingSession::for_test(
                dir.path().to_path_buf(),
                PARAKEET,
                vec![PARAKEET.to_string()],
                Arc::new(|_| Ok("ok".into())),
                Arc::new(move |model| pin_tm.pin_meeting_model(model)),
                Arc::new(move || clear_tm.clear_meeting_pin()),
            )
            .with_test_mic(Arc::clone(&stub) as Arc<dyn SessionMic>),
        );
        *stub.session.lock().unwrap() = Some(Arc::clone(&session));

        let id = session.start_for_test(true).unwrap();

        let (done_tx, done_rx) = mpsc::channel();
        let worker_session = Arc::clone(&session);
        let handle = std::thread::spawn(move || {
            worker_session.pause_id(id);
            worker_session.resume_id(id);
            let _ = done_tx.send(());
        });

        done_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .expect("pause_id/resume_id deadlocked when set_user_paused took active lock");
        handle.join().unwrap();

        let recorded = events.lock().unwrap().clone();
        assert_eq!(
            recorded.len(),
            2,
            "expected pause then resume calls: {recorded:?}"
        );
        assert!(
            recorded[0].1,
            "pause_id called set_user_paused(true) while holding active lock (would deadlock)"
        );
        assert!(
            recorded[0].2,
            "pause_id must pause feed before calling mic.set_user_paused(true)"
        );
        assert!(
            recorded[1].1,
            "resume_id called set_user_paused(false) while holding active lock (would deadlock)"
        );
        assert!(
            recorded[1].2,
            "resume_id must call mic.set_user_paused(false) before unpausing feed"
        );
        let feed_paused_after_resume = session
            .active
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .feed
            .is_paused();
        assert!(
            !feed_paused_after_resume,
            "feed must be unpaused once resume_id returns"
        );

        session.end(MeetingEnd::Stopped);
    }

    #[test]
    fn pause_flushes_open_chunk_and_resume_keeps_wav_alignment_for_delete() {
        let _lock = test_lock();
        let dir = tempfile::tempdir().unwrap();
        let app = tauri::test::mock_builder()
            .plugin(tauri_plugin_store::Builder::default().build())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let tm = Arc::new(TranscriptionManager::new_for_test(app.handle().clone()));
        let pin_tm = Arc::clone(&tm);
        let clear_tm = Arc::clone(&tm);
        let call_n = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let call_n_cb = Arc::clone(&call_n);
        let session = MeetingSession::for_test(
            dir.path().to_path_buf(),
            PARAKEET,
            vec![PARAKEET.to_string()],
            Arc::new(move |_| {
                let n = call_n_cb.fetch_add(1, Ordering::SeqCst) + 1;
                Ok(format!("utterance {n}"))
            }),
            Arc::new(move |model| pin_tm.pin_meeting_model(model)),
            Arc::new(move || clear_tm.clear_meeting_pin()),
        );

        let id = session.start_for_test(true).unwrap();
        let speech = vec![0.5_f32; 8_000]; // 500 ms continuous speech, no trailing silence -> open chunk
        session.push_me(&speech);

        // Pause must flush the open chunk immediately rather than leaving it to stitch on resume.
        session.pause_id(id);
        std::thread::sleep(std::time::Duration::from_millis(120));

        // While paused, samples are dropped (not written to mic.wav); resume resets chunkers
        // without advancing past the WAV length.
        session.push_me(&speech);
        session.resume_id(id);
        session.push_me(&speech);
        session.end(MeetingEnd::Stopped);

        let store = MeetingsStore::open(dir.path()).unwrap();
        let segs = store.segments(id).unwrap();
        assert_eq!(
            segs.len(),
            2,
            "pause must flush open utterance so pre-pause and post-resume stay separate: {segs:?}"
        );
        assert_eq!(segs[0].text, "utterance 1");
        assert_eq!(segs[1].text, "utterance 2");

        let mic_wav = dir
            .path()
            .join("meetings")
            .join(id.to_string())
            .join("mic.wav");
        let before_delete = read_wav_samples(&mic_wav).unwrap();
        let mic_wav_ms = (before_delete.len() as i64 * 1000) / 16_000;
        assert_eq!(
            mic_wav_ms, 1_000,
            "mic.wav must contain only the two 500 ms active spans (paused samples dropped)"
        );
        for seg in &segs {
            assert!(
                seg.end_ms <= mic_wav_ms,
                "segment {}..{} ms must not exceed mic.wav length ({} ms)",
                seg.start_ms,
                seg.end_ms,
                mic_wav_ms
            );
        }
        assert!(
            segs[1].start_ms >= segs[0].end_ms,
            "post-resume segment must not overlap pre-pause segment: seg0={}..{}, seg1={}..{}",
            segs[0].start_ms,
            segs[0].end_ms,
            segs[1].start_ms,
            segs[1].end_ms
        );

        // Deleting the post-pause segment must wipe its real samples in mic.wav while keeping
        // the pre-pause utterance untouched.
        let outcome = crate::meeting_history_ops::delete_transcript_segments_by_ids(
            &store,
            id,
            &[segs[1].id],
        )
        .unwrap();
        assert_eq!(outcome.removed_segments, 1);
        assert!(outcome.wiped_audio_files >= 1);

        let after_delete = read_wav_samples(&mic_wav).unwrap();
        assert_eq!(after_delete.len(), before_delete.len());
        let pre_pause_peak = after_delete[..8_000]
            .iter()
            .fold(0.0_f32, |acc, s| acc.max(s.abs()));
        let post_pause_peak = after_delete[8_000..16_000]
            .iter()
            .fold(0.0_f32, |acc, s| acc.max(s.abs()));
        assert!(
            pre_pause_peak > 0.4,
            "pre-pause audio should stay intact after deleting post-pause segment, got peak={pre_pause_peak}"
        );
        assert!(
            post_pause_peak == 0.0,
            "post-pause audio span in mic.wav must be wiped to zero, got peak={post_pause_peak}"
        );
    }

    #[test]
    fn bleed_gate_keeps_raw_mic_wav_untouched_while_suppressing_echo_segments() {
        let _lock = test_lock();
        let dir = tempfile::tempdir().unwrap();
        let store = MeetingsStore::open(dir.path()).unwrap();
        let session = MeetingSession::for_test(
            dir.path().to_path_buf(),
            PARAKEET,
            vec![PARAKEET.to_string()],
            Arc::new(|_| Ok("remote speaker sentence".to_string())),
            Arc::new(|_| {}),
            Arc::new(|| {}),
        );
        let id = session.start_for_test(true).unwrap();

        // Synthesize 2 s of broadband speech on Others and a 35 ms / -12 dB echo on Me.
        let mut state: u64 = 0x1234_5678_9ABC_DEF0;
        let mut prev = 0.0_f32;
        let total = 32_000usize;
        let mut far = Vec::with_capacity(total);
        for _ in 0..total {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let white = ((state >> 33) as f32 / (u32::MAX as f32 / 2.0)) - 1.0;
            prev = 0.72 * prev + 0.28 * white;
            far.push((prev * 0.45).clamp(-0.98, 0.98));
        }
        let delay = 560usize; // 35 ms
        let gain = 0.2512_f32;
        let mut bleed = vec![0.0_f32; total];
        for i in delay..total {
            bleed[i] = far[i - delay] * gain;
        }
        let silence = vec![0.0_f32; 16_000];

        for (f, m) in far.chunks(480).zip(bleed.chunks(480)) {
            session.push_others(f);
            session.push_me(m);
        }
        for s in silence.chunks(480) {
            session.push_others(s);
            session.push_me(s);
        }
        session.end(MeetingEnd::Stopped);

        // 1. Raw mic.wav must still contain the un-gated bleed audio (never modified).
        let mic_wav = dir
            .path()
            .join("meetings")
            .join(id.to_string())
            .join("mic.wav");
        let saved_mic = read_wav_samples(&mic_wav).unwrap();
        let saved_peak = saved_mic[1_600..total]
            .iter()
            .fold(0.0_f32, |acc, s| acc.max(s.abs()));
        assert!(
            saved_peak > 0.03,
            "raw mic.wav must remain untouched by bleed gating, got peak={saved_peak}"
        );

        // 2. Stored transcript must have Others only and zero false Me echo segments.
        let segs = store.segments(id).unwrap();
        assert!(
            segs.iter().any(|s| s.channel == "others"),
            "expected Others segment in {segs:?}"
        );
        assert!(
            segs.iter().all(|s| s.channel != "me"),
            "pure bleed must produce zero Me segments, got {segs:?}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn tap_buf_arm_aligned_discards_pre_arm_pending_samples() {
        let dir = tempfile::tempdir().unwrap();
        let system = AppendWav::create(&dir.path().join("system.wav")).unwrap();
        let (tx, _rx) = mpsc::channel();
        let feed = Arc::new(Feed {
            system_wav: Mutex::new(system),
            me_wav: Mutex::new(None),
            me: Mutex::new(crate::managers::meeting_chunker::ChannelChunker::energy(
                CHANNEL_ME,
            )),
            others: Mutex::new(crate::managers::meeting_chunker::ChannelChunker::energy(
                CHANNEL_OTHERS,
            )),
            bleed_gate: Mutex::new(AudioBleedGate::new()),
            tx: Mutex::new(Some(tx)),
            write_failed: AtomicBool::new(false),
            heard: AtomicBool::new(false),
            pause_gate: RwLock::new(false),
            warnings: Mutex::new(Vec::new()),
            mic_name: Mutex::new(None),
        });
        let mut buf = TapBuf {
            pending: vec![0.4_f32; 4_800], // 300 ms buffered before mic armed
            feed: None,
        };
        let dropped = buf.arm_aligned(&feed);
        assert_eq!(dropped, 4_800);
        assert!(buf.pending.is_empty());
        assert!(buf.feed.is_some());
        // Nothing from pre-arm buffer should have been written to system.wav or marked heard.
        assert!(!feed.heard.load(Ordering::Relaxed));
    }
}

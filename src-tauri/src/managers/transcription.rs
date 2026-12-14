use crate::audio_toolkit::apply_custom_words;
use crate::managers::audio::AudioRecordingManager;
use crate::managers::model::{EngineType, ModelManager};
use crate::settings::{
    get_settings, AppSettings, ModelUnloadTimeout, OrtAcceleratorSetting,
    TranscribeAcceleratorSetting,
};
use anyhow::Result;
use log::{debug, error, info, warn};
use serde::{Deserialize, Serialize};
use specta::Type;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(feature = "meetings")]
use std::sync::TryLockError;
use std::sync::{mpsc, Arc, Condvar, Mutex, MutexGuard, OnceLock};
use std::thread;
use std::time::{Duration, Instant, SystemTime};
use tauri::{AppHandle, Emitter, Manager};
use tauri_specta::Event;
use transcribe_cpp::{
    Backend, Feature, Model, ModelOptions, RunExtension, RunOptions, Session, StreamOptions, Task,
    WhisperRunOptions,
};
use transcribe_rs::{
    onnx::{
        canary::CanaryModel,
        cohere::CohereModel,
        gigaam::GigaAMModel,
        moonshine::{MoonshineModel, MoonshineVariant, StreamingModel},
        parakeet::{ParakeetModel, ParakeetParams, TimestampGranularity},
        sense_voice::{SenseVoiceModel, SenseVoiceParams},
        Quantization,
    },
    SpeechModel, TranscribeOptions,
};

const STREAM_PERF_LOG_INTERVAL: Duration = Duration::from_secs(5);
const STREAM_FINALIZE_REPLY_TIMEOUT: Duration = Duration::from_secs(30);
#[cfg(feature = "meetings")]
pub(crate) const MEETING_STOP_WAIT: Duration = Duration::from_secs(60);
/// How long one round of a meeting chunk's lease wait lasts. Test builds use a
/// short bound so a test can outlast it.
#[cfg(all(feature = "meetings", not(test)))]
const MEETING_LEASE_WAIT: Duration = Duration::from_secs(30);
#[cfg(all(feature = "meetings", test))]
const MEETING_LEASE_WAIT: Duration = Duration::from_millis(100);

#[derive(Clone, Debug, Serialize)]
pub struct ModelStateEvent {
    pub event_type: String,
    pub model_id: Option<String>,
    pub model_name: Option<String>,
    pub error: Option<String>,
}

/// Live transcription snapshot emitted to the overlay during a streaming run.
/// `committed` is the append-only, flicker-free prefix; `tentative` is the
/// volatile suffix the model may still rewrite.
#[derive(Clone, Debug, Serialize, Deserialize, Type, tauri_specta::Event)]
pub struct StreamTextEvent {
    pub committed: String,
    pub tentative: String,
}

/// Phase of the streaming overlay card, emitted to drive its UI state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "lowercase")]
pub enum StreamPhase {
    /// Receiving audio / live text (or waiting for the stream to begin). Rust
    /// does not emit this today; the frontend starts in this phase and Rust only
    /// emits transitions away from it.
    Listening,
    /// Finalizing or post-processing — show a spinner.
    Working,
}

/// Semantic kind of "working" phase, used to localize the spinner label.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "lowercase")]
pub enum StreamWorkKind {
    Transcribing,
    Polishing,
}

/// Emitted to switch the streaming overlay to a working spinner.
#[derive(Clone, Debug, Serialize, Deserialize, Type, tauri_specta::Event)]
pub struct StreamPhaseEvent {
    pub phase: StreamPhase,
    /// Present only when `phase` is `Working`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<StreamWorkKind>,
}

/// Commands sent to the streaming worker thread. Audio frames and the finalize
/// request travel the same channel so FIFO ordering guarantees every fed frame
/// is processed before finalize runs.
enum StreamCmd {
    Feed(Vec<f32>),
    /// Flush the stream and reply with the final text, or `None` if no stream
    /// was ever active (caller should fall back to batch transcription).
    Finalize(mpsc::Sender<Option<String>>),
    Cancel,
}

/// Routes real-time audio frames to the active streaming worker. Shared between
/// the [`TranscriptionManager`] (opens/closes the route) and the audio recorder's
/// per-frame callback (feeds frames). The recorder holds an `Arc<StreamRouter>`
/// directly, so a frame with no stream pending costs a single relaxed atomic
/// load — no Tauri state lookup, no mutex lock.
pub struct StreamRouter {
    /// Command channel to the active streaming worker, present from
    /// `start_stream` until `finalize_stream`/`cancel_stream`.
    tx: Mutex<Option<mpsc::Sender<StreamCmd>>>,
    /// True while a stream is pending or active (channel is open). The audio
    /// callback checks this first to avoid the mutex lock when no stream runs.
    open: Arc<AtomicBool>,
}

impl StreamRouter {
    fn new() -> Self {
        Self {
            tx: Mutex::new(None),
            open: Arc::new(AtomicBool::new(false)),
        }
    }

    #[cfg(all(test, feature = "meetings"))]
    pub(crate) fn new_for_test() -> Self {
        Self::new()
    }

    /// Open a fresh command channel for a new streaming session, returning the
    /// receiver the worker should drain. Caller must ensure no prior channel is
    /// still open.
    fn open(&self) -> mpsc::Receiver<StreamCmd> {
        let (tx, rx) = mpsc::channel::<StreamCmd>();
        *self.tx.lock().unwrap() = Some(tx);
        self.open.store(true, Ordering::Relaxed);
        rx
    }

    /// Take the sender out (closing the channel to new feeds). Returns the
    /// sender so the caller can send the final `Finalize`/`Cancel` command.
    fn take(&self) -> Option<mpsc::Sender<StreamCmd>> {
        self.open.store(false, Ordering::Relaxed);
        self.tx.lock().unwrap().take()
    }

    /// Drop the channel and mark closed without sending a final command (used
    /// when the worker exits without a finalize/cancel handshake).
    fn clear(&self) {
        self.open.store(false, Ordering::Relaxed);
        *self.tx.lock().unwrap() = None;
    }

    /// Forward a 16 kHz frame to the active streaming worker. Cheap no-op (a
    /// single relaxed atomic load) when no stream is pending.
    pub fn feed(&self, frame: &[f32]) {
        if !self.open.load(Ordering::Relaxed) {
            return;
        }
        if let Some(tx) = self.tx.lock().unwrap().as_ref() {
            let _ = tx.send(StreamCmd::Feed(frame.to_vec()));
        }
    }

    /// Whether a stream is pending or active.
    pub fn is_open(&self) -> bool {
        self.open.load(Ordering::Relaxed)
    }
}

enum LoadedEngine {
    /// Whisper-family models (whisper, breeze-asr, custom .bin/.gguf) via
    /// transcribe-cpp. Holds the live `Session`, which keeps its `Model` alive
    /// internally, so repeated dictation reuses the session without reloading.
    TranscribeCpp(Session),
    Parakeet(ParakeetModel),
    Moonshine(MoonshineModel),
    MoonshineStreaming(StreamingModel),
    SenseVoice(SenseVoiceModel),
    GigaAM(GigaAMModel),
    Canary(CanaryModel),
    Cohere(CohereModel),
    /// Test double. No weights. `transcribe_with_meeting_lock` checks it out
    /// and puts it back, so a chunk and a dictation take share one engine.
    #[cfg(all(test, feature = "meetings"))]
    Fake,
}

/// RAII guard that clears the `is_loading` flag and notifies waiters on drop.
/// Ensures the loading flag is always reset, even on early returns or panics.
pub struct LoadingGuard {
    is_loading: Arc<Mutex<bool>>,
    loading_condvar: Arc<Condvar>,
}

impl Drop for LoadingGuard {
    fn drop(&mut self) {
        // Recover from a poisoned mutex instead of panicking —
        // a panic inside Drop calls abort().
        let mut is_loading = match self.is_loading.lock() {
            Ok(g) => g,
            Err(e) => {
                warn!("Recovered poisoned is_loading mutex during LoadingGuard drop — a panic occurred earlier this session");
                e.into_inner()
            }
        };
        *is_loading = false;
        self.loading_condvar.notify_all();
    }
}

/// RAII guard that clears `meeting_load_pending` under the `is_loading` mutex
/// and wakes condvar waiters on any exit — normal return, early return, or panic.
/// Prevents `meeting_load_pending` from wedging `true` if the loader thread unwinds.
#[cfg(feature = "meetings")]
struct MeetingLoadPendingGuard {
    meeting_load_pending: Arc<AtomicBool>,
    is_loading: Arc<Mutex<bool>>,
    loading_condvar: Arc<Condvar>,
}

#[cfg(feature = "meetings")]
impl Drop for MeetingLoadPendingGuard {
    fn drop(&mut self) {
        // Recover from a poisoned mutex instead of panicking —
        // a panic inside Drop calls abort().
        let _is_loading = match self.is_loading.lock() {
            Ok(g) => g,
            Err(e) => {
                warn!("Recovered poisoned is_loading mutex during MeetingLoadPendingGuard drop — a panic occurred earlier this session");
                e.into_inner()
            }
        };
        self.meeting_load_pending.store(false, Ordering::Release);
        self.loading_condvar.notify_all();
    }
}

/// Whether the transcription engine can serve a batch transcription right now.
#[derive(Debug, PartialEq, Eq)]
enum EngineAvailability {
    /// The engine sits in the pool.
    Ready,
    /// A stream worker holds the engine and has not returned it yet.
    LeasedToStream,
    /// No engine anywhere: the model is not loaded.
    NotLoaded,
}

/// Returned while a live stream still holds the engine.
#[derive(Debug)]
pub(crate) struct EngineLeased;

impl std::fmt::Display for EngineLeased {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "The transcription engine is still busy finishing the previous live \
             transcription. Please try again in a moment."
        )
    }
}

impl std::error::Error for EngineLeased {}

/// Returned when a queued dictation take was cancelled while waiting on the
/// meeting lock or stream lease.
#[cfg(feature = "meetings")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TranscriptionCancelled;

#[cfg(feature = "meetings")]
impl std::fmt::Display for TranscriptionCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("cancelled while waiting for a meeting chunk")
    }
}

#[cfg(feature = "meetings")]
impl std::error::Error for TranscriptionCancelled {}

fn engine_availability(in_pool: bool, leased_to_stream: bool) -> EngineAvailability {
    if in_pool {
        EngineAvailability::Ready
    } else if leased_to_stream {
        EngineAvailability::LeasedToStream
    } else {
        EngineAvailability::NotLoaded
    }
}

/// Polls `cond` every `interval` until it holds or `timeout` elapses.
fn poll_until(timeout: Duration, interval: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + timeout;
    loop {
        if cond() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(interval);
    }
}

/// RAII guard that clears the streaming worker/lease flags on any worker exit -
/// normal return, early return, or a panic in an engine call that unwinds the
/// detached worker thread. Tokens prevent an older worker from clearing a newer
/// worker's state if a start/finalize race ever slips through.
struct StreamWorkerGuard {
    worker_id: u64,
    active_stream_worker: Arc<AtomicU64>,
    active_engine_lease: Arc<AtomicU64>,
    stream_active: Arc<AtomicBool>,
}

impl Drop for StreamWorkerGuard {
    fn drop(&mut self) {
        if self.active_stream_worker.load(Ordering::Acquire) == self.worker_id {
            self.stream_active.store(false, Ordering::Release);
        }
        let _ = self.active_engine_lease.compare_exchange(
            self.worker_id,
            0,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
        let _ = self.active_stream_worker.compare_exchange(
            self.worker_id,
            0,
            Ordering::AcqRel,
            Ordering::Acquire,
        );
    }
}

pub struct TranscriptionManager<R: tauri::Runtime = tauri::Wry> {
    engine: Arc<Mutex<Option<LoadedEngine>>>,
    model_manager: Arc<ModelManager>,
    app_handle: AppHandle<R>,
    current_model_id: Arc<Mutex<Option<String>>>,
    last_activity: Arc<AtomicU64>,
    shutdown_signal: Arc<AtomicBool>,
    watcher_handle: Arc<Mutex<Option<thread::JoinHandle<()>>>>,
    is_loading: Arc<Mutex<bool>>,
    loading_condvar: Arc<Condvar>,
    reload_model_on_next_use: Arc<AtomicBool>,
    /// Routes real-time audio frames to the active streaming worker; see
    /// [`StreamRouter`]. Shared with the audio recorder so per-frame feeds skip
    /// Tauri state and the manager lock.
    router: Arc<StreamRouter>,
    /// True only while a transcribe-cpp `Stream` is actually in flight (set by
    /// the worker once `stream()` succeeds). Used for overlay/UI decisions.
    stream_active: Arc<AtomicBool>,
    /// Streaming uses four independent flags: router open = frames should route,
    /// worker active = no second worker may start, engine lease = engine is out
    /// of the mutex, stream active = UI should show a live session.
    ///
    /// Monotonic id source for stream workers; zero means "no worker".
    next_stream_worker_id: Arc<AtomicU64>,
    /// Nonzero while a stream worker exists, even if it has not leased the engine
    /// yet. This prevents a second worker from starting after finalize/cancel
    /// closes the router but before the first worker has fully exited.
    active_stream_worker: Arc<AtomicU64>,
    /// Nonzero while the streaming worker has taken the engine out of `engine`.
    /// `is_model_loaded()` consults this so the model still reports "loaded"
    /// while the worker holds it.
    active_engine_lease: Arc<AtomicU64>,
    /// Held around wait-then-transcribe. Meeting chunks and a dictation take
    /// queue here instead of both calling `transcribe()` while the engine is out.
    #[cfg(feature = "meetings")]
    meeting_lock: Arc<Mutex<()>>,
    #[cfg(feature = "meetings")]
    meeting_stop_deadline: Arc<Mutex<Option<Instant>>>,
    /// Speech model pinned for the meeting. `None` when no meeting is pinned.
    #[cfg(feature = "meetings")]
    meeting_pin: Arc<Mutex<Option<String>>>,
    /// True while a meeting cold-start/swap load is queued or running.
    /// Every write happens while holding the `is_loading` mutex so condvar
    /// waiters observe transitions without lost wakeups.
    #[cfg(feature = "meetings")]
    meeting_load_pending: Arc<AtomicBool>,
    /// Optional per-meeting language override (`None` inherits `settings.meeting_language`).
    #[cfg(feature = "meetings")]
    meeting_language_override: Arc<Mutex<Option<String>>>,
    /// Test-only: runs after the lease check and before dispatch, so a test can
    /// simulate a live stream taking the engine lease back in that window.
    #[cfg(all(test, feature = "meetings"))]
    after_lease_check_hook: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>,
    /// Test-only: records model ids requested by `start_meeting_model_load`.
    #[cfg(all(test, feature = "meetings"))]
    test_meeting_load_calls: Arc<Mutex<Vec<String>>>,
    /// Test-only: records model ids requested by `initiate_model_load`.
    #[cfg(all(test, feature = "meetings"))]
    test_dictation_load_calls: Arc<Mutex<Vec<String>>>,
    /// Test-only: records formatted info/warn lines emitted by `start_meeting_model_load`.
    #[cfg(all(test, feature = "meetings"))]
    test_meeting_load_logs: Arc<Mutex<Vec<String>>>,
    /// Test-only: optional synchronization hook invoked inside the meeting loader
    /// thread right before `load_model` runs.
    #[cfg(all(test, feature = "meetings"))]
    test_meeting_load_enter_hook: Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>,
    /// When set, idle unload and `maybe_unload_immediately` use this instead of
    /// the settings store. Tests have no store.
    #[cfg(all(test, feature = "meetings"))]
    test_unload_timeout: Arc<Mutex<Option<ModelUnloadTimeout>>>,
    #[cfg(all(test, feature = "meetings"))]
    fake_seq: Arc<AtomicU64>,
    #[cfg(all(test, feature = "meetings"))]
    fake_raw_text: Arc<Mutex<Option<String>>>,
    /// Test-only: the next fake transcription fails after a stream takes the
    /// lease, simulating a real engine failure under a live stream.
    #[cfg(all(test, feature = "meetings"))]
    fake_fails_under_lease: Arc<AtomicBool>,
}

#[cfg(all(test, feature = "meetings"))]
pub(crate) static DICTATION_LOAD_KICKOFFS: AtomicU64 = AtomicU64::new(0);

impl<R: tauri::Runtime> Clone for TranscriptionManager<R> {
    fn clone(&self) -> Self {
        Self {
            engine: Arc::clone(&self.engine),
            model_manager: Arc::clone(&self.model_manager),
            app_handle: self.app_handle.clone(),
            current_model_id: Arc::clone(&self.current_model_id),
            last_activity: Arc::clone(&self.last_activity),
            shutdown_signal: Arc::clone(&self.shutdown_signal),
            watcher_handle: Arc::clone(&self.watcher_handle),
            is_loading: Arc::clone(&self.is_loading),
            loading_condvar: Arc::clone(&self.loading_condvar),
            reload_model_on_next_use: Arc::clone(&self.reload_model_on_next_use),
            router: Arc::clone(&self.router),
            stream_active: Arc::clone(&self.stream_active),
            next_stream_worker_id: Arc::clone(&self.next_stream_worker_id),
            active_stream_worker: Arc::clone(&self.active_stream_worker),
            active_engine_lease: Arc::clone(&self.active_engine_lease),
            #[cfg(feature = "meetings")]
            meeting_lock: Arc::clone(&self.meeting_lock),
            #[cfg(feature = "meetings")]
            meeting_stop_deadline: Arc::clone(&self.meeting_stop_deadline),
            #[cfg(feature = "meetings")]
            meeting_pin: Arc::clone(&self.meeting_pin),
            #[cfg(feature = "meetings")]
            meeting_load_pending: Arc::clone(&self.meeting_load_pending),
            #[cfg(feature = "meetings")]
            meeting_language_override: Arc::clone(&self.meeting_language_override),
            #[cfg(all(test, feature = "meetings"))]
            after_lease_check_hook: Arc::clone(&self.after_lease_check_hook),
            #[cfg(all(test, feature = "meetings"))]
            test_meeting_load_calls: Arc::clone(&self.test_meeting_load_calls),
            #[cfg(all(test, feature = "meetings"))]
            test_dictation_load_calls: Arc::clone(&self.test_dictation_load_calls),
            #[cfg(all(test, feature = "meetings"))]
            test_meeting_load_logs: Arc::clone(&self.test_meeting_load_logs),
            #[cfg(all(test, feature = "meetings"))]
            test_meeting_load_enter_hook: Arc::clone(&self.test_meeting_load_enter_hook),
            #[cfg(all(test, feature = "meetings"))]
            test_unload_timeout: Arc::clone(&self.test_unload_timeout),
            #[cfg(all(test, feature = "meetings"))]
            fake_seq: Arc::clone(&self.fake_seq),
            #[cfg(all(test, feature = "meetings"))]
            fake_raw_text: Arc::clone(&self.fake_raw_text),
            #[cfg(all(test, feature = "meetings"))]
            fake_fails_under_lease: Arc::clone(&self.fake_fails_under_lease),
        }
    }
}

impl<R: tauri::Runtime> TranscriptionManager<R> {
    pub fn new(app_handle: &AppHandle<R>, model_manager: Arc<ModelManager>) -> Result<Self> {
        let manager = Self {
            engine: Arc::new(Mutex::new(None)),
            model_manager,
            app_handle: app_handle.clone(),
            current_model_id: Arc::new(Mutex::new(None)),
            last_activity: Arc::new(AtomicU64::new(Self::now_ms())),
            shutdown_signal: Arc::new(AtomicBool::new(false)),
            watcher_handle: Arc::new(Mutex::new(None)),
            is_loading: Arc::new(Mutex::new(false)),
            loading_condvar: Arc::new(Condvar::new()),
            reload_model_on_next_use: Arc::new(AtomicBool::new(false)),
            router: Arc::new(StreamRouter::new()),
            stream_active: Arc::new(AtomicBool::new(false)),
            next_stream_worker_id: Arc::new(AtomicU64::new(1)),
            active_stream_worker: Arc::new(AtomicU64::new(0)),
            active_engine_lease: Arc::new(AtomicU64::new(0)),
            #[cfg(feature = "meetings")]
            meeting_lock: Arc::new(Mutex::new(())),
            #[cfg(feature = "meetings")]
            meeting_stop_deadline: Arc::new(Mutex::new(None)),
            #[cfg(feature = "meetings")]
            meeting_pin: Arc::new(Mutex::new(None)),
            #[cfg(feature = "meetings")]
            meeting_load_pending: Arc::new(AtomicBool::new(false)),
            #[cfg(feature = "meetings")]
            meeting_language_override: Arc::new(Mutex::new(None)),
            #[cfg(all(test, feature = "meetings"))]
            after_lease_check_hook: Arc::new(Mutex::new(None)),
            #[cfg(all(test, feature = "meetings"))]
            test_meeting_load_calls: Arc::new(Mutex::new(Vec::new())),
            #[cfg(all(test, feature = "meetings"))]
            test_dictation_load_calls: Arc::new(Mutex::new(Vec::new())),
            #[cfg(all(test, feature = "meetings"))]
            test_meeting_load_logs: Arc::new(Mutex::new(Vec::new())),
            #[cfg(all(test, feature = "meetings"))]
            test_meeting_load_enter_hook: Arc::new(Mutex::new(None)),
            #[cfg(all(test, feature = "meetings"))]
            test_unload_timeout: Arc::new(Mutex::new(None)),
            #[cfg(all(test, feature = "meetings"))]
            fake_seq: Arc::new(AtomicU64::new(0)),
            #[cfg(all(test, feature = "meetings"))]
            fake_raw_text: Arc::new(Mutex::new(None)),
            #[cfg(all(test, feature = "meetings"))]
            fake_fails_under_lease: Arc::new(AtomicBool::new(false)),
        };

        // Start the idle watcher
        {
            let manager_cloned = manager.clone();
            let shutdown_signal = manager.shutdown_signal.clone();
            let handle = thread::spawn(move || {
                debug!("Idle watcher thread started");
                while !shutdown_signal.load(Ordering::Relaxed) {
                    thread::sleep(Duration::from_secs(10)); // Check every 10 seconds

                    // Check shutdown signal again after sleep
                    if shutdown_signal.load(Ordering::Relaxed) {
                        break;
                    }

                    manager_cloned.poll_idle_unload();
                }
                debug!("Idle watcher thread shutting down gracefully");
            });
            *manager.watcher_handle.lock().unwrap() = Some(handle);
        }

        Ok(manager)
    }

    /// Manager for meeting tests. No idle-watcher thread and no model files.
    #[cfg(all(test, feature = "meetings"))]
    pub(crate) fn new_for_test(app_handle: AppHandle<R>) -> Self {
        Self::new_for_test_with_models(app_handle, Arc::new(ModelManager::for_test()))
    }

    /// Manager for meeting cold-start tests backed by a caller-supplied `ModelManager`
    /// (for example `ModelManager::for_test_in_dir` seeded from the shared HF cache).
    #[cfg(all(test, feature = "meetings"))]
    pub(crate) fn new_for_test_with_models(
        app_handle: AppHandle<R>,
        model_manager: Arc<ModelManager>,
    ) -> Self {
        Self {
            engine: Arc::new(Mutex::new(None)),
            model_manager,
            app_handle,
            current_model_id: Arc::new(Mutex::new(None)),
            last_activity: Arc::new(AtomicU64::new(Self::now_ms())),
            shutdown_signal: Arc::new(AtomicBool::new(false)),
            watcher_handle: Arc::new(Mutex::new(None)),
            is_loading: Arc::new(Mutex::new(false)),
            loading_condvar: Arc::new(Condvar::new()),
            reload_model_on_next_use: Arc::new(AtomicBool::new(false)),
            router: Arc::new(StreamRouter::new()),
            stream_active: Arc::new(AtomicBool::new(false)),
            next_stream_worker_id: Arc::new(AtomicU64::new(1)),
            active_stream_worker: Arc::new(AtomicU64::new(0)),
            active_engine_lease: Arc::new(AtomicU64::new(0)),
            meeting_lock: Arc::new(Mutex::new(())),
            meeting_stop_deadline: Arc::new(Mutex::new(None)),
            meeting_pin: Arc::new(Mutex::new(None)),
            meeting_load_pending: Arc::new(AtomicBool::new(false)),
            meeting_language_override: Arc::new(Mutex::new(None)),
            after_lease_check_hook: Arc::new(Mutex::new(None)),
            test_meeting_load_calls: Arc::new(Mutex::new(Vec::new())),
            test_dictation_load_calls: Arc::new(Mutex::new(Vec::new())),
            test_meeting_load_logs: Arc::new(Mutex::new(Vec::new())),
            test_meeting_load_enter_hook: Arc::new(Mutex::new(None)),
            test_unload_timeout: Arc::new(Mutex::new(None)),
            fake_seq: Arc::new(AtomicU64::new(0)),
            fake_raw_text: Arc::new(Mutex::new(None)),
            fake_fails_under_lease: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Lock the engine mutex, recovering from poison if a previous transcription panicked.
    fn lock_engine(&self) -> MutexGuard<'_, Option<LoadedEngine>> {
        self.engine.lock().unwrap_or_else(|poisoned| {
            warn!("Engine mutex was poisoned by a previous panic, recovering");
            poisoned.into_inner()
        })
    }

    fn availability(&self) -> EngineAvailability {
        engine_availability(
            self.lock_engine().is_some(),
            self.active_engine_lease.load(Ordering::Acquire) != 0,
        )
    }

    /// True when the engine is back in the pool, so a batch transcription can
    /// run. False while a stream worker still holds it (e.g. after a finalize
    /// timeout) or when no model is loaded.
    pub fn is_engine_available(&self) -> bool {
        self.availability() == EngineAvailability::Ready
    }

    /// Waits up to `timeout` for the engine to be back in the pool, e.g. for a
    /// stream worker that overran its finalize timeout to finish and return it.
    pub fn wait_for_engine(&self, timeout: Duration) -> bool {
        poll_until(timeout, Duration::from_millis(100), || {
            self.is_engine_available()
        })
    }

    #[cfg(feature = "meetings")]
    pub(crate) fn meeting_model_pinned(&self) -> bool {
        self.pinned_meeting_model().is_some()
    }

    /// Returns the currently pinned meeting model id, if a meeting holds a pin (`MC5-N1`).
    #[cfg(feature = "meetings")]
    pub(crate) fn pinned_meeting_model(&self) -> Option<String> {
        self.meeting_pin
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
    }

    /// Pin `model_id` for the meeting. Does not write `settings.selected_model`.
    #[cfg(feature = "meetings")]
    pub fn pin_meeting_model(&self, model_id: &str) {
        *self
            .meeting_stop_deadline
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        *self
            .meeting_pin
            .lock()
            .unwrap_or_else(|err| err.into_inner()) = Some(model_id.to_string());
        crate::managers::meetings::set_meeting_active(true);
    }

    /// Set or clear an explicit language override for the active meeting.
    #[cfg(feature = "meetings")]
    #[allow(dead_code)]
    pub fn set_meeting_language_override(&self, language: Option<&str>) {
        *self
            .meeting_language_override
            .lock()
            .unwrap_or_else(|err| err.into_inner()) =
            language.map(crate::meeting_language::normalize_meeting_language);
    }

    #[cfg(feature = "meetings")]
    pub fn resolved_meeting_language(&self) -> String {
        if let Some(override_lang) = self
            .meeting_language_override
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
        {
            return override_lang;
        }
        let settings = get_settings(&self.app_handle);
        crate::meeting_language::normalize_meeting_language(&settings.meeting_language)
    }

    #[cfg(feature = "meetings")]
    pub fn clear_meeting_pin(&self) {
        *self
            .meeting_stop_deadline
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        let old_pin = self
            .meeting_pin
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .take();
        *self
            .meeting_language_override
            .lock()
            .unwrap_or_else(|err| err.into_inner()) = None;
        crate::managers::meetings::set_meeting_active(false);

        // M-c5 (C1, MC5-N3): after any meeting, arm reload-on-next-use whenever the
        // loaded engine (or an in-flight meeting load) differs from the persisted
        // dictation model. Locks above are already dropped so there is no lock inversion.
        let selected = get_settings(&self.app_handle).selected_model;
        if !selected.is_empty() {
            let current = self.get_current_model();
            let loaded_differs =
                self.is_model_loaded() && current.as_deref() != Some(selected.as_str());
            let loading_differs = {
                let is_loading = *self.is_loading.lock().unwrap_or_else(|e| e.into_inner());
                is_loading && old_pin.as_deref() != Some(selected.as_str())
            };
            if loaded_differs || loading_differs {
                self.reload_model_on_next_use();
            }
        }
    }

    /// How often a cancel-aware dictation take polls the meeting lock.
    #[cfg(feature = "meetings")]
    const MEETING_LOCK_POLL: Duration = Duration::from_millis(10);

    /// Typed cancellation error returned when a queued dictation take gives up.
    #[cfg(feature = "meetings")]
    fn meeting_wait_cancelled() -> anyhow::Error {
        TranscriptionCancelled.into()
    }

    #[cfg(feature = "meetings")]
    pub(crate) fn begin_meeting_stop(&self, wait: Duration) {
        // Publish under the same mutex as the load condvar to wake chunks
        // that entered its unbounded wait before Stop.
        let deadline = Instant::now() + wait;
        let _loading = self.is_loading.lock().unwrap_or_else(|e| e.into_inner());
        self.meeting_stop_deadline
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get_or_insert(deadline);
        self.loading_condvar.notify_all();
    }

    #[cfg(feature = "meetings")]
    fn meeting_stop_remaining(&self) -> Option<Duration> {
        self.meeting_stop_deadline
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map(|deadline| deadline.saturating_duration_since(Instant::now()))
    }

    #[cfg(feature = "meetings")]
    fn meeting_stop_expired(&self) -> bool {
        self.meeting_stop_remaining()
            .is_some_and(|wait| wait.is_zero())
    }

    #[cfg(feature = "meetings")]
    fn meeting_stop_timeout() -> anyhow::Error {
        anyhow::anyhow!("meeting stop deadline reached while waiting for transcription")
    }

    /// The shared body of both locked entry points. The caller hands over the
    /// held meeting lock; this waits for a stream lease, then transcribes.
    #[cfg(feature = "meetings")]
    fn transcribe_holding_meeting_lock(
        &self,
        guard: MutexGuard<'_, ()>,
        audio: Vec<f32>,
        is_meeting_chunk: bool,
        cancelled: Option<&dyn Fn() -> bool>,
    ) -> Result<String> {
        self.transcribe_holding_meeting_lock_timed(guard, audio, is_meeting_chunk, cancelled)
            .map(|t| t.text)
    }

    #[cfg(feature = "meetings")]
    fn transcribe_holding_meeting_lock_timed(
        &self,
        _guard: MutexGuard<'_, ()>,
        audio: Vec<f32>,
        is_meeting_chunk: bool,
        cancelled: Option<&dyn Fn() -> bool>,
    ) -> Result<TimedTranscription> {
        if self.availability() == EngineAvailability::LeasedToStream {
            match cancelled {
                Some(cancelled) => {
                    // ponytail: ceiling = 100 ms poll on cancel-aware path; upgrade path = condvar/notify wake paired with cancelled flag.
                    let ready = poll_until(MEETING_LEASE_WAIT, Duration::from_millis(100), || {
                        self.is_engine_available() || cancelled()
                    });
                    if cancelled() {
                        return Err(Self::meeting_wait_cancelled());
                    }
                    if !ready {
                        return Err(EngineLeased.into());
                    }
                }
                None if is_meeting_chunk => {
                    let ready = poll_until(MEETING_LEASE_WAIT, Self::MEETING_LOCK_POLL, || {
                        self.is_engine_available() || self.meeting_stop_expired()
                    });
                    if self.meeting_stop_expired() {
                        return Err(Self::meeting_stop_timeout());
                    }
                    if !ready {
                        return Err(EngineLeased.into());
                    }
                }
                None => {
                    if !self.wait_for_engine(MEETING_LEASE_WAIT) {
                        return Err(EngineLeased.into());
                    }
                }
            }
        }
        #[cfg(all(test, feature = "meetings"))]
        {
            let hook = {
                let mut slot = self
                    .after_lease_check_hook
                    .lock()
                    .unwrap_or_else(|err| err.into_inner());
                slot.take()
            };
            if let Some(hook) = hook {
                hook();
            }
        }
        // ponytail: the engine run itself can't be interrupted; a take cancelled
        // mid-run is discarded by its caller.
        // Dispatch only after the wait: the lease hands the engine back, so the
        // engine that runs this chunk is the one observed now, not before.
        #[cfg(test)]
        if self.engine_is_fake() {
            return self.transcribe_fake_timed(audio, is_meeting_chunk);
        }
        self.transcribe_for_caller_timed(audio, is_meeting_chunk)
    }

    /// Meeting chunks and dictation both enter here. The meeting path does not
    /// call [`transcribe`](Self::transcribe) without this lock.
    ///
    /// If a live stream holds the engine, this waits one `MEETING_LEASE_WAIT`
    /// and then errors. Meeting chunks retry it in
    /// [`transcribe_meeting_chunk`](Self::transcribe_meeting_chunk) while a
    /// stream holds the lease.
    #[cfg(feature = "meetings")]
    pub fn transcribe_with_meeting_lock(&self, audio: Vec<f32>) -> Result<String> {
        let guard = self
            .meeting_lock
            .lock()
            .unwrap_or_else(|err| err.into_inner());
        self.transcribe_holding_meeting_lock(guard, audio, false, None)
    }

    /// A dictation take queued behind a meeting chunk. Same body as
    /// [`transcribe_with_meeting_lock`](Self::transcribe_with_meeting_lock),
    /// but a take the user cancelled, before it starts or while it waits, gives
    /// up at once instead of parking a worker for the whole chunk. An
    /// uncancelled take waits with no deadline, exactly like the blocking
    /// acquire, so waiting never fails it.
    #[cfg(feature = "meetings")]
    pub fn transcribe_with_meeting_lock_unless(
        &self,
        audio: Vec<f32>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<String> {
        self.transcribe_with_meeting_lock_unless_timed(audio, cancelled)
            .map(|t| t.text)
    }

    #[cfg(feature = "meetings")]
    pub(crate) fn transcribe_with_meeting_lock_unless_timed(
        &self,
        audio: Vec<f32>,
        cancelled: &dyn Fn() -> bool,
    ) -> Result<TimedTranscription> {
        let guard = loop {
            match self.meeting_lock.try_lock() {
                Ok(guard) => break guard,
                Err(TryLockError::Poisoned(err)) => break err.into_inner(),
                Err(TryLockError::WouldBlock) => {
                    if cancelled() {
                        return Err(Self::meeting_wait_cancelled());
                    }
                    thread::sleep(Self::MEETING_LOCK_POLL);
                }
            }
        };
        if cancelled() {
            return Err(Self::meeting_wait_cancelled());
        }
        self.transcribe_holding_meeting_lock_timed(guard, audio, false, Some(cancelled))
    }

    /// A meeting chunk. Never calls `transcribe()` without the meeting lock.
    ///
    /// A live stream can hold the engine when a chunk closes, and can take it
    /// again between attempts. The chunk retries only while the engine reports
    /// itself leased. While recording it keeps retrying as before; after Stop,
    /// both the retry and any load wait share the meeting's stop deadline.
    #[cfg(feature = "meetings")]
    pub fn transcribe_meeting_chunk(&self, audio: Vec<f32>) -> Result<String> {
        loop {
            let guard = loop {
                if self.meeting_stop_expired() {
                    return Err(Self::meeting_stop_timeout());
                }
                match self.meeting_lock.try_lock() {
                    Ok(guard) => break guard,
                    Err(TryLockError::Poisoned(err)) => break err.into_inner(),
                    Err(TryLockError::WouldBlock) => thread::sleep(Self::MEETING_LOCK_POLL),
                }
            };
            match self.transcribe_holding_meeting_lock(guard, audio.clone(), true, None) {
                Err(err) if err.is::<EngineLeased>() => {
                    if !crate::managers::meetings::meeting_is_active() {
                        return Err(err.context(
                            "The meeting ended while a meeting chunk was waiting for the \
                             transcription engine.",
                        ));
                    }
                    warn!(
                        "Meeting chunk is still waiting for the transcription engine; \
                         waiting another {} ms: {}",
                        MEETING_LEASE_WAIT.as_millis(),
                        err
                    );
                }
                result => return result,
            }
        }
    }

    #[cfg(all(test, feature = "meetings"))]
    pub(crate) fn install_fake_engine(&self, model_id: &str) {
        *self.lock_engine() = Some(LoadedEngine::Fake);
        *self
            .current_model_id
            .lock()
            .unwrap_or_else(|err| err.into_inner()) = Some(model_id.to_string());
    }

    /// Test hook: run `hook` after the lease check and before the engine is
    /// dispatched. A live stream taking the lease in that window would make
    /// the chunk observe `LeasedToStream` again with no wait left.
    #[cfg(all(test, feature = "meetings"))]
    pub(crate) fn set_after_lease_check_hook_for_test(&self, hook: Box<dyn FnOnce() + Send>) {
        *self
            .after_lease_check_hook
            .lock()
            .unwrap_or_else(|err| err.into_inner()) = Some(hook);
    }

    /// Test hook: the next fake transcription fails while a stream holds the
    /// lease, so a chunk sees an engine error under a lease.
    #[cfg(all(test, feature = "meetings"))]
    pub(crate) fn fail_next_fake_call_under_lease_for_test(&self) {
        self.fake_fails_under_lease.store(true, Ordering::SeqCst);
    }

    /// Test hook: simulate a live stream worker holding the engine, so a
    /// meeting chunk observes `LeasedToStream` instead of the pool.
    #[cfg(all(test, feature = "meetings"))]
    pub(crate) fn lease_engine_for_test(&self, model_id: &str) {
        self.install_fake_engine(model_id);
        self.active_engine_lease.store(1, Ordering::Release);
        let _ = self.lock_engine().take();
    }

    /// Test hook: end the simulated lease and hand the engine back to the pool.
    #[cfg(all(test, feature = "meetings"))]
    pub(crate) fn release_engine_lease_for_test(&self, model_id: &str) {
        self.install_fake_engine(model_id);
        self.active_engine_lease.store(0, Ordering::Release);
    }

    /// Live meeting test hook: install a real engine from a model file the
    /// caller found on disk, through the normal load path. No model download.
    #[cfg(all(test, feature = "meetings"))]
    pub(crate) fn install_engine_from_path_for_test(
        &self,
        model_id: &str,
        path: &std::path::Path,
    ) -> Result<()> {
        let engine_type = crate::catalog::find_model(model_id)
            .map(|desc| desc.engine_type.clone())
            .ok_or_else(|| anyhow::anyhow!("Model {} is not in the catalog", model_id))?;
        self.install_engine_with_type_for_test(model_id, engine_type, path)
    }

    /// Same, for a model the catalog does not know (ONNX directory models such
    /// as `parakeet-tdt-0.6b-v3`), where the caller names the engine itself.
    #[cfg(all(test, feature = "meetings"))]
    pub(crate) fn install_engine_with_type_for_test(
        &self,
        model_id: &str,
        engine_type: EngineType,
        path: &std::path::Path,
    ) -> Result<()> {
        self.load_model_from_path(
            model_id,
            model_id,
            engine_type,
            path,
            None,
            std::time::Instant::now(),
        )
    }

    #[cfg(all(test, feature = "meetings"))]
    pub(crate) fn set_test_unload_timeout(&self, timeout: Option<ModelUnloadTimeout>) {
        *self
            .test_unload_timeout
            .lock()
            .unwrap_or_else(|err| err.into_inner()) = timeout;
    }

    #[cfg(all(test, feature = "meetings"))]
    pub(crate) fn set_last_activity_for_test(&self, ms: u64) {
        self.last_activity.store(ms, Ordering::Relaxed);
    }

    #[cfg(all(test, feature = "meetings"))]
    fn engine_is_fake(&self) -> bool {
        matches!(self.lock_engine().as_ref(), Some(LoadedEngine::Fake))
    }

    #[cfg(all(test, feature = "meetings"))]
    pub(crate) fn set_fake_raw_text_for_test(&self, text: Option<&str>) {
        *self
            .fake_raw_text
            .lock()
            .unwrap_or_else(|err| err.into_inner()) = text.map(String::from);
    }

    #[cfg(all(test, feature = "meetings"))]
    fn transcribe_fake_timed(
        &self,
        audio: Vec<f32>,
        is_meeting_chunk: bool,
    ) -> Result<TimedTranscription> {
        let speech_start = Instant::now();
        if self.fake_fails_under_lease.swap(false, Ordering::SeqCst) {
            self.active_engine_lease.store(1, Ordering::Release);
            let _ = self.lock_engine().take();
            return Err(anyhow::anyhow!("fake engine failure"));
        }
        match self.availability() {
            EngineAvailability::Ready => {}
            EngineAvailability::LeasedToStream => {
                return Err(EngineLeased.into());
            }
            EngineAvailability::NotLoaded => {
                return Err(anyhow::anyhow!("Model is not loaded for transcription."));
            }
        }
        let engine = self
            .lock_engine()
            .take()
            .ok_or_else(|| anyhow::anyhow!("Model is not loaded for transcription."))?;
        // Hold the engine out long enough that a second caller, without the
        // meeting lock, observes it gone.
        thread::sleep(Duration::from_millis(40));
        *self.lock_engine() = Some(engine);
        let speech_ms = u64::try_from(speech_start.elapsed().as_millis()).unwrap_or(u64::MAX);
        let n = self.fake_seq.fetch_add(1, Ordering::SeqCst);
        let _ = audio;
        if let Some(raw) = self
            .fake_raw_text
            .lock()
            .unwrap_or_else(|err| err.into_inner())
            .clone()
        {
            let settings = get_settings(&self.app_handle);
            let rules_start = Instant::now();
            let text = if is_meeting_chunk {
                apply_words_unless_prompted(
                    raw.clone(),
                    active_words(&settings, true),
                    settings.word_correction_threshold,
                    false,
                )
            } else {
                post_process_transcription_text(raw.clone(), &settings, false)
            };
            let rules_ms = u64::try_from(rules_start.elapsed().as_millis()).unwrap_or(u64::MAX);
            return Ok(TimedTranscription {
                text_raw: raw,
                text,
                speech_ms,
                rules_ms,
            });
        }
        let chunk = format!("chunk-{n}");
        Ok(TimedTranscription {
            text_raw: chunk.clone(),
            text: chunk,
            speech_ms,
            rules_ms: 0,
        })
    }

    pub fn is_model_loaded(&self) -> bool {
        // The engine may be leased out to the streaming worker (taken out of
        // the mutex). It's still loaded, just in use, so report true.
        self.lock_engine().is_some() || self.active_engine_lease.load(Ordering::Acquire) != 0
    }

    /// Accelerator changes should not disturb the current transcription. Mark
    /// the cached engine stale; the next model-use path reloads it with the
    /// latest settings.
    pub fn reload_model_on_next_use(&self) {
        self.reload_model_on_next_use.store(true, Ordering::Release);
    }

    /// Atomically check whether a model load is in progress and, if not, mark
    /// one as starting. Returns a [`LoadingGuard`] whose [`Drop`] impl will
    /// clear the flag and wake waiters. Returns `None` if a load is already in
    /// progress.
    pub fn try_start_loading(&self) -> Option<LoadingGuard> {
        let mut is_loading = self.is_loading.lock().unwrap();
        if *is_loading {
            return None;
        }
        *is_loading = true;
        Some(LoadingGuard {
            is_loading: self.is_loading.clone(),
            loading_condvar: self.loading_condvar.clone(),
        })
    }

    pub fn unload_model(&self) -> Result<()> {
        let unload_start = std::time::Instant::now();
        debug!("Starting to unload model");

        {
            let mut engine = self.lock_engine();
            // Dropping the engine frees all resources
            *engine = None;
        }
        {
            let mut current_model = self.current_model_id.lock().unwrap();
            *current_model = None;
        }

        // Emit unloaded event
        let _ = self.app_handle.emit(
            "model-state-changed",
            ModelStateEvent {
                event_type: "unloaded".to_string(),
                model_id: None,
                model_name: None,
                error: None,
            },
        );

        let unload_duration = unload_start.elapsed();
        debug!(
            "Model unloaded manually (took {}ms)",
            unload_duration.as_millis()
        );
        Ok(())
    }

    fn now_ms() -> u64 {
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
    }

    /// Reset the idle timer to now.
    fn touch_activity(&self) {
        self.last_activity.store(Self::now_ms(), Ordering::Relaxed);
    }

    /// Unloads the model immediately if the setting is enabled and the model is loaded.
    /// A meeting pin skips this until the meeting ends.
    pub fn maybe_unload_immediately(&self, context: &str) {
        #[cfg(feature = "meetings")]
        if self.meeting_model_pinned() {
            return;
        }
        if self.model_unload_timeout() == ModelUnloadTimeout::Immediately && self.is_model_loaded()
        {
            info!("Immediately unloading model after {}", context);
            if let Err(e) = self.unload_model() {
                warn!("Failed to immediately unload model: {}", e);
            }
        }
    }

    fn model_unload_timeout(&self) -> ModelUnloadTimeout {
        #[cfg(all(test, feature = "meetings"))]
        if let Some(timeout) = *self
            .test_unload_timeout
            .lock()
            .unwrap_or_else(|err| err.into_inner())
        {
            return timeout;
        }
        get_settings(&self.app_handle).model_unload_timeout
    }

    /// One pass of the idle watcher. A pinned meeting model stays loaded.
    pub(crate) fn poll_idle_unload(&self) {
        #[cfg(feature = "meetings")]
        if self.meeting_model_pinned() {
            return;
        }

        let timeout = self.model_unload_timeout();

        // Skip Immediately — that variant is handled by
        // maybe_unload_immediately() after each transcription.
        // Treating it as 0s here would unload the model mid-recording.
        if timeout == ModelUnloadTimeout::Immediately {
            return;
        }

        // While recording, keep the idle timer fresh so the
        // model is never unloaded mid-session.
        let is_recording = self
            .app_handle
            .try_state::<Arc<AudioRecordingManager>>()
            .is_some_and(|a| a.is_recording());
        if is_recording {
            self.touch_activity();
            return;
        }

        if let Some(limit_seconds) = timeout.to_seconds() {
            let last = self.last_activity.load(Ordering::Relaxed);
            let now_ms = Self::now_ms();
            let idle_ms = now_ms.saturating_sub(last);
            let limit_ms = limit_seconds * 1000;

            if idle_ms > limit_ms && self.is_model_loaded() {
                let unload_start = std::time::Instant::now();
                info!(
                    "Model idle for {}s (limit: {}s), unloading",
                    idle_ms / 1000,
                    limit_seconds
                );
                match self.unload_model() {
                    Ok(()) => {
                        let unload_duration = unload_start.elapsed();
                        info!(
                            "Model unloaded due to inactivity (took {}ms)",
                            unload_duration.as_millis()
                        );
                    }
                    Err(e) => {
                        error!("Failed to unload idle model: {}", e);
                    }
                }
            }
        }
    }

    pub fn load_model(&self, model_id: &str) -> Result<()> {
        self.load_model_with_device(model_id, None)
    }

    /// Like [`load_model`](Self::load_model), but lets a caller hard-select the
    /// compute device for this one load by its `transcribe_cpp::devices()`
    /// registry index (the index shown by `--list-devices`). `None` keeps the
    /// persisted accelerator setting (which may be Auto). Only affects
    /// transcribe-cpp (whisper-family) models; the selection is not persisted.
    pub fn load_model_with_device(
        &self,
        model_id: &str,
        device_index: Option<usize>,
    ) -> Result<()> {
        apply_accelerator_settings(&self.app_handle);

        let load_start = std::time::Instant::now();
        debug!("Starting to load model: {}", model_id);

        // Emit loading started event
        let _ = self.app_handle.emit(
            "model-state-changed",
            ModelStateEvent {
                event_type: "loading_started".to_string(),
                model_id: Some(model_id.to_string()),
                model_name: None,
                error: None,
            },
        );

        let model_info = self
            .model_manager
            .get_model_info(model_id)
            .ok_or_else(|| anyhow::anyhow!("Model not found: {}", model_id))?;

        if !model_info.is_downloaded {
            let error_msg = "Model not downloaded";
            let _ = self.app_handle.emit(
                "model-state-changed",
                ModelStateEvent {
                    event_type: "loading_failed".to_string(),
                    model_id: Some(model_id.to_string()),
                    model_name: Some(model_info.name.clone()),
                    error: Some(error_msg.to_string()),
                },
            );
            return Err(anyhow::anyhow!(error_msg));
        }

        // A local cleanup model is not a speech model. Refuse it before the
        // current engine is dropped, so the next dictation needs no reload.
        if !model_info.engine_type.is_speech() {
            let error_msg = format!(
                "Model {} is a local post-processing model, not a transcription model",
                model_id
            );
            let _ = self.app_handle.emit(
                "model-state-changed",
                ModelStateEvent {
                    event_type: "loading_failed".to_string(),
                    model_id: Some(model_id.to_string()),
                    model_name: Some(model_info.name.clone()),
                    error: Some(error_msg.clone()),
                },
            );
            return Err(anyhow::anyhow!(error_msg));
        }

        let model_path = self.model_manager.get_model_path(model_id)?;
        self.load_model_from_path(
            model_id,
            &model_info.name,
            model_info.engine_type.clone(),
            &model_path,
            device_index,
            load_start,
        )
    }

    /// Build and install an engine from an already-resolved model file. Split
    /// out of [`load_model_with_device`] so a test can load by path.
    fn load_model_from_path(
        &self,
        model_id: &str,
        model_name: &str,
        engine_type: EngineType,
        model_path: &std::path::Path,
        device_index: Option<usize>,
        load_start: std::time::Instant,
    ) -> Result<()> {
        // Drop the current engine BEFORE building the new one so transcribe-cpp
        // frees the previous native context first — avoids holding two models at
        // once (peak memory on large GGUFs). Clear the id too: if the new load
        // fails, status should read "no loaded model", not the dropped engine.
        {
            let mut engine = self.lock_engine();
            *engine = None;
        }
        {
            let mut current_model = self.current_model_id.lock().unwrap();
            *current_model = None;
        }

        // Create appropriate engine based on model type
        let emit_loading_failed = |error_msg: &str| {
            let _ = self.app_handle.emit(
                "model-state-changed",
                ModelStateEvent {
                    event_type: "loading_failed".to_string(),
                    model_id: Some(model_id.to_string()),
                    model_name: Some(model_name.to_string()),
                    error: Some(error_msg.to_string()),
                },
            );
        };

        let loaded_engine = match engine_type {
            EngineType::TranscribeCpp => {
                // The whisper backend is chosen at load time (transcribe-cpp has
                // no runtime global). With an explicit `device_index` (the
                // --device-index flag) hard-select that registered device;
                // otherwise re-read the persisted accelerator preference (so an
                // accelerator change marked for reload takes effect here).
                let (backend, gpu_device) = match device_index {
                    Some(index) => resolve_device_index(index).inspect_err(|e| {
                        emit_loading_failed(&e.to_string());
                    })?,
                    None => {
                        let settings = get_settings(&self.app_handle);
                        let accelerator = settings.transcribe_accelerator;
                        (
                            select_transcribe_backend(accelerator),
                            resolve_gpu_device(accelerator, settings.transcribe_gpu_device),
                        )
                    }
                };
                let model_options = ModelOptions {
                    backend,
                    gpu_device,
                };
                let model = Model::load_with(&model_path, &model_options).map_err(|e| {
                    let error_msg = format!("Failed to load whisper model {}: {}", model_id, e);
                    emit_loading_failed(&error_msg);
                    anyhow::anyhow!(error_msg)
                })?;
                // The bound backend may differ from the request (e.g. CPU
                // fallback under Auto); log what actually loaded.
                let bound_backend = model.backend();
                let session = model.session().map_err(|e| {
                    let error_msg = format!(
                        "Failed to create session for whisper model {}: {}",
                        model_id, e
                    );
                    emit_loading_failed(&error_msg);
                    anyhow::anyhow!(error_msg)
                })?;
                // Reconcile the registry's advertised capabilities with the
                // loaded model's real ones (GGUF metadata) so badges/gating
                // reflect runtime truth, not the pre-download probe. The
                // load-completed event below triggers the frontend refresh.
                let caps = session.model().capabilities();
                self.model_manager.set_runtime_capabilities(
                    model_id,
                    caps.supports_streaming,
                    caps.supports_translate,
                    caps.supports_language_detect,
                    caps.languages.clone(),
                );
                info!(
                    "Loaded whisper model '{}' (requested {:?}, gpu_device {}, bound backend '{}', \
                     supports_streaming={}, supports_translate={}, supports_language_detect={})",
                    model_id,
                    backend,
                    gpu_device,
                    bound_backend,
                    caps.supports_streaming,
                    caps.supports_translate,
                    caps.supports_language_detect
                );
                LoadedEngine::TranscribeCpp(session)
            }
            EngineType::Parakeet => {
                let engine =
                    ParakeetModel::load(&model_path, &Quantization::Int8).map_err(|e| {
                        let error_msg =
                            format!("Failed to load parakeet model {}: {}", model_id, e);
                        emit_loading_failed(&error_msg);
                        anyhow::anyhow!(error_msg)
                    })?;
                LoadedEngine::Parakeet(engine)
            }
            EngineType::Moonshine => {
                let engine = MoonshineModel::load(
                    &model_path,
                    MoonshineVariant::Base,
                    &Quantization::default(),
                )
                .map_err(|e| {
                    let error_msg = format!("Failed to load moonshine model {}: {}", model_id, e);
                    emit_loading_failed(&error_msg);
                    anyhow::anyhow!(error_msg)
                })?;
                LoadedEngine::Moonshine(engine)
            }
            EngineType::MoonshineStreaming => {
                let engine = StreamingModel::load(&model_path, 0, &Quantization::default())
                    .map_err(|e| {
                        let error_msg = format!(
                            "Failed to load moonshine streaming model {}: {}",
                            model_id, e
                        );
                        emit_loading_failed(&error_msg);
                        anyhow::anyhow!(error_msg)
                    })?;
                LoadedEngine::MoonshineStreaming(engine)
            }
            EngineType::SenseVoice => {
                let engine =
                    SenseVoiceModel::load(&model_path, &Quantization::Int8).map_err(|e| {
                        let error_msg =
                            format!("Failed to load SenseVoice model {}: {}", model_id, e);
                        emit_loading_failed(&error_msg);
                        anyhow::anyhow!(error_msg)
                    })?;
                LoadedEngine::SenseVoice(engine)
            }
            EngineType::GigaAM => {
                let engine = GigaAMModel::load(&model_path, &Quantization::Int8).map_err(|e| {
                    let error_msg = format!("Failed to load gigaam model {}: {}", model_id, e);
                    emit_loading_failed(&error_msg);
                    anyhow::anyhow!(error_msg)
                })?;
                LoadedEngine::GigaAM(engine)
            }
            EngineType::Canary => {
                let engine = CanaryModel::load(&model_path, &Quantization::Int8).map_err(|e| {
                    let error_msg = format!("Failed to load canary model {}: {}", model_id, e);
                    emit_loading_failed(&error_msg);
                    anyhow::anyhow!(error_msg)
                })?;
                LoadedEngine::Canary(engine)
            }
            EngineType::Cohere => {
                let engine = CohereModel::load(&model_path, &Quantization::Int8).map_err(|e| {
                    let error_msg = format!("Failed to load cohere model {}: {}", model_id, e);
                    emit_loading_failed(&error_msg);
                    anyhow::anyhow!(error_msg)
                })?;
                LoadedEngine::Cohere(engine)
            }
            EngineType::LlamaCpp => {
                // Refused above; this arm keeps the match exhaustive.
                let error_msg = format!("Model {} is not a transcription engine", model_id);
                emit_loading_failed(&error_msg);
                anyhow::bail!(error_msg)
            }
        };

        // Update the current engine and model ID
        {
            let mut engine = self.lock_engine();
            *engine = Some(loaded_engine);
        }
        {
            let mut current_model = self.current_model_id.lock().unwrap();
            *current_model = Some(model_id.to_string());
        }

        // Reset idle timer so the watcher doesn't immediately unload a just-loaded model
        self.touch_activity();

        // Emit loading completed event
        let _ = self.app_handle.emit(
            "model-state-changed",
            ModelStateEvent {
                event_type: "loading_completed".to_string(),
                model_id: Some(model_id.to_string()),
                model_name: Some(model_name.to_string()),
                error: None,
            },
        );

        let load_duration = load_start.elapsed();
        debug!(
            "Successfully loaded transcription model: {} (took {}ms)",
            model_id,
            load_duration.as_millis()
        );
        Ok(())
    }

    /// Kicks off the model loading in a background thread if it's not already loaded.
    /// While a meeting model is pinned this is a no-op: it does not read or write
    /// `settings.selected_model` and does not change `current_model_id`.
    pub fn initiate_model_load(&self) {
        #[cfg(feature = "meetings")]
        if self.meeting_model_pinned() {
            return;
        }
        #[cfg(all(test, feature = "meetings"))]
        DICTATION_LOAD_KICKOFFS.fetch_add(1, Ordering::SeqCst);

        let mut is_loading = self.is_loading.lock().unwrap();
        if *is_loading {
            return;
        }

        let reload_pending = self.reload_model_on_next_use.load(Ordering::Acquire);
        if !reload_pending && self.is_model_loaded() {
            return;
        }

        *is_loading = true;
        let loading_guard = LoadingGuard {
            is_loading: self.is_loading.clone(),
            loading_condvar: self.loading_condvar.clone(),
        };
        let self_clone = self.clone();
        thread::spawn(move || {
            if reload_pending {
                self_clone
                    .reload_model_on_next_use
                    .store(false, Ordering::Release);
            }
            // Clears the flag and wakes waiters on any exit, including a panic.
            let _loading_guard = loading_guard;
            let settings = get_settings(&self_clone.app_handle);
            #[cfg(all(test, feature = "meetings"))]
            self_clone
                .test_dictation_load_calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(settings.selected_model.clone());
            if let Err(e) = self_clone.load_model(&settings.selected_model) {
                error!("Failed to load model: {}", e);
            }
        });
    }

    #[cfg(feature = "meetings")]
    fn should_wait_for_meeting_load(&self, is_meeting_chunk: bool) -> bool {
        is_meeting_chunk && self.meeting_load_pending.load(Ordering::Acquire)
    }

    #[cfg(not(feature = "meetings"))]
    fn should_wait_for_meeting_load(&self, _is_meeting_chunk: bool) -> bool {
        false
    }

    #[cfg(feature = "meetings")]
    fn record_meeting_load_log(&self, line: &str, is_warn: bool) {
        if is_warn {
            warn!("{line}");
        } else {
            info!("{line}");
        }
        #[cfg(test)]
        self.test_meeting_load_logs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(line.to_string());
    }

    #[cfg(feature = "meetings")]
    fn run_meeting_load(&self, meeting_id: i64, model_id: &str, kind: &str, reload_pending: bool) {
        if reload_pending {
            self.reload_model_on_next_use
                .store(false, Ordering::Release);
        }
        #[cfg(test)]
        {
            self.test_meeting_load_calls
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(model_id.to_string());
            let hook = self
                .test_meeting_load_enter_hook
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take();
            if let Some(hook) = hook {
                hook();
            }
        }
        let load_start = std::time::Instant::now();
        match self.load_model(model_id) {
            Ok(()) => {
                let ms = load_start.elapsed().as_millis();
                self.record_meeting_load_log(
                    &format!("meeting {meeting_id} model {model_id} loaded in {ms} ms ({kind})"),
                    false,
                );
            }
            Err(err) => {
                self.record_meeting_load_log(
                    &format!("meeting {meeting_id} model {model_id} failed to load: {err}"),
                    true,
                );
            }
        }
    }

    /// Pin-aware non-blocking model loader for meeting start (M-c1).
    ///
    /// Covers three states under the `is_loading` mutex without ever blocking
    /// `MeetingSession::begin()`:
    /// - (i) Already loaded with the pinned model and no pending reload -> logs
    ///   `0 ms (already)` and returns.
    /// - (ii) Nothing loading -> sets `meeting_load_pending` and `*is_loading = true`,
    ///   spawns a loader thread owning panic-safe `LoadingGuard` + `MeetingLoadPendingGuard`.
    /// - (iii) Another load is already running -> sets `meeting_load_pending`, spawns a
    ///   loader thread that waits on `loading_condvar`, then re-checks pin & loaded state
    ///   before loading or exiting cleanly.
    #[cfg(feature = "meetings")]
    pub fn start_meeting_model_load(&self, meeting_id: i64, model_id: &str) {
        let mut is_loading = self.is_loading.lock().unwrap_or_else(|e| e.into_inner());

        // (iii) Another load is already in flight (dictation or model switch).
        if *is_loading {
            self.meeting_load_pending.store(true, Ordering::Release);
            let pending_guard = MeetingLoadPendingGuard {
                meeting_load_pending: self.meeting_load_pending.clone(),
                is_loading: self.is_loading.clone(),
                loading_condvar: self.loading_condvar.clone(),
            };
            drop(is_loading);

            let self_clone = self.clone();
            let model_id = model_id.to_string();
            thread::spawn(move || {
                // Reverse declaration drop order: `_pending_guard` drops BEFORE `_loading_guard`,
                // and inner `is_loading` MutexGuard always drops BEFORE `_pending_guard` —
                // deadlock-free and unwind-safe on every exit path.
                let mut _loading_guard: Option<LoadingGuard> = None;
                let _pending_guard = pending_guard;
                let plan = {
                    let mut is_loading = self_clone
                        .is_loading
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    while *is_loading {
                        is_loading = self_clone
                            .loading_condvar
                            .wait(is_loading)
                            .unwrap_or_else(|e| e.into_inner());
                    }
                    let still_pinned = self_clone
                        .meeting_pin
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .as_deref()
                        == Some(model_id.as_str());
                    if !still_pinned {
                        None
                    } else {
                        let reload_pending =
                            self_clone.reload_model_on_next_use.load(Ordering::Acquire);
                        if !reload_pending
                            && self_clone.is_model_loaded()
                            && self_clone.get_current_model().as_deref() == Some(model_id.as_str())
                        {
                            self_clone.record_meeting_load_log(
                                &format!(
                                    "meeting {meeting_id} model {model_id} loaded in 0 ms (already)"
                                ),
                                false,
                            );
                            None
                        } else {
                            let kind = if self_clone.is_model_loaded() {
                                "swap"
                            } else {
                                "cold"
                            };
                            *is_loading = true;
                            _loading_guard = Some(LoadingGuard {
                                is_loading: self_clone.is_loading.clone(),
                                loading_condvar: self_clone.loading_condvar.clone(),
                            });
                            Some((kind, reload_pending))
                        }
                    }
                };
                if let Some((kind, reload_pending)) = plan {
                    self_clone.run_meeting_load(meeting_id, &model_id, kind, reload_pending);
                }
            });
            return;
        }

        // (i) Already loaded with the pinned model and no reload pending.
        let reload_pending = self.reload_model_on_next_use.load(Ordering::Acquire);
        if !reload_pending
            && self.is_model_loaded()
            && self.get_current_model().as_deref() == Some(model_id)
        {
            drop(is_loading);
            self.record_meeting_load_log(
                &format!("meeting {meeting_id} model {model_id} loaded in 0 ms (already)"),
                false,
            );
            return;
        }

        // (ii) Nothing is loading: mark pending + loading before returning so
        // any meeting chunk that arrives immediately waits on `loading_condvar`.
        let kind = if self.is_model_loaded() {
            "swap"
        } else {
            "cold"
        };
        self.meeting_load_pending.store(true, Ordering::Release);
        *is_loading = true;
        let loading_guard = LoadingGuard {
            is_loading: self.is_loading.clone(),
            loading_condvar: self.loading_condvar.clone(),
        };
        let pending_guard = MeetingLoadPendingGuard {
            meeting_load_pending: self.meeting_load_pending.clone(),
            is_loading: self.is_loading.clone(),
            loading_condvar: self.loading_condvar.clone(),
        };
        drop(is_loading);

        let self_clone = self.clone();
        let model_id = model_id.to_string();
        thread::spawn(move || {
            // `_pending_guard` drops BEFORE `_loading_guard` on normal exit or panic.
            let _loading_guard = loading_guard;
            let _pending_guard = pending_guard;
            self_clone.run_meeting_load(meeting_id, &model_id, kind, reload_pending);
        });
    }

    #[cfg(all(test, feature = "meetings"))]
    pub(crate) fn is_loading_now(&self) -> bool {
        *self.is_loading.lock().unwrap_or_else(|e| e.into_inner())
    }

    #[cfg(all(test, feature = "meetings"))]
    pub(crate) fn is_meeting_load_pending(&self) -> bool {
        self.meeting_load_pending.load(Ordering::Acquire)
    }

    #[cfg(all(test, feature = "meetings"))]
    pub(crate) fn reload_on_next_use_armed(&self) -> bool {
        self.reload_model_on_next_use.load(Ordering::Acquire)
    }

    #[cfg(all(test, feature = "meetings"))]
    pub(crate) fn take_test_dictation_load_calls(&self) -> Vec<String> {
        std::mem::take(
            &mut *self
                .test_dictation_load_calls
                .lock()
                .unwrap_or_else(|e| e.into_inner()),
        )
    }

    pub fn get_current_model(&self) -> Option<String> {
        let current_model = self.current_model_id.lock().unwrap();
        current_model.clone()
    }

    /// The compute backend the currently-loaded engine is bound to, for
    /// diagnostics (e.g. confirming `--device-index` actually bound a GPU rather
    /// than falling back to CPU/auto). transcribe-cpp (whisper-family) reports
    /// its real backend string; ONNX engines report "onnx"; `None` when no
    /// model is loaded.
    pub fn current_backend(&self) -> Option<String> {
        match self.lock_engine().as_ref() {
            Some(LoadedEngine::TranscribeCpp(session)) => {
                Some(session.model().backend().to_string())
            }
            Some(_) => Some("onnx".to_string()),
            None => None,
        }
    }

    /// Whether a live streaming run is currently in flight.
    pub fn is_streaming(&self) -> bool {
        self.stream_active.load(Ordering::Acquire)
    }

    /// Shared handle to the stream router, used by the audio recorder to feed
    /// real-time frames without going through Tauri state on every frame.
    pub fn stream_router(&self) -> Arc<StreamRouter> {
        Arc::clone(&self.router)
    }

    /// Begin a live streaming transcription on the held engine's session.
    /// Audio frames pushed via [`StreamRouter::feed`] (captured directly by the
    /// audio recorder) are decoded incrementally and emitted to the overlay as
    /// [`StreamTextEvent`].
    ///
    /// Non-blocking: spawns a worker that waits for any in-progress model load,
    /// verifies the model supports streaming, then begins the stream. If the
    /// model can't stream, the worker idles until finalize/cancel and reports
    /// `None` so the caller falls back to batch transcription. Frames sent
    /// before the stream begins queue on the channel and are not lost.
    pub fn start_stream(&self) {
        if self.router.is_open() || self.active_stream_worker.load(Ordering::Acquire) != 0 {
            warn!("start_stream called while a stream worker is already active");
            return;
        }
        let worker_id = self.next_stream_worker_id.fetch_add(1, Ordering::Relaxed);
        if self
            .active_stream_worker
            .compare_exchange(0, worker_id, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            warn!("start_stream lost a race with another stream worker");
            return;
        }
        let rx = self.router.open();
        self.stream_active.store(false, Ordering::Release);

        let manager = self.clone();
        thread::spawn(move || manager.run_stream_worker(rx, worker_id));
    }

    fn run_stream_worker(&self, rx: mpsc::Receiver<StreamCmd>, worker_id: u64) {
        let _worker = StreamWorkerGuard {
            worker_id,
            active_stream_worker: Arc::clone(&self.active_stream_worker),
            active_engine_lease: Arc::clone(&self.active_engine_lease),
            stream_active: Arc::clone(&self.stream_active),
        };

        // Wait for any in-progress model load to finish (start_stream races the
        // background load kicked off when recording starts).
        {
            let mut is_loading = self.is_loading.lock().unwrap();
            while *is_loading {
                is_loading = self.loading_condvar.wait(is_loading).unwrap();
            }
        }

        let model_id = self.get_current_model().unwrap_or_default();

        // Take the engine out of the mutex so we own it during streaming,
        // structurally excluding any concurrent batch transcription (which
        // transcribe-cpp's compute_lock would refuse anyway). Returned when the
        // worker exits, or dropped if the model was switched/unloaded mid-stream.
        if self
            .active_engine_lease
            .compare_exchange(0, worker_id, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            warn!("Live preview: another worker already holds the transcription engine");
            self.router.clear();
            drain_until_finalize(rx);
            return;
        }
        let mut engine = match self.lock_engine().take() {
            Some(e) => e,
            None => {
                info!(
                    "Live preview: model '{}' was unloaded before streaming could begin; \
                     falling back to batch transcription",
                    model_id
                );
                let _ = self.active_engine_lease.compare_exchange(
                    worker_id,
                    0,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                );
                self.router.clear();
                drain_until_finalize(rx);
                return;
            }
        };

        // Only transcribe-cpp models expose streaming; ONNX engines fall back to
        // batch. The loaded session (not the ModelManager copy) is the source of
        // truth for run-path capabilities.
        let (supports_streaming, supports_translate, languages) = match &engine {
            LoadedEngine::TranscribeCpp(session) => {
                let model = session.model();
                let caps = model.capabilities();
                info!(
                    "Live preview: model '{}' arch='{}' variant='{}' supports_streaming={} \
                     supports_translate={} languages={:?}",
                    model_id,
                    model.arch(),
                    model.variant(),
                    caps.supports_streaming,
                    caps.supports_translate,
                    caps.languages,
                );
                (
                    caps.supports_streaming,
                    caps.supports_translate,
                    caps.languages,
                )
            }
            _ => {
                info!(
                    "Live preview: model '{}' is not a transcribe-cpp model; \
                     streaming is unavailable, using batch transcription",
                    model_id
                );
                (false, false, Vec::new())
            }
        };

        if !supports_streaming {
            self.return_engine(engine, &model_id);
            self.router.clear();
            drain_until_finalize(rx);
            return;
        }

        // Build run options mirroring the offline transcribe-cpp path: task +
        // language gated against what the model actually advertises.
        let settings = get_settings(&self.app_handle);
        let effective_language =
            effective_language_for_model(&settings, self.model_manager.as_ref(), &model_id);
        let run_plan = transcribe_cpp_run_plan(
            settings.translate_to_english,
            &effective_language,
            &languages,
            supports_translate,
        );
        let run_options = RunOptions {
            task: run_plan.task,
            language: run_plan.language,
            target_language: run_plan.target_language,
            ..Default::default()
        };

        // Run the stream on the held session. The Stream borrows the session
        // (and thus the engine) for its lifetime, so the feed/finalize loop
        // lives in a labeled block — when it exits, the borrow is released and
        // the engine can be moved into return_engine().
        let mut finalize_reply: Option<mpsc::Sender<Option<String>>> = None;
        let mut finalize_result: Option<Option<String>> = None;
        let stream_started = 'stream: {
            let session = match &mut engine {
                LoadedEngine::TranscribeCpp(s) => s,
                _ => break 'stream false,
            };

            // Read the backend string before beginning the stream — the
            // `Stream` borrows `session` mutably for its lifetime, so we can't
            // call `session.model()` once it exists.
            let backend = session.model().backend();

            // StreamOptions::default() uses CommitPolicy::Auto and lets the
            // family pick its own streaming strategy (no family-specific ext).
            let mut stream = match session.stream(&run_options, &StreamOptions::default()) {
                Ok(s) => s,
                Err(e) => {
                    error!("Failed to begin stream: {}", e);
                    break 'stream false;
                }
            };

            self.stream_active.store(true, Ordering::Release);
            self.touch_activity();
            info!(
                "Live streaming transcription started (model '{}', backend '{}')",
                model_id, backend
            );

            let mut perf = StreamPerf::new();
            while let Ok(cmd) = rx.recv() {
                match cmd {
                    StreamCmd::Feed(pcm) => {
                        self.touch_activity();
                        perf.record_feed(pcm.len());
                        let feed_start = Instant::now();
                        match stream.feed(&pcm) {
                            Ok(update) => {
                                perf.record_compute(feed_start.elapsed());
                                perf.record_update(
                                    update.revision,
                                    update.input_received_ms,
                                    update.audio_committed_ms,
                                    update.buffered_ms,
                                );
                                if update.committed_changed || update.tentative_changed {
                                    let text = stream.text();
                                    perf.record_emit();
                                    self.emit_stream_text(&text.committed, &text.tentative);
                                }
                                perf.maybe_log();
                            }
                            Err(e) => {
                                perf.record_compute(feed_start.elapsed());
                                warn!("stream feed failed: {}", e);
                            }
                        }
                    }
                    StreamCmd::Finalize(reply) => {
                        let finalize_start = Instant::now();
                        let result = match stream.finalize() {
                            // After finalize the committed prefix holds the full
                            // text; display() = committed + tentative is the safe read.
                            Ok(update) => {
                                perf.record_compute(finalize_start.elapsed());
                                perf.record_update(
                                    update.revision,
                                    update.input_received_ms,
                                    update.audio_committed_ms,
                                    update.buffered_ms,
                                );
                                Some(stream.text().display())
                            }
                            Err(e) => {
                                perf.record_compute(finalize_start.elapsed());
                                error!(
                                    "stream finalize failed: {}; falling back to batch transcription",
                                    e
                                );
                                None
                            }
                        };
                        let chars = match &result {
                            Some(text) => text.len(),
                            _ => 0,
                        };
                        perf.log_finalized(chars);
                        finalize_reply = Some(reply);
                        finalize_result = Some(result);
                        break;
                    }
                    StreamCmd::Cancel => {
                        stream.reset();
                        break;
                    }
                }
            }

            true
        };
        // `stream` + the `&mut engine` borrow are released here.

        if !stream_started {
            // Stream never began (model doesn't support streaming or begin
            // failed); drain so the finalize handshake still completes and the
            // caller falls back to batch transcription. Return the engine first
            // so the fallback can immediately use it.
            self.return_engine(engine, &model_id);
            drain_until_finalize(rx);
            return;
        }

        self.return_engine(engine, &model_id);
        if let (Some(reply), Some(result)) = (finalize_reply, finalize_result) {
            let _ = reply.send(result);
        }
        // `_worker` drops here, clearing this worker's active/lease flags after
        // the engine has been returned to the pool.
    }

    /// Return the leased engine to the mutex, unless the model was switched or
    /// unloaded during transcription (in which case the stale engine is dropped).
    fn return_engine(&self, engine: LoadedEngine, expected_model_id: &str) {
        let still_current =
            self.current_model_id.lock().unwrap().as_deref() == Some(expected_model_id);
        if still_current {
            *self.lock_engine() = Some(engine);
        } else {
            info!(
                "Model changed/unloaded during transcription; dropping stale engine (was '{}')",
                expected_model_id
            );
            // `engine` drops here, freeing its resources.
        }
    }

    /// Flush the active stream and return its final, post-filtered text.
    ///
    /// `Ok(None)` means no usable stream was active and the caller may fall back
    /// to batch transcription. `Err` means finalize itself failed or timed out.
    /// A timeout may still leave the worker holding the engine, so callers
    /// should only fall back to batch once `wait_for_engine()` succeeds.
    pub(crate) fn finalize_stream_timed(&self) -> Result<Option<TimedTranscription>> {
        let Some(tx) = self.router.take() else {
            return Ok(None);
        };
        let speech_start = Instant::now();
        let (reply_tx, reply_rx) = mpsc::channel();
        if tx.send(StreamCmd::Finalize(reply_tx)).is_err() {
            return Ok(None);
        }
        let raw = match reply_rx.recv_timeout(STREAM_FINALIZE_REPLY_TIMEOUT) {
            Ok(Some(text)) => text,
            Ok(None) => return Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(None),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                // The worker is blocked in the native finalize call and cannot
                // be interrupted (a queued Cancel would sit behind Finalize and
                // never be read). The engine lease and worker id are
                // deliberately left alone: the worker's guard clears them only
                // after it has really returned the engine, and callers use
                // `wait_for_engine()` before starting a batch fallback.
                self.stream_active.store(false, Ordering::Release);
                return Err(anyhow::anyhow!(
                    "Timed out waiting {:?} for live transcription to finalize",
                    STREAM_FINALIZE_REPLY_TIMEOUT
                ));
            }
        };
        let speech_ms = u64::try_from(speech_start.elapsed().as_millis()).unwrap_or(u64::MAX);

        let settings = get_settings(&self.app_handle);
        let rules_start = Instant::now();
        // Streaming models do not receive a decode prompt, so custom words
        // always go through the shared fuzzy post-correction path.
        let filtered = post_process_transcription_text(raw.clone(), &settings, false);
        let rules_ms = u64::try_from(rules_start.elapsed().as_millis()).unwrap_or(u64::MAX);

        self.maybe_unload_immediately("streaming transcription");
        Ok(Some(TimedTranscription {
            text_raw: raw,
            text: filtered,
            speech_ms,
            rules_ms,
        }))
    }

    /// Abandon any active stream without producing text (e.g. on cancel).
    pub fn cancel_stream(&self) {
        if let Some(tx) = self.router.take() {
            let _ = tx.send(StreamCmd::Cancel);
        }
        self.stream_active.store(false, Ordering::Release);
    }

    /// Emit a working-phase event to the streaming overlay (spinner + label).
    pub fn emit_stream_working(&self, kind: StreamWorkKind) {
        let _ = StreamPhaseEvent {
            phase: StreamPhase::Working,
            kind: Some(kind),
        }
        .emit(&self.app_handle);
    }

    fn emit_stream_text(&self, committed: &str, tentative: &str) {
        let _ = StreamTextEvent {
            committed: committed.to_string(),
            tentative: tentative.to_string(),
        }
        .emit(&self.app_handle);
    }

    pub fn transcribe(&self, audio: Vec<f32>) -> Result<String> {
        self.transcribe_for_caller_timed(audio, false)
            .map(|t| t.text)
    }

    pub(crate) fn transcribe_timed(&self, audio: Vec<f32>) -> Result<TimedTranscription> {
        self.transcribe_for_caller_timed(audio, false)
    }

    fn transcribe_for_caller_timed(
        &self,
        audio: Vec<f32>,
        is_meeting_chunk: bool,
    ) -> Result<TimedTranscription> {
        #[cfg(debug_assertions)]
        if std::env::var("HANDY_FORCE_TRANSCRIPTION_FAILURE").is_ok() {
            return Err(anyhow::anyhow!(
                "Simulated transcription failure (HANDY_FORCE_TRANSCRIPTION_FAILURE)"
            ));
        }

        // Update last activity timestamp
        self.touch_activity();

        let st = std::time::Instant::now();
        let audio_len = audio.len();

        debug!("Audio vector length: {}", audio_len);

        if audio.is_empty() {
            debug!("Empty audio vector");
            self.maybe_unload_immediately("empty audio");
            return Ok(TimedTranscription {
                text_raw: String::new(),
                text: String::new(),
                speech_ms: 0,
                rules_ms: 0,
            });
        }

        // Check if model is loaded, if not try to load it
        {
            // If the model is loading (or a meeting load is pending for a meeting chunk),
            // wait for it to complete. Dictation's wait is unchanged.
            let mut is_loading = self.is_loading.lock().unwrap();
            while *is_loading || self.should_wait_for_meeting_load(is_meeting_chunk) {
                #[cfg(feature = "meetings")]
                if is_meeting_chunk {
                    if let Some(remaining) = self.meeting_stop_remaining() {
                        if remaining.is_zero() {
                            return Err(Self::meeting_stop_timeout());
                        }
                        is_loading = self
                            .loading_condvar
                            .wait_timeout(is_loading, remaining)
                            .unwrap()
                            .0;
                        continue;
                    }
                }
                is_loading = self.loading_condvar.wait(is_loading).unwrap();
            }
            #[cfg(feature = "meetings")]
            if is_meeting_chunk && self.meeting_stop_expired() {
                return Err(Self::meeting_stop_timeout());
            }

            match self.availability() {
                EngineAvailability::Ready => {}
                EngineAvailability::LeasedToStream => {
                    return Err(EngineLeased.into());
                }
                EngineAvailability::NotLoaded => {
                    return Err(anyhow::anyhow!("Model is not loaded for transcription."));
                }
            }
        }

        // Get current settings for configuration
        let settings = get_settings(&self.app_handle);

        // Validate selected language against the model's supported languages.
        // If the language isn't supported, fall back to "auto" to prevent errors.
        // Validate against the model that's actually loaded (which can differ
        // from settings.selected_model when a caller loaded a specific model —
        // e.g. the --transcribe-file path's --model), not the persisted
        // selection.
        let active_model = self
            .get_current_model()
            .unwrap_or_else(|| settings.selected_model.clone());
        #[cfg(feature = "meetings")]
        let language_intent = if is_meeting_chunk {
            self.resolved_meeting_language()
        } else {
            settings.selected_language.clone()
        };
        #[cfg(not(feature = "meetings"))]
        let language_intent = settings.selected_language.clone();
        let translate_to_english = settings.translate_to_english && !is_meeting_chunk;

        let validated_language = effective_language_for_intent(
            &language_intent,
            self.model_manager.as_ref(),
            &active_model,
        );
        if validated_language != language_intent {
            debug!(
                "Language intent '{}' resolved to '{}' for model '{}'",
                language_intent, validated_language, active_model
            );
        }

        // Whether the loaded model is actually whisper-family (arch string).
        // Non-whisper archs (e.g. Voxtral Small) can advertise
        // Feature::InitialPrompt yet reject the whisper-kind run extension
        // with INVALID_ARG, so the whisper extension must be gated on the
        // arch, not on the feature (see #1601).
        let mut model_is_whisper = false;

        // Perform transcription with the appropriate engine.
        // We use catch_unwind to prevent engine panics from poisoning the mutex,
        // which would make the app hang indefinitely on subsequent operations.
        let result = {
            let mut engine_guard = self.lock_engine();

            // Take the engine out so we own it during transcription.
            // If the engine panics, we simply don't put it back (effectively unloading it)
            // instead of poisoning the mutex.
            let mut engine = match engine_guard.take() {
                Some(e) => e,
                None => {
                    return Err(anyhow::anyhow!(
                        "Model failed to load after auto-load attempt. Please check your model settings."
                    ));
                }
            };

            // Release the lock before transcribing — no mutex held during the engine call
            drop(engine_guard);

            // Probe live transcribe-cpp capabilities once (cheap GGUF-metadata
            // reads); the loaded session is the source of truth, not the
            // ModelManager copy. The whisper run extension is kind-tagged, so
            // non-whisper archs (parakeet, voxtral, …) reject it with
            // INVALID_ARG; attach it — and translate — only where supported.
            let mut model_supports_translate = false;
            let mut model_languages: Vec<String> = Vec::new();
            if let LoadedEngine::TranscribeCpp(session) = &engine {
                let model = session.model();
                let caps = model.capabilities();
                let model_takes_initial_prompt = model.supports(Feature::InitialPrompt);
                model_is_whisper = model.arch() == "whisper";
                model_supports_translate = caps.supports_translate;
                model_languages = caps.languages;
                debug!(
                    "transcribe-cpp model '{}' on '{}': initial_prompt={}, translate={}, languages={:?}",
                    settings.selected_model,
                    model.backend(),
                    model_takes_initial_prompt,
                    model_supports_translate,
                    model_languages
                );
            }

            let transcribe_result = catch_unwind(AssertUnwindSafe(|| -> Result<String> {
                match &mut engine {
                    #[cfg(all(test, feature = "meetings"))]
                    LoadedEngine::Fake => Ok(String::new()),
                    LoadedEngine::TranscribeCpp(session) => {
                        // Custom words become the initial prompt ONLY for models
                        // that accept one (whisper family). Attaching the
                        // whisper run extension to a non-whisper arch is rejected
                        // with INVALID_ARG, so skip it there and let the fuzzy
                        // post-correction handle custom words instead.
                        let family = whisper_words_extension(
                            active_words(&settings, is_meeting_chunk),
                            model_is_whisper,
                        );

                        let run_plan = transcribe_cpp_run_plan(
                            translate_to_english,
                            &validated_language,
                            &model_languages,
                            model_supports_translate,
                        );

                        let run_options = RunOptions {
                            task: run_plan.task,
                            language: run_plan.language,
                            target_language: run_plan.target_language,
                            family,
                            ..Default::default()
                        };

                        debug!(
                            "transcribe-cpp run: task={:?}, language={:?}, initial_prompt={}",
                            run_options.task,
                            run_options.language,
                            run_options.family.is_some()
                        );

                        session
                            .run(&audio, &run_options)
                            .map(|t| t.text)
                            .map_err(|e| {
                                anyhow::anyhow!("transcribe-cpp transcription failed: {}", e)
                            })
                    }
                    LoadedEngine::Parakeet(parakeet_engine) => {
                        let params = ParakeetParams {
                            timestamp_granularity: Some(TimestampGranularity::Segment),
                            ..Default::default()
                        };
                        parakeet_engine
                            .transcribe_with(&audio, &params)
                            .map(|r| r.text)
                            .map_err(|e| anyhow::anyhow!("Parakeet transcription failed: {}", e))
                    }
                    LoadedEngine::Moonshine(moonshine_engine) => moonshine_engine
                        .transcribe(&audio, &TranscribeOptions::default())
                        .map(|r| r.text)
                        .map_err(|e| anyhow::anyhow!("Moonshine transcription failed: {}", e)),
                    LoadedEngine::MoonshineStreaming(streaming_engine) => streaming_engine
                        .transcribe(&audio, &TranscribeOptions::default())
                        .map(|r| r.text)
                        .map_err(|e| {
                            anyhow::anyhow!("Moonshine streaming transcription failed: {}", e)
                        }),
                    LoadedEngine::SenseVoice(sense_voice_engine) => {
                        let language = match normalize_cjk_language(&validated_language) {
                            "zh" => Some("zh".to_string()),
                            "en" => Some("en".to_string()),
                            "ja" => Some("ja".to_string()),
                            "ko" => Some("ko".to_string()),
                            "yue" => Some("yue".to_string()),
                            _ => None,
                        };
                        let params = SenseVoiceParams {
                            language,
                            use_itn: Some(true),
                        };
                        sense_voice_engine
                            .transcribe_with(&audio, &params)
                            .map(|r| r.text)
                            .map_err(|e| anyhow::anyhow!("SenseVoice transcription failed: {}", e))
                    }
                    LoadedEngine::GigaAM(gigaam_engine) => gigaam_engine
                        .transcribe(&audio, &TranscribeOptions::default())
                        .map(|r| r.text)
                        .map_err(|e| anyhow::anyhow!("GigaAM transcription failed: {}", e)),
                    LoadedEngine::Canary(canary_engine) => {
                        let lang = if validated_language == "auto" {
                            None
                        } else {
                            Some(validated_language.clone())
                        };
                        let options = TranscribeOptions {
                            language: lang,
                            translate: translate_to_english,
                            ..Default::default()
                        };
                        canary_engine
                            .transcribe(&audio, &options)
                            .map(|r| r.text)
                            .map_err(|e| anyhow::anyhow!("Canary transcription failed: {}", e))
                    }
                    LoadedEngine::Cohere(cohere_engine) => {
                        let lang = if validated_language == "auto" {
                            None
                        } else {
                            Some(normalize_cjk_language(&validated_language).to_string())
                        };
                        let options = TranscribeOptions {
                            language: lang,
                            ..Default::default()
                        };
                        cohere_engine
                            .transcribe(&audio, &options)
                            .map(|r| r.text)
                            .map_err(|e| anyhow::anyhow!("Cohere transcription failed: {}", e))
                    }
                }
            }));

            match transcribe_result {
                Ok(inner_result) => {
                    // Success or normal error: return the engine unless a model
                    // switch/unload invalidated it while it was in use.
                    self.return_engine(engine, &active_model);
                    inner_result?
                }
                Err(panic_payload) => {
                    // Engine panicked — do NOT put it back (it's in an unknown state).
                    // The engine is dropped here, effectively unloading it.
                    let panic_msg = if let Some(s) = panic_payload.downcast_ref::<&str>() {
                        s.to_string()
                    } else if let Some(s) = panic_payload.downcast_ref::<String>() {
                        s.clone()
                    } else {
                        "unknown panic".to_string()
                    };
                    error!(
                        "Transcription engine panicked: {}. Model has been unloaded.",
                        panic_msg
                    );

                    // Clear the model ID so it will be reloaded on next attempt
                    {
                        let mut current_model = self
                            .current_model_id
                            .lock()
                            .unwrap_or_else(|e| e.into_inner());
                        *current_model = None;
                    }

                    let _ = self.app_handle.emit(
                        "model-state-changed",
                        ModelStateEvent {
                            event_type: "unloaded".to_string(),
                            model_id: None,
                            model_name: None,
                            error: Some(format!("Engine panicked: {}", panic_msg)),
                        },
                    );

                    return Err(anyhow::anyhow!(
                        "Transcription engine panicked: {}. The model has been unloaded and will reload on next attempt.",
                        panic_msg
                    ));
                }
            }
        };

        let speech_ms = u64::try_from(st.elapsed().as_millis()).unwrap_or(u64::MAX);
        let text_raw = result;

        // Apply fuzzy word correction if custom words are configured — UNLESS the
        // words were already handed to the model as an initial prompt (whisper
        // family). We don't pass a prompt to non-whisper models (it requires the
        // whisper-kind run extension), so they still get fuzzy correction here,
        // same as the ONNX engines.
        let rules_start = std::time::Instant::now();
        let filtered_result = if is_meeting_chunk {
            apply_words_unless_prompted(
                text_raw.clone(),
                active_words(&settings, true),
                settings.word_correction_threshold,
                model_is_whisper,
            )
        } else {
            post_process_transcription_text(text_raw.clone(), &settings, model_is_whisper)
        };
        let rules_ms = u64::try_from(rules_start.elapsed().as_millis()).unwrap_or(u64::MAX);

        let et = std::time::Instant::now();
        let translation_note = if translate_to_english {
            " (translated)"
        } else {
            ""
        };
        // Real-time factor. Input PCM is 16 kHz mono, so audio length in seconds
        // is samples / 16000. `speedup` is audio_secs / elapsed_secs — e.g. 4.00x
        // means transcribed 4x faster than real time
        let elapsed_secs = (et - st).as_secs_f64();
        let audio_secs = audio_len as f64 / 16_000.0;
        let speedup = real_time_factor(audio_secs, elapsed_secs);
        info!(
            "Transcription completed in {:.2}s for {:.2}s of audio ({:.2}x real-time){}",
            elapsed_secs, audio_secs, speedup, translation_note
        );

        let final_result = filtered_result;

        if final_result.is_empty() {
            info!("Transcription result is empty");
        } else {
            info!(
                "Transcription result: {} chars",
                final_result.chars().count()
            );
        }

        self.maybe_unload_immediately("transcription");

        Ok(TimedTranscription {
            text_raw,
            text: final_result,
            speech_ms,
            rules_ms,
        })
    }
}

/// Output of speech inference + post-transcription text rules (`custom_words`,
/// fillers, stutter collapse) with separate stage timings.
#[derive(Debug, Clone)]
pub(crate) struct TimedTranscription {
    pub text_raw: String,
    pub text: String,
    pub speech_ms: u64,
    pub rules_ms: u64,
}

struct StreamPerf {
    feed_count: u64,
    emit_count: u64,
    streamed_samples: u64,
    stream_compute_elapsed: Duration,
    last_log: Instant,
    latest_revision: i32,
    latest_input_received_ms: i64,
    latest_audio_committed_ms: i64,
    latest_buffered_ms: i64,
}

impl StreamPerf {
    fn new() -> Self {
        Self {
            feed_count: 0,
            emit_count: 0,
            streamed_samples: 0,
            stream_compute_elapsed: Duration::ZERO,
            last_log: Instant::now(),
            latest_revision: 0,
            latest_input_received_ms: 0,
            latest_audio_committed_ms: 0,
            latest_buffered_ms: 0,
        }
    }

    fn record_feed(&mut self, samples: usize) {
        self.feed_count += 1;
        self.streamed_samples += samples as u64;
    }

    fn record_compute(&mut self, elapsed: Duration) {
        self.stream_compute_elapsed += elapsed;
    }

    fn record_update(
        &mut self,
        revision: i32,
        input_received_ms: i64,
        audio_committed_ms: i64,
        buffered_ms: i64,
    ) {
        self.latest_revision = revision;
        self.latest_input_received_ms = input_received_ms;
        self.latest_audio_committed_ms = audio_committed_ms;
        self.latest_buffered_ms = buffered_ms;
    }

    fn record_emit(&mut self) {
        self.emit_count += 1;
    }

    fn maybe_log(&mut self) {
        if self.last_log.elapsed() < STREAM_PERF_LOG_INTERVAL {
            return;
        }

        let audio_secs = self.audio_secs();
        let compute_secs = self.compute_secs();
        debug!(
            "Live preview perf: {:.2}s streamed audio, {:.2}s model compute ({:.2}x real-time), \
             input_received={:.2}s, committed_audio={:.2}s, buffered={}ms, revision={}, \
             {} frames fed, {} updates emitted",
            audio_secs,
            compute_secs,
            real_time_factor(audio_secs, compute_secs),
            self.latest_input_received_ms as f64 / 1000.0,
            self.latest_audio_committed_ms as f64 / 1000.0,
            self.latest_buffered_ms,
            self.latest_revision,
            self.feed_count,
            self.emit_count,
        );
        self.last_log = Instant::now();
    }

    fn log_finalized(&self, chars: usize) {
        let audio_secs = self.audio_secs();
        let compute_secs = self.compute_secs();
        info!(
            "Live preview finalized in {:.2}s model compute for {:.2}s streamed audio ({:.2}x real-time): \
             input_received={:.2}s, committed_audio={:.2}s, buffered={}ms, revision={}, \
             {} frames fed, {} updates emitted, {} chars",
            compute_secs,
            audio_secs,
            real_time_factor(audio_secs, compute_secs),
            self.latest_input_received_ms as f64 / 1000.0,
            self.latest_audio_committed_ms as f64 / 1000.0,
            self.latest_buffered_ms,
            self.latest_revision,
            self.feed_count,
            self.emit_count,
            chars
        );
    }

    fn audio_secs(&self) -> f64 {
        self.streamed_samples as f64 / 16_000.0
    }

    fn compute_secs(&self) -> f64 {
        self.stream_compute_elapsed.as_secs_f64()
    }
}

fn real_time_factor(audio_secs: f64, compute_secs: f64) -> f64 {
    if compute_secs > 0.0 {
        audio_secs / compute_secs
    } else {
        0.0
    }
}

fn normalize_cjk_language(language: &str) -> &str {
    match language {
        "zh-Hans" | "zh-Hant" => "zh",
        other => other,
    }
}

/// Resolve the persisted language intent into the language a specific model can
/// use without writing the coerced value back to settings.
#[allow(dead_code)]
fn effective_language_for_model(
    settings: &AppSettings,
    model_manager: &ModelManager,
    model_id: &str,
) -> String {
    effective_language_for_intent(&settings.selected_language, model_manager, model_id)
}

fn effective_language_for_intent(
    language_intent: &str,
    model_manager: &ModelManager,
    model_id: &str,
) -> String {
    match model_manager.get_model_info(model_id) {
        Some(info) => crate::managers::model::effective_language(
            language_intent,
            &info.supported_languages,
            info.supports_language_detection,
        ),
        None => language_intent.to_string(),
    }
}

struct TranscribeCppRunPlan {
    task: Task,
    language: Option<String>,
    target_language: Option<String>,
}

/// Build the transcribe-cpp language/task options shared by batch and live
/// streaming paths.
fn transcribe_cpp_run_plan(
    translate_to_english: bool,
    effective_language: &str,
    model_languages: &[String],
    model_supports_translate: bool,
) -> TranscribeCppRunPlan {
    let requested_language = match effective_language {
        "auto" => None,
        other => Some(normalize_cjk_language(other).to_string()),
    };
    // Only pass a language the loaded model actually advertises (per
    // capabilities().languages); otherwise auto-detect rather than failing with
    // UNSUPPORTED_LANGUAGE. Language-agnostic models report an empty list, so
    // they always stay on auto.
    let language = requested_language.filter(|lang| model_languages.iter().any(|l| l == lang));
    let (task, target_language) = cpp_translation_task(
        translate_to_english,
        model_supports_translate,
        language.as_deref(),
    );

    TranscribeCppRunPlan {
        task,
        language,
        target_language,
    }
}

fn active_words(settings: &AppSettings, is_meeting_chunk: bool) -> &[String] {
    #[cfg(feature = "meetings")]
    if is_meeting_chunk {
        return &settings.meeting_custom_words;
    }
    let _ = is_meeting_chunk;
    &settings.custom_words
}

fn whisper_words_extension(words: &[String], model_is_whisper: bool) -> Option<RunExtension> {
    if words.is_empty() || !model_is_whisper {
        None
    } else {
        Some(RunExtension::Whisper(WhisperRunOptions {
            initial_prompt: Some(words.join(", ")),
            ..Default::default()
        }))
    }
}

// ponytail: ceiling = a panic anywhere in post-processing pastes the raw transcript, so fillers
// stay in and no take-back is made; no word is lost, and the INFO line names the step so the bug
// can be fixed.
fn raw_on_panic(step: &'static str, raw: String, f: impl FnOnce(&str) -> String) -> String {
    match catch_unwind(AssertUnwindSafe(|| f(&raw))) {
        Ok(out) => out,
        Err(_) => {
            info!("post-processing: {step} panicked; pasting the raw transcript");
            raw
        }
    }
}

pub(crate) fn apply_words_unless_prompted(
    raw: String,
    words: &[String],
    threshold: f64,
    already_prompted: bool,
) -> String {
    if !words.is_empty() && !already_prompted {
        raw_on_panic("apply_custom_words", raw, |text| {
            apply_custom_words(text, words, threshold)
        })
    } else {
        raw
    }
}

pub(crate) fn post_process_transcription_text(
    raw: String,
    settings: &AppSettings,
    custom_words_already_prompted: bool,
) -> String {
    raw_on_panic("post_process_transcription_text", raw, |text| {
        let corrected = apply_words_unless_prompted(
            text.to_string(),
            &settings.custom_words,
            settings.word_correction_threshold,
            custom_words_already_prompted,
        );

        let filler_lang = crate::audio_toolkit::text::resolve_filler_language(
            &settings.selected_language,
            None,
            &settings.app_language,
        );

        crate::audio_toolkit::text::filter_transcription_output_with_policy(
            &corrected,
            filler_lang,
            &settings.custom_filler_words,
            settings.filler_word_removal_enabled,
            true,
        )
    })
}

/// Decide a transcribe-cpp run's task + translation target from settings.
///
/// "Translate to English" only fires where the model advertises translation.
/// Unlike transcribe-rs (which forces the target to English itself when its
/// `translate` flag is set), transcribe-cpp requires an explicit
/// `target_language`: a null target defaults to the *source*, so a non-English
/// source silently becomes e.g. es→es and Canary rejects the unadvertised pair.
/// An English source is skipped entirely — en→en is not a real translation, and
/// it's reachable by default since auto-detect-less models coerce intent to "en".
///
/// Returns `(task, target_language)` ready to drop into `RunOptions`.
fn cpp_translation_task(
    translate_to_english: bool,
    model_supports_translate: bool,
    source_language: Option<&str>,
) -> (Task, Option<String>) {
    let translate_to_en =
        translate_to_english && model_supports_translate && source_language != Some("en");
    if translate_to_en {
        (Task::Translate, Some("en".to_string()))
    } else {
        (Task::Transcribe, None)
    }
}

/// Drain a stream command channel, ignoring fed audio, until the caller
/// finalizes or cancels. Used when streaming can't actually run (model not
/// loaded / not streaming-capable) so the finalize handshake still completes
/// and the caller falls back to batch transcription.
fn drain_until_finalize(rx: mpsc::Receiver<StreamCmd>) {
    while let Ok(cmd) = rx.recv() {
        match cmd {
            StreamCmd::Feed(_) => {}
            StreamCmd::Finalize(reply) => {
                let _ = reply.send(None);
                break;
            }
            StreamCmd::Cancel => break,
        }
    }
}

/// Initialize the transcribe-cpp native backend once at startup: route native +
/// ggml diagnostics into the `log` facade and register compute backend modules.
/// In a static build (macOS Metal) `init_backends_default` is a harmless no-op;
/// in a `dynamic-backends` build it loads the per-ISA CPU / GPU modules. Must run
/// before the first model load.
pub fn init_transcribe_backend() {
    transcribe_cpp::init_logging();
    match transcribe_cpp::init_backends_default() {
        Ok(()) => {
            let devices = transcribe_cpp::devices();
            info!(
                "transcribe-cpp initialized with {} compute device(s): [{}]",
                devices.len(),
                devices
                    .iter()
                    .map(|d| format!("{} ({})", d.name, d.kind))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
        }
        Err(e) => warn!("Failed to initialize transcribe-cpp backends: {}", e),
    }
}

/// Human-readable list of the transcribe-cpp compute devices registered at
/// startup, for the `--list-devices` flag. The reported `index` is the
/// value to pass to `--device-index`. Backends must be initialized first
/// (see [`init_transcribe_backend`]).
pub fn describe_compute_devices() -> Vec<String> {
    transcribe_cpp::devices()
        .into_iter()
        .map(|d| {
            let idx = d
                .index
                .map(|i| i.to_string())
                .unwrap_or_else(|| "-".to_string());
            let name = if d.description.is_empty() {
                d.name
            } else {
                d.description
            };
            let vram_mb = d.memory_total / (1024 * 1024);
            format!(
                "index={} kind={} name={} vram={}MB",
                idx, d.kind, name, vram_mb
            )
        })
        .collect()
}

/// Resolve a `--list-devices` registry index to the (backend, gpu_device) pair
/// for a transcribe-cpp model load (the `--device-index` flag). The
/// backend is set explicitly from the device's kind, so there's no "index 0 =
/// auto" ambiguity. Errors if the index isn't a registered, loadable device.
fn resolve_device_index(index: usize) -> Result<(Backend, i32)> {
    let device = transcribe_cpp::devices()
        .into_iter()
        .find(|d| d.index == Some(index))
        .ok_or_else(|| {
            anyhow::anyhow!("No compute device with index {index} (see --list-devices)")
        })?;
    let backend = match device.kind.as_str() {
        "cpu" => Backend::Cpu,
        "metal" => Backend::Metal,
        "cuda" => Backend::Cuda,
        "vulkan" => Backend::Vulkan,
        other => {
            return Err(anyhow::anyhow!(
                "Device index {index} has kind '{other}', which cannot host a model"
            ))
        }
    };
    // gpu_device is a registry index used only by GPU backends; CPU ignores it.
    let gpu_device = if matches!(backend, Backend::Cpu) {
        0
    } else {
        index as i32
    };
    Ok((backend, gpu_device))
}

/// Map Coco Voice's whisper accelerator setting to a transcribe-cpp [`Backend`].
///
/// `Auto` lets the library pick the best device (with CPU fallback). `Cpu` forces
/// strict CPU. `Gpu` requests the platform GPU backend, but only if a device for
/// it is actually registered — otherwise it falls back to `Auto` so the load
/// never fails outright on a machine without that GPU backend.
fn select_transcribe_backend(setting: TranscribeAcceleratorSetting) -> Backend {
    match setting {
        TranscribeAcceleratorSetting::Cpu => Backend::Cpu,
        TranscribeAcceleratorSetting::Auto => Backend::Auto,
        TranscribeAcceleratorSetting::Gpu => {
            #[cfg(target_os = "macos")]
            let candidates = [Backend::Metal];
            #[cfg(not(target_os = "macos"))]
            let candidates = [Backend::Cuda, Backend::Vulkan];

            match candidates
                .into_iter()
                .find(|&b| transcribe_cpp::backend_available(b))
            {
                Some(b) => b,
                None => {
                    warn!("No GPU backend available for transcribe.cpp; falling back to Auto");
                    Backend::Auto
                }
            }
        }
    }
}

/// Resolve the user's stored GPU device choice into a [`ModelOptions::gpu_device`]
/// registry index for the next model load.
///
/// Settings store a registry index into [`transcribe_cpp::devices`] (`-1` is the
/// UI's auto/CPU sentinel); transcribe-cpp treats `0` as "auto / first match" and
/// rejects an out-of-range or non-GPU index. So an explicit selection is honored
/// only when the user chose the GPU accelerator and the stored index still
/// resolves to a registered GPU device — otherwise fall back to `0` so a stale
/// selection can never fail the load.
fn resolve_gpu_device(setting: TranscribeAcceleratorSetting, gpu_device: i32) -> i32 {
    if setting != TranscribeAcceleratorSetting::Gpu || gpu_device <= 0 {
        return 0;
    }
    let still_valid = transcribe_cpp::devices()
        .iter()
        .any(|d| d.index == Some(gpu_device as usize) && d.kind != "cpu" && d.kind != "accel");
    if still_valid {
        gpu_device
    } else {
        warn!(
            "Stored transcribe GPU device index {} is no longer available; using auto",
            gpu_device
        );
        0
    }
}

/// Apply the user's ORT accelerator preference to the transcribe-rs global.
/// Called on startup and before loading a model.
///
/// The transcribe.cpp (whisper-family) backend is no longer set here: it is
/// chosen at model-load time from [`select_transcribe_backend`], so changing the
/// accelerator only needs a model reload (see `reload_model_on_next_use`).
pub fn apply_accelerator_settings<R: tauri::Runtime>(app: &tauri::AppHandle<R>) {
    use transcribe_rs::accel;

    let settings = get_settings(app);

    info!(
        "transcribe.cpp accelerator preference: {:?} (applied on next model load)",
        settings.transcribe_accelerator
    );

    let ort_pref = match settings.ort_accelerator {
        OrtAcceleratorSetting::Auto => accel::OrtAccelerator::Auto,
        OrtAcceleratorSetting::Cpu => accel::OrtAccelerator::CpuOnly,
        OrtAcceleratorSetting::Cuda => accel::OrtAccelerator::Cuda,
        OrtAcceleratorSetting::DirectMl => accel::OrtAccelerator::DirectMl,
        OrtAcceleratorSetting::Rocm => accel::OrtAccelerator::Rocm,
    };
    accel::set_ort_accelerator(ort_pref);
    info!("ORT accelerator set to: {}", ort_pref);
}

#[derive(Serialize, Clone, Debug, Type)]
pub struct GpuDeviceOption {
    pub id: i32,
    pub name: String,
    pub total_vram_mb: usize,
}

static GPU_DEVICES: OnceLock<Vec<GpuDeviceOption>> = OnceLock::new();

fn cached_gpu_devices() -> &'static [GpuDeviceOption] {
    // GPU compute devices transcribe-cpp registered at startup. `id` is the
    // device's registry index (`Device::index`, not a re-counted position) so it
    // feeds straight back as `ModelOptions::gpu_device` (see `resolve_gpu_device`).
    // `total_vram_mb` is the backend-reported capacity, 0 when unreported (some
    // Metal/Vulkan drivers).
    GPU_DEVICES.get_or_init(|| {
        transcribe_cpp::devices()
            .into_iter()
            .filter(|d| d.kind != "cpu" && d.kind != "accel")
            .map(|d| GpuDeviceOption {
                id: d.index.unwrap_or(0) as i32,
                name: if d.description.is_empty() {
                    d.name
                } else {
                    d.description
                },
                total_vram_mb: (d.memory_total / (1024 * 1024)) as usize,
            })
            .collect()
    })
}

#[derive(Serialize, Clone, Debug, Type)]
pub struct AvailableAccelerators {
    pub transcribe: Vec<String>,
    pub ort: Vec<String>,
    pub gpu_devices: Vec<GpuDeviceOption>,
}

/// Return which accelerators are compiled into this build.
pub fn get_available_accelerators() -> AvailableAccelerators {
    use transcribe_rs::accel::OrtAccelerator;

    let ort_options: Vec<String> = OrtAccelerator::available()
        .into_iter()
        .map(|a| a.to_string())
        .collect();

    let transcribe_options = vec!["auto".to_string(), "cpu".to_string(), "gpu".to_string()];

    AvailableAccelerators {
        transcribe: transcribe_options,
        ort: ort_options,
        gpu_devices: cached_gpu_devices().to_vec(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn languages(codes: &[&str]) -> Vec<String> {
        codes.iter().map(|code| (*code).to_string()).collect()
    }

    #[test]
    fn poll_until_waits_for_condition_and_gives_up() {
        let mut calls = 0;
        let ready = poll_until(Duration::from_secs(5), Duration::from_millis(1), || {
            calls += 1;
            calls >= 3
        });
        assert!(ready);
        assert_eq!(calls, 3);
        assert!(!poll_until(
            Duration::from_millis(20),
            Duration::from_millis(5),
            || false
        ));
    }

    #[test]
    fn engine_availability_distinguishes_leased_from_unloaded() {
        assert_eq!(engine_availability(true, false), EngineAvailability::Ready);
        assert_eq!(engine_availability(true, true), EngineAvailability::Ready);
        assert_eq!(
            engine_availability(false, true),
            EngineAvailability::LeasedToStream
        );
        assert_eq!(
            engine_availability(false, false),
            EngineAvailability::NotLoaded
        );
    }

    #[test]
    fn transcribe_cpp_run_plan_maps_chinese_variants() {
        let plan = transcribe_cpp_run_plan(false, "zh-Hant", &languages(&["zh"]), true);

        assert!(matches!(plan.task, Task::Transcribe));
        assert_eq!(plan.language.as_deref(), Some("zh"));
        assert_eq!(plan.target_language, None);
    }

    #[test]
    fn loading_guard_clears_flag_when_load_panics() {
        let flag = Arc::new(Mutex::new(true));
        let condvar = Arc::new(Condvar::new());
        let guard = LoadingGuard {
            is_loading: flag.clone(),
            loading_condvar: condvar,
        };

        let result = catch_unwind(AssertUnwindSafe(move || {
            let _loading_guard = guard;
            panic!("model loader panicked");
        }));

        assert!(result.is_err());
        assert!(!*flag.lock().unwrap());
    }

    #[test]
    fn transcribe_cpp_run_plan_skips_english_translation() {
        let plan = transcribe_cpp_run_plan(true, "en", &languages(&["en", "es"]), true);

        assert!(matches!(plan.task, Task::Transcribe));
        assert_eq!(plan.language.as_deref(), Some("en"));
        assert_eq!(plan.target_language, None);
    }

    #[test]
    fn transcribe_cpp_run_plan_translates_supported_non_english() {
        let plan = transcribe_cpp_run_plan(true, "es", &languages(&["en", "es"]), true);

        assert!(matches!(plan.task, Task::Translate));
        assert_eq!(plan.language.as_deref(), Some("es"));
        assert_eq!(plan.target_language.as_deref(), Some("en"));
    }

    #[test]
    fn transcribe_cpp_run_plan_requires_model_translation_support() {
        let plan = transcribe_cpp_run_plan(true, "es", &languages(&["en", "es"]), false);

        assert!(matches!(plan.task, Task::Transcribe));
        assert_eq!(plan.language.as_deref(), Some("es"));
        assert_eq!(plan.target_language, None);
    }

    /// Simulated in-flight meeting chunk: takes the meeting lock and reports
    /// once it holds it. The returned sender releases the lock when a message
    /// arrives or when the sender is dropped.
    #[cfg(feature = "meetings")]
    fn hold_meeting_lock(
        tm: &TranscriptionManager<tauri::test::MockRuntime>,
        hold: Option<Duration>,
    ) -> (mpsc::Sender<()>, thread::JoinHandle<()>, mpsc::Receiver<()>) {
        let chunk_lock = Arc::clone(&tm.meeting_lock);
        let (locked_tx, locked_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        let chunk = thread::spawn(move || {
            let _guard = chunk_lock.lock().unwrap_or_else(|err| err.into_inner());
            let _ = locked_tx.send(());
            match hold {
                Some(hold) => thread::sleep(hold),
                None => {
                    let _ = release_rx.recv_timeout(Duration::from_secs(30));
                }
            }
        });
        (release_tx, chunk, locked_rx)
    }

    /// A dictation take queued behind a whole meeting chunk must stop waiting
    /// once the user cancels, and must not touch the engine afterwards.
    #[cfg(feature = "meetings")]
    #[test]
    fn dictation_waits_for_chunk_then_cancel_discards() {
        let app = tauri::test::mock_builder()
            .plugin(tauri_plugin_store::Builder::default().build())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let tm = Arc::new(TranscriptionManager::new_for_test(app.handle().clone()));
        tm.install_fake_engine("handy-computer/parakeet-tdt-0.6b-v3-gguf");

        // The chunk holds the meeting lock until told to release it, so the
        // take can never get a turn in the meantime.
        let (release_tx, chunk, locked_rx) = hold_meeting_lock(&tm, None);
        locked_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("the simulated meeting chunk never took the lock");

        let cancelled = Arc::new(AtomicBool::new(false));
        let take_cancelled = Arc::clone(&cancelled);
        let take_tm = Arc::clone(&tm);
        let (done_tx, done_rx) = mpsc::channel();
        let take = thread::spawn(move || {
            let result = take_tm
                .transcribe_with_meeting_lock_unless(vec![0.25_f32; 16_000], &|| {
                    take_cancelled.load(Ordering::Acquire)
                });
            let _ = done_tx.send(result);
        });

        thread::sleep(Duration::from_millis(100));
        cancelled.store(true, Ordering::Release);

        let result = match done_rx.recv_timeout(Duration::from_secs(1)) {
            Ok(result) => result,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                panic!("the cancelled take was still waiting on the meeting lock after 1 s")
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                panic!("the take thread died before reporting")
            }
        };
        let chunk_still_held = !chunk.is_finished();

        // Release before asserting so a failed assertion cannot hang the chunk.
        let _ = release_tx.send(());
        chunk.join().expect("the chunk thread panicked");
        take.join().expect("the take thread panicked");

        assert!(
            chunk_still_held,
            "the chunk released the lock before the take gave up"
        );
        let err = result.expect_err("a cancelled take must not return text");
        assert!(
            err.downcast_ref::<TranscriptionCancelled>().is_some(),
            "unexpected error: {err:?}"
        );
        assert_eq!(
            tm.fake_seq.load(Ordering::SeqCst),
            0,
            "the cancelled take ran the engine"
        );
    }

    /// A take queued behind a meeting chunk that is not cancelled must wait
    /// with no deadline and return text once the chunk releases the lock.
    #[cfg(feature = "meetings")]
    #[test]
    fn dictation_waits_for_chunk_when_not_cancelled() {
        let app = tauri::test::mock_builder()
            .plugin(tauri_plugin_store::Builder::default().build())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let tm = Arc::new(TranscriptionManager::new_for_test(app.handle().clone()));
        tm.install_fake_engine("handy-computer/parakeet-tdt-0.6b-v3-gguf");

        let (release_tx, chunk, locked_rx) =
            hold_meeting_lock(&tm, Some(Duration::from_millis(300)));
        locked_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("the simulated meeting chunk never took the lock");

        let take_tm = Arc::clone(&tm);
        let (done_tx, done_rx) = mpsc::channel();
        let take = thread::spawn(move || {
            let started = Instant::now();
            let result =
                take_tm.transcribe_with_meeting_lock_unless(vec![0.25_f32; 16_000], &|| false);
            let _ = done_tx.send((started.elapsed(), result));
        });

        let (waited, result) = match done_rx.recv_timeout(Duration::from_secs(5)) {
            Ok(reported) => reported,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                panic!("the uncancelled take never got the meeting lock")
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                panic!("the take thread died before reporting")
            }
        };

        let _ = release_tx.send(());
        chunk.join().expect("the chunk thread panicked");
        take.join().expect("the take thread panicked");

        let text = result.expect("an uncancelled take must never fail for waiting");
        assert!(!text.is_empty(), "the take returned no text");
        assert!(
            waited >= Duration::from_millis(250),
            "the take did not wait for the chunk, waited {waited:?}"
        );
    }

    /// A take that is cancelled before it gets the meeting lock gives up instead of transcribing.
    #[cfg(feature = "meetings")]
    #[test]
    fn dictation_cancelled_before_the_lock_does_not_transcribe() {
        let app = tauri::test::mock_builder()
            .plugin(tauri_plugin_store::Builder::default().build())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let tm = Arc::new(TranscriptionManager::new_for_test(app.handle().clone()));
        tm.install_fake_engine("handy-computer/parakeet-tdt-0.6b-v3-gguf");

        // The meeting lock is free: the take gets it at once, then must give
        // up because the user already cancelled.
        let result = tm.transcribe_with_meeting_lock_unless(vec![0.25_f32; 16_000], &|| true);
        let err = result.expect_err("a take cancelled before the lock still transcribed");
        assert!(
            err.downcast_ref::<TranscriptionCancelled>().is_some(),
            "unexpected error: {err:?}"
        );
        assert!(
            tm.is_engine_available(),
            "the engine was not left available for the next take"
        );
    }

    /// A take cancelled while it waits for a stream to hand the engine back gives up as cancelled.
    #[cfg(feature = "meetings")]
    #[test]
    fn dictation_cancelled_during_the_lease_wait_gives_up() {
        use std::sync::atomic::AtomicUsize;

        let app = tauri::test::mock_builder()
            .plugin(tauri_plugin_store::Builder::default().build())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let tm = Arc::new(TranscriptionManager::new_for_test(app.handle().clone()));
        // A simulated stream holds the engine; the meeting lock stays free.
        tm.lease_engine_for_test("handy-computer/parakeet-tdt-0.6b-v3-gguf");

        // Call 1: post-lock check; call 2: first poll inside lease wait;
        // call 3+: cancel lands inside the lease wait (or post-wait check) with no wall-clock race.
        let calls = AtomicUsize::new(0);
        let result = tm.transcribe_with_meeting_lock_unless(vec![0.25_f32; 16_000], &|| {
            calls.fetch_add(1, Ordering::SeqCst) + 1 >= 3
        });

        let err = result.expect_err("a take cancelled during the lease wait still transcribed");
        assert!(
            err.downcast_ref::<TranscriptionCancelled>().is_some(),
            "unexpected error: {err:?}"
        );
        assert!(
            calls.load(Ordering::SeqCst) >= 3,
            "cancel signal must fire inside the lease wait (got {} calls)",
            calls.load(Ordering::SeqCst)
        );

        tm.release_engine_lease_for_test("handy-computer/parakeet-tdt-0.6b-v3-gguf");
        assert!(
            tm.is_engine_available(),
            "the engine was not left available for the next take"
        );
    }

    #[cfg(feature = "meetings")]
    #[test]
    fn uncancelled_cancel_aware_wait_acquires_engine_once_stream_lease_releases() {
        use std::sync::atomic::AtomicUsize;

        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let tm = Arc::new(TranscriptionManager::new_for_test(app.handle().clone()));
        tm.lease_engine_for_test("handy-computer/parakeet-tdt-0.6b-v3-gguf");

        // ponytail: ceiling = preemption > 100 ms between poll_until setting its deadline and its first deadline check on the test thread (no cross-thread ordering); upgrade path = injectable clock if that ever flakes.
        let calls = AtomicUsize::new(0);
        let result = tm.transcribe_with_meeting_lock_unless(vec![0.25_f32; 16_000], &|| {
            if calls.fetch_add(1, Ordering::SeqCst) + 1 == 2 {
                tm.release_engine_lease_for_test("handy-computer/parakeet-tdt-0.6b-v3-gguf");
            }
            false
        });

        if let Err(err) = result {
            assert!(
                err.downcast_ref::<TranscriptionCancelled>().is_none()
                    && err.downcast_ref::<EngineLeased>().is_none(),
                "uncancelled take should pass the stream lease gate, got: {err:?}"
            );
        }
        assert!(
            calls.load(Ordering::SeqCst) >= 2,
            "lease release must fire inside the lease wait (got {} calls)",
            calls.load(Ordering::SeqCst)
        );
        assert!(tm.is_engine_available());
    }

    #[test]
    fn f_a3_raw_on_panic_forced_panic_returns_raw_verbatim() {
        let raw = "Send it to Sam before 5pm.".to_string();
        let out = raw_on_panic("post_process_transcription_text", raw.clone(), |_| {
            panic!("forced")
        });
        assert_eq!(out, raw);
    }

    #[test]
    fn f_a3_apply_words_unless_prompted_multibyte_no_panic() {
        let out =
            apply_words_unless_prompted("\u{201C}Sam said hi".into(), &["Sam".into()], 0.18, false);
        assert_eq!(out, "\u{201C}Sam said hi");
    }

    /// VMC-v2.2-N1: `MeetingLoadPendingGuard` must clear `meeting_load_pending`
    /// under `is_loading` and wake waiters even if the loader thread panics.
    #[cfg(feature = "meetings")]
    #[test]
    fn meeting_load_pending_guard_clears_flag_on_panic() {
        let pending = Arc::new(AtomicBool::new(true));
        let is_loading = Arc::new(Mutex::new(false));
        let condvar = Arc::new(Condvar::new());
        let guard = MeetingLoadPendingGuard {
            meeting_load_pending: Arc::clone(&pending),
            is_loading: Arc::clone(&is_loading),
            loading_condvar: Arc::clone(&condvar),
        };

        let result = catch_unwind(AssertUnwindSafe(move || {
            let _pending_guard = guard;
            panic!("simulated panic in meeting loader thread");
        }));

        assert!(result.is_err());
        assert!(
            !pending.load(Ordering::Acquire),
            "MeetingLoadPendingGuard must clear meeting_load_pending on unwind"
        );
    }

    #[cfg(feature = "meetings")]
    struct ResetMeetingActive;

    #[cfg(feature = "meetings")]
    impl Drop for ResetMeetingActive {
        fn drop(&mut self) {
            crate::managers::meetings::set_meeting_active(false);
        }
    }

    /// T-mc2 (M-c1, manager part): on `new_for_test` with no engine loaded,
    /// `start_meeting_model_load(id, pinned)` has `is_loading` true when it returns,
    /// performs exactly one load call for the pinned id, writes the warn line once,
    /// and clears both `is_loading` and `meeting_load_pending` afterwards.
    #[cfg(feature = "meetings")]
    #[test]
    fn t_mc2_manager_cold_start_loads_once_logs_warn_and_clears_flags() {
        let _lock = crate::managers::meetings::test_lock();
        let _reset_active = ResetMeetingActive;
        let app = tauri::test::mock_builder()
            .plugin(tauri_plugin_store::Builder::default().build())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let tm = TranscriptionManager::new_for_test(app.handle().clone());
        let pinned = "handy-computer/parakeet-ultra-gguf/parakeet-ultra-Q8_0.gguf";
        tm.pin_meeting_model(pinned);

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel::<()>();
        *tm.test_meeting_load_enter_hook.lock().unwrap() = Some(Box::new(move || {
            let _ = entered_tx.send(());
            let _ = release_rx.recv_timeout(Duration::from_secs(5));
        }));

        tm.start_meeting_model_load(42, pinned);
        assert!(
            tm.is_loading_now(),
            "is_loading must be true when start_meeting_model_load returns"
        );
        assert!(
            tm.is_meeting_load_pending(),
            "meeting_load_pending must be true while cold-start load runs"
        );

        entered_rx
            .recv_timeout(Duration::from_secs(2))
            .expect("meeting loader thread should enter run_meeting_load");
        let _ = release_tx.send(());

        let settled = poll_until(Duration::from_secs(5), Duration::from_millis(5), || {
            !tm.is_loading_now() && !tm.is_meeting_load_pending()
        });
        assert!(
            settled,
            "is_loading and meeting_load_pending must both clear after load finishes"
        );

        let calls = tm.test_meeting_load_calls.lock().unwrap().clone();
        assert_eq!(calls, vec![pinned.to_string()]);

        let logs = tm.test_meeting_load_logs.lock().unwrap().clone();
        assert_eq!(
            logs.len(),
            1,
            "expected exactly one warn log, got: {logs:?}"
        );
        assert!(
            logs[0].starts_with(&format!("meeting 42 model {pinned} failed to load:")),
            "unexpected warn log format: {}",
            logs[0]
        );
    }

    /// T-mc3 (M-c1): when a different model is loaded and a meeting pins another one,
    /// `start_meeting_model_load` takes path (ii) with exactly one load call for the
    /// pinned id, while dictation's `initiate_model_load` still makes zero kickoffs.
    #[cfg(feature = "meetings")]
    #[test]
    fn t_mc3_different_model_loaded_takes_swap_path_and_dictation_is_noop() {
        let _lock = crate::managers::meetings::test_lock();
        let app = tauri::test::mock_builder()
            .plugin(tauri_plugin_store::Builder::default().build())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let tm = TranscriptionManager::new_for_test(app.handle().clone());
        let dictation_model = "handy-computer/voxtral-mini-gguf";
        let meeting_model = "handy-computer/parakeet-ultra-gguf/parakeet-ultra-Q8_0.gguf";
        tm.install_fake_engine(dictation_model);
        tm.pin_meeting_model(meeting_model);

        DICTATION_LOAD_KICKOFFS.store(0, Ordering::SeqCst);
        tm.initiate_model_load();
        assert_eq!(
            DICTATION_LOAD_KICKOFFS.load(Ordering::SeqCst),
            0,
            "dictation initiate_model_load must return early while a meeting is pinned"
        );

        tm.start_meeting_model_load(7, meeting_model);
        let settled = poll_until(Duration::from_secs(5), Duration::from_millis(5), || {
            !tm.is_loading_now() && !tm.is_meeting_load_pending()
        });
        assert!(settled, "swap-path meeting load must settle cleanly");

        let calls = tm.test_meeting_load_calls.lock().unwrap().clone();
        assert_eq!(calls, vec![meeting_model.to_string()]);
        assert_eq!(
            DICTATION_LOAD_KICKOFFS.load(Ordering::SeqCst),
            0,
            "dictation kickoffs must remain zero during a pinned meeting"
        );
        tm.clear_meeting_pin();
    }

    #[cfg(feature = "meetings")]
    #[test]
    fn stopping_wakes_a_meeting_chunk_waiting_for_model_load() {
        let _lock = crate::managers::meetings::test_lock();
        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        let tm = TranscriptionManager::new_for_test(app.handle().clone());
        let loading = tm.try_start_loading().unwrap();
        let (sent, result) = mpsc::channel();
        std::thread::scope(|scope| {
            let tm = &tm;
            scope.spawn(move || {
                let transcribed = tm
                    .transcribe_for_caller_timed(vec![0.5; 160], true)
                    .map(|t| t.text);
                let _ = sent.send(transcribed);
            });
            assert!(result.recv_timeout(Duration::from_millis(20)).is_err());
            tm.begin_meeting_stop(Duration::from_millis(30));
            let completed = result.recv_timeout(Duration::from_secs(1));
            drop(loading);
            assert_eq!(
                completed.unwrap().unwrap_err().to_string(),
                "meeting stop deadline reached while waiting for transcription"
            );
        });
    }

    /// T-mc7 (M-c1, F3): meeting load behavior when another load (`LoadingGuard`)
    /// is already running, plus already-loaded and pin-cleared subcases and
    /// confirmation that dictation never waits on `meeting_load_pending`.
    #[cfg(feature = "meetings")]
    #[test]
    fn t_mc7_meeting_load_while_another_load_is_in_flight() {
        let _lock = crate::managers::meetings::test_lock();
        let _reset_active = ResetMeetingActive;
        let pinned = "handy-computer/parakeet-ultra-gguf/parakeet-ultra-Q8_0.gguf";

        // Case 1: held guard -> start_meeting_model_load returns immediately with
        // meeting_load_pending set -> meeting chunk waits while guard lives ->
        // guard drops -> exactly one load call runs for pinned -> chunk returns after it.
        {
            let app = tauri::test::mock_builder()
                .plugin(tauri_plugin_store::Builder::default().build())
                .build(tauri::test::mock_context(tauri::test::noop_assets()))
                .expect("mock app");
            let tm = Arc::new(TranscriptionManager::new_for_test(app.handle().clone()));
            tm.pin_meeting_model(pinned);

            let held_guard = tm
                .try_start_loading()
                .expect("acquire simulated in-flight dictation/switch LoadingGuard");

            // Structural proof that start_meeting_model_load does not block: this thread
            // still holds `held_guard`, so a blocking call could never return.
            tm.start_meeting_model_load(101, pinned);
            assert!(
                tm.is_loading_now(),
                "held load guard must remain active when start_meeting_model_load returns"
            );
            assert!(tm.is_meeting_load_pending());

            let (load_entered_tx, load_entered_rx) = mpsc::channel();
            let (load_release_tx, load_release_rx) = mpsc::channel::<()>();
            *tm.test_meeting_load_enter_hook.lock().unwrap() = Some(Box::new(move || {
                let _ = load_entered_tx.send(());
                let _ = load_release_rx.recv_timeout(Duration::from_secs(5));
            }));

            let chunk_tm = Arc::clone(&tm);
            let (chunk_done_tx, chunk_done_rx) = mpsc::channel();
            let chunk_thread = thread::spawn(move || {
                let res = chunk_tm.transcribe_meeting_chunk(vec![0.1_f32; 160]);
                let _ = chunk_done_tx.send(res);
            });

            // Chunk must remain blocked while the held LoadingGuard lives.
            assert!(
                chunk_done_rx
                    .recv_timeout(Duration::from_millis(60))
                    .is_err(),
                "meeting chunk must wait while the held load guard is alive"
            );

            // Drop the held guard -> queued meeting load starts and pauses on our hook.
            drop(held_guard);
            load_entered_rx
                .recv_timeout(Duration::from_secs(2))
                .expect("queued meeting load must start once held guard drops");

            // Chunk must STILL be waiting while the meeting load itself runs.
            assert!(
                chunk_done_rx
                    .recv_timeout(Duration::from_millis(60))
                    .is_err(),
                "meeting chunk must wait until the meeting load finishes"
            );

            // Release the meeting load -> chunk wakes and returns only afterwards.
            let _ = load_release_tx.send(());
            let _chunk_res = chunk_done_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("meeting chunk must return after meeting load finishes");
            chunk_thread.join().unwrap();

            assert!(poll_until(
                Duration::from_secs(5),
                Duration::from_millis(5),
                || !tm.is_loading_now() && !tm.is_meeting_load_pending()
            ));
            assert_eq!(
                tm.test_meeting_load_calls.lock().unwrap().clone(),
                vec![pinned.to_string()]
            );
            tm.clear_meeting_pin();
        }

        // Case 2: held load installs the pinned model before dropping -> zero meeting
        // load calls, info log says `already`, and meeting chunk succeeds.
        {
            let app = tauri::test::mock_builder()
                .plugin(tauri_plugin_store::Builder::default().build())
                .build(tauri::test::mock_context(tauri::test::noop_assets()))
                .expect("mock app");
            let tm = Arc::new(TranscriptionManager::new_for_test(app.handle().clone()));
            tm.pin_meeting_model(pinned);

            let held_guard = tm.try_start_loading().expect("acquire held guard");
            tm.start_meeting_model_load(102, pinned);
            assert!(tm.is_meeting_load_pending());

            // Simulate the in-flight load finishing with the pinned model already loaded.
            tm.install_fake_engine(pinned);
            drop(held_guard);

            assert!(poll_until(
                Duration::from_secs(5),
                Duration::from_millis(5),
                || !tm.is_loading_now() && !tm.is_meeting_load_pending()
            ));
            assert!(
                tm.test_meeting_load_calls.lock().unwrap().is_empty(),
                "zero meeting load calls when held load already loaded the pinned model"
            );
            let logs = tm.test_meeting_load_logs.lock().unwrap().clone();
            assert_eq!(
                logs,
                vec![format!(
                    "meeting 102 model {pinned} loaded in 0 ms (already)"
                )]
            );
            tm.clear_meeting_pin();
        }

        // Case 3: meeting pin cleared while waiting -> zero load calls,
        // `meeting_load_pending` clears, and waiting chunk is woken.
        {
            let app = tauri::test::mock_builder()
                .plugin(tauri_plugin_store::Builder::default().build())
                .build(tauri::test::mock_context(tauri::test::noop_assets()))
                .expect("mock app");
            let tm = Arc::new(TranscriptionManager::new_for_test(app.handle().clone()));
            tm.pin_meeting_model(pinned);

            let held_guard = tm.try_start_loading().expect("acquire held guard");
            tm.start_meeting_model_load(103, pinned);
            assert!(tm.is_meeting_load_pending());

            let chunk_tm = Arc::clone(&tm);
            let (chunk_done_tx, chunk_done_rx) = mpsc::channel();
            let chunk_thread = thread::spawn(move || {
                let res = chunk_tm.transcribe_meeting_chunk(vec![0.1_f32; 160]);
                let _ = chunk_done_tx.send(res);
            });

            // Meeting ends before the held guard drops.
            tm.clear_meeting_pin();
            drop(held_guard);

            let _chunk_res = chunk_done_rx
                .recv_timeout(Duration::from_secs(5))
                .expect("waiting chunk must be woken when pin is cleared");
            chunk_thread.join().unwrap();

            assert!(poll_until(
                Duration::from_secs(5),
                Duration::from_millis(5),
                || !tm.is_loading_now() && !tm.is_meeting_load_pending()
            ));
            assert!(
                tm.test_meeting_load_calls.lock().unwrap().is_empty(),
                "zero load calls when meeting pin was cleared before wait ended"
            );
        }

        // Case 4: dictation (`is_meeting_chunk == false`) never waits on `meeting_load_pending`.
        {
            let app = tauri::test::mock_builder()
                .plugin(tauri_plugin_store::Builder::default().build())
                .build(tauri::test::mock_context(tauri::test::noop_assets()))
                .expect("mock app");
            let tm = TranscriptionManager::new_for_test(app.handle().clone());
            tm.install_fake_engine(pinned);
            {
                let _g = tm.is_loading.lock().unwrap();
                tm.meeting_load_pending.store(true, Ordering::Release);
            }
            assert!(tm.should_wait_for_meeting_load(true));
            assert!(!tm.should_wait_for_meeting_load(false));

            // Structural proof that dictation does not wait on `meeting_load_pending`:
            // nothing clears the flag until below on this thread, so waiting on the
            // condvar would block instead of returning `Ok` while the flag is still true.
            let res = tm.transcribe(vec![0.1_f32; 160]);
            assert!(
                tm.is_meeting_load_pending(),
                "meeting_load_pending must still be set when dictation returns"
            );
            assert!(
                res.is_ok(),
                "dictation should succeed without waiting on meeting_load_pending: {res:?}"
            );

            let _g = tm.is_loading.lock().unwrap();
            tm.meeting_load_pending.store(false, Ordering::Release);
            tm.loading_condvar.notify_all();
        }
    }
}

impl<R: tauri::Runtime> Drop for TranscriptionManager<R> {
    fn drop(&mut self) {
        // Skip shutdown unless this is the very last clone. TranscriptionManager
        // is cloned by initiate_model_load() and the watcher thread — those
        // clones dropping must not kill the watcher. The watcher thread holds
        // its own clone, so engine's strong_count is always >= 2 while the
        // watcher is alive. When it reaches 1, only this instance remains
        // and we can safely shut down.
        if Arc::strong_count(&self.engine) > 1 {
            return;
        }

        // Signal the watcher thread to shutdown
        self.shutdown_signal.store(true, Ordering::Relaxed);

        // Wait for the thread to finish gracefully.
        // Use match instead of unwrap to avoid panicking if the mutex is
        // poisoned — a panic inside Drop calls abort().
        let mut guard = match self.watcher_handle.lock() {
            Ok(g) => g,
            Err(e) => {
                warn!("Recovered poisoned watcher_handle mutex during TranscriptionManager drop — a panic occurred earlier this session");
                e.into_inner()
            }
        };
        if let Some(handle) = guard.take() {
            if let Err(e) = handle.join() {
                warn!("Failed to join idle watcher thread: {:?}", e);
            } else {
                debug!("Idle watcher thread joined successfully");
            }
        }
    }
}

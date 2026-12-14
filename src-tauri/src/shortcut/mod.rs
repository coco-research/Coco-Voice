//! Keyboard shortcut management module
//!
//! This module provides a unified interface for keyboard shortcuts with
//! multiple backend implementations:
//!
//! - `tauri`: Uses Tauri's built-in global-shortcut plugin
//! - `coco_keys`: Uses the handy-keys library for more control
//!
//! The active implementation is determined by the `keyboard_implementation`
//! setting and can be changed at runtime.

pub mod coco_keys;
mod handler;
mod tauri_impl;

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, OnceLock, PoisonError};

use log::{error, info, warn};
use serde::{Deserialize, Serialize};
use specta::Type;
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_autostart::ManagerExt;

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
use crate::settings::APPLE_INTELLIGENCE_DEFAULT_MODEL_ID;
use crate::settings::{
    self, get_settings, AutoSubmitKey, ClipboardHandling, KeyboardImplementation, LLMPrompt,
    OverlayPosition, OverlayStyle, PasteMethod, ShortcutBinding, SoundTheme, Theme, TypingTool,
    APPLE_INTELLIGENCE_PROVIDER_ID,
};
use crate::tray;

// Note: Commands are accessed via shortcut::coco_keys:: in lib.rs

/// Runs `job` on a single background worker, in submission order. The cancel
/// shortcut is registered and unregistered off the caller's thread (the hotkey
/// thread must not block on the manager), but as independent tasks they could
/// run out of order and leave the combo grabbed after the take ended.
#[cfg_attr(target_os = "linux", allow(dead_code))]
fn run_ordered(job: impl FnOnce() + Send + 'static) {
    use std::sync::{mpsc, OnceLock};

    static QUEUE: OnceLock<mpsc::Sender<Box<dyn FnOnce() + Send>>> = OnceLock::new();
    let queue = QUEUE.get_or_init(|| {
        let (tx, rx) = mpsc::channel::<Box<dyn FnOnce() + Send>>();
        std::thread::spawn(move || {
            for job in rx {
                // A panicking job must not end the worker for the rest of the process.
                if let Err(panic) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job)) {
                    error!("Shortcut worker job panicked: {:?}", panic);
                }
            }
        });
        tx
    });
    if queue.send(Box::new(job)).is_err() {
        error!("Shortcut worker stopped; dropping job");
    }
}

/// Initialize shortcuts using the configured implementation.
///
/// `initialized` is false when any binding failed to register. Callers leave
/// the shortcut set uninitialized in that case so a later call can try again.
pub fn init_shortcuts(app: &AppHandle) -> ShortcutInit {
    let user_settings = settings::load_or_create_app_settings(app);

    let failures = match user_settings.keyboard_implementation {
        KeyboardImplementation::Tauri => tauri_impl::init_shortcuts(app),
        KeyboardImplementation::CocoVoiceKeys => match coco_keys::init_shortcuts(app) {
            Ok(failures) => failures,
            Err(e) => {
                error!("Failed to initialize handy-keys shortcuts: {}", e);
                // Fall back to Tauri implementation and persist this fallback
                warn!("Falling back to Tauri global shortcut implementation and saving fallback to settings");

                // Update settings to persist the fallback so we don't retry CocoVoiceKeys on next launch
                settings::update_settings(app, |s| {
                    s.keyboard_implementation = KeyboardImplementation::Tauri;
                });

                tauri_impl::init_shortcuts(app)
            }
        },
    };

    ShortcutInit::from_failures(failures)
}

/// Register the cancel shortcut (called when recording starts)
pub fn register_cancel_shortcut(app: &AppHandle) {
    let settings = get_settings(app);
    match settings.keyboard_implementation {
        KeyboardImplementation::Tauri => tauri_impl::register_cancel_shortcut(app),
        KeyboardImplementation::CocoVoiceKeys => coco_keys::register_cancel_shortcut(app),
    }
}

/// Unregister the cancel shortcut (called when recording stops)
pub fn unregister_cancel_shortcut(app: &AppHandle) {
    let settings = get_settings(app);
    match settings.keyboard_implementation {
        KeyboardImplementation::Tauri => tauri_impl::unregister_cancel_shortcut(app),
        KeyboardImplementation::CocoVoiceKeys => coco_keys::unregister_cancel_shortcut(app),
    }
}

/// Register a shortcut using the appropriate implementation
pub fn register_shortcut(app: &AppHandle, binding: ShortcutBinding) -> Result<(), String> {
    let id = binding.id.clone();
    let settings = get_settings(app);
    let result = match settings.keyboard_implementation {
        KeyboardImplementation::Tauri => tauri_impl::register_shortcut(app, binding),
        KeyboardImplementation::CocoVoiceKeys => coco_keys::register_shortcut(app, binding),
    };
    if result.is_ok() {
        note_shortcut_registered(&id);
    }
    result
}

/// Unregister a shortcut using the appropriate implementation
pub fn unregister_shortcut(app: &AppHandle, binding: ShortcutBinding) -> Result<(), String> {
    let id = binding.id.clone();
    let settings = get_settings(app);
    let result = match settings.keyboard_implementation {
        KeyboardImplementation::Tauri => tauri_impl::unregister_shortcut(app, binding),
        KeyboardImplementation::CocoVoiceKeys => coco_keys::unregister_shortcut(app, binding),
    };
    if result.is_ok() {
        forget_shortcut_registered(&id);
    }
    result
}

/// Why a binding failed, so the notice can say something a person can act on.
///
/// Serialized lowercase (`taken`, `rejected`, `permission`, `other`) for the frontend.
/// `error` stays the backend text for the log.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ShortcutFailureCause {
    /// Another registration already holds this binding.
    Taken,
    /// The binding is not a shortcut this backend can register.
    Rejected,
    /// Accessibility permission has not been granted yet.
    Permission,
    /// A transient or unrecognized failure.
    Other,
}

impl ShortcutFailureCause {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Taken => "taken",
            Self::Rejected => "rejected",
            Self::Permission => "permission",
            Self::Other => "other",
        }
    }
}

/// In-memory outcome of the most recent shortcut registration pass.
/// Never persisted so each app launch tries again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Registration {
    NotTried,
    Failed { cause: ShortcutFailureCause },
    Ok,
}

impl Registration {
    pub fn from_failures(failures: &[ShortcutFailure]) -> Self {
        match failures.first() {
            Some(first) => Self::Failed { cause: first.cause },
            None => Self::Ok,
        }
    }

    pub fn should_skip_init(self) -> bool {
        matches!(self, Self::Ok)
    }

    pub fn failure_cause_str(self) -> Option<&'static str> {
        match self {
            Self::Failed { cause } => Some(cause.as_str()),
            Self::NotTried | Self::Ok => None,
        }
    }
}

/// Managed app state holding the current [`Registration`] in memory.
pub struct ShortcutRegistration(pub Mutex<Registration>);

impl Default for ShortcutRegistration {
    fn default() -> Self {
        Self(Mutex::new(Registration::NotTried))
    }
}

pub fn current_registration<R: tauri::Runtime>(app: &AppHandle<R>) -> Registration {
    app.try_state::<ShortcutRegistration>()
        .map(|state| *state.0.lock().unwrap_or_else(PoisonError::into_inner))
        .unwrap_or(Registration::NotTried)
}

pub fn set_registration<R: tauri::Runtime>(app: &AppHandle<R>, next: Registration) {
    if let Some(state) = app.try_state::<ShortcutRegistration>() {
        *state.0.lock().unwrap_or_else(PoisonError::into_inner) = next;
    } else {
        app.manage(ShortcutRegistration(Mutex::new(next)));
    }
}

/// One binding the init loop tried to register and could not.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShortcutFailure {
    pub id: String,
    pub binding: String,
    pub error: String,
    pub cause: ShortcutFailureCause,
}

/// Map a backend error's Display text onto a [`ShortcutFailureCause`].
///
/// Markers are the fixed wording of the `global-hotkey` 0.7.0 and `handy-keys`
/// 0.3.4 error enums. Collision text (`already registered`, or `exists`) is
/// Taken. Parse and unsupported-key text is Rejected. Anything else is Other.
fn classify_shortcut_error(message: &str) -> ShortcutFailureCause {
    let message = message.to_ascii_lowercase();
    if message.contains("already registered") || message.contains("exists") {
        return ShortcutFailureCause::Taken;
    }
    // Fixed phrases from those enums' `#[error]` attributes, lowercased.
    const REJECTED: &[&str] = &[
        "as a valid hotkey code",
        "unexpected empty token while parsing hotkey",
        "unexpected hotkey string format",
        "as a valid key for hotkey",
        "found empty token while parsing hotkey",
        "invalid hotkey format",
        "hotkey cannot be empty",
        "unknown key",
        "unknown modifier",
    ];
    if REJECTED.iter().any(|marker| message.contains(marker)) {
        ShortcutFailureCause::Rejected
    } else {
        ShortcutFailureCause::Other
    }
}

/// Result of an init pass. `initialized` is true only when nothing failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShortcutInit {
    pub failures: Vec<ShortcutFailure>,
    pub initialized: bool,
}

impl ShortcutInit {
    fn from_failures(failures: Vec<ShortcutFailure>) -> Self {
        let initialized = failures.is_empty();
        Self {
            failures,
            initialized,
        }
    }
}

/// A binding the init loop might register. Skips are decided by
/// [`collect_shortcut_failures`], not by the registrar.
struct ShortcutCandidate {
    id: String,
    binding: String,
}

/// Asks whether a binding id is already held, and registers one that is not.
///
/// Tests supply a fake. Production uses [`SettingsRegistrar`], which calls the
/// existing register helper and remembers ids that returned `Ok`.
trait ShortcutRegistrar {
    fn is_registered(&self, id: &str) -> bool;
    fn register(&mut self, id: &str, binding: &str) -> Result<(), String>;
}

/// Ids the register helper accepted in this process. A retry skips them so
/// "already in use" is not reported as a new failure.
fn registered_shortcut_ids() -> &'static Mutex<HashSet<String>> {
    static IDS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    IDS.get_or_init(|| Mutex::new(HashSet::new()))
}

fn shortcut_already_registered(id: &str) -> bool {
    registered_shortcut_ids()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .contains(id)
}

fn note_shortcut_registered(id: &str) {
    registered_shortcut_ids()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(id.to_string());
}

fn forget_shortcut_registered(id: &str) {
    registered_shortcut_ids()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(id);
}

fn clear_registered_shortcuts() {
    registered_shortcut_ids()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clear();
}

fn shortcut_intentionally_skipped(
    id: &str,
    binding: &str,
    iterative_correction_enabled: bool,
) -> bool {
    if binding.trim().is_empty() {
        return true;
    }
    // The correction shortcut stays unregistered until the feature is on.
    id == "correction" && !iterative_correction_enabled
}

/// Register the candidates that should be active and collect the ones that failed.
///
/// An empty binding, and the correction shortcut while iterative correction is
/// off, are skipped. They are not failures. A binding this registrar already
/// holds is left in place so a retry does not report it as failed.
fn collect_shortcut_failures(
    candidates: &[ShortcutCandidate],
    iterative_correction_enabled: bool,
    registrar: &mut dyn ShortcutRegistrar,
) -> ShortcutInit {
    let mut failures = Vec::new();
    for candidate in candidates {
        if shortcut_intentionally_skipped(
            &candidate.id,
            &candidate.binding,
            iterative_correction_enabled,
        ) {
            continue;
        }
        if registrar.is_registered(&candidate.id) {
            continue;
        }
        if let Err(error) = registrar.register(&candidate.id, &candidate.binding) {
            let cause = classify_shortcut_error(&error);
            failures.push(ShortcutFailure {
                id: candidate.id.clone(),
                binding: candidate.binding.clone(),
                error,
                cause,
            });
        }
    }
    ShortcutInit::from_failures(failures)
}

struct SettingsRegistrar<'a> {
    app: &'a AppHandle,
    bindings: HashMap<String, ShortcutBinding>,
}

impl ShortcutRegistrar for SettingsRegistrar<'_> {
    fn is_registered(&self, id: &str) -> bool {
        shortcut_already_registered(id)
    }

    fn register(&mut self, id: &str, binding: &str) -> Result<(), String> {
        let Some(mut stored) = self.bindings.get(id).cloned() else {
            return Err(format!("No shortcut binding for '{id}'"));
        };
        stored.current_binding = binding.to_string();
        register_shortcut(self.app, stored)
    }
}

/// Active shortcut candidates and their resolved bindings from settings.
fn active_shortcut_candidates_from_settings(
    settings: &settings::AppSettings,
) -> (Vec<ShortcutCandidate>, HashMap<String, ShortcutBinding>) {
    let defaults = settings::get_default_settings().bindings;
    let mut candidates = Vec::new();
    let mut bindings = HashMap::new();

    for (id, default_binding) in defaults {
        // Cancel is registered only while a recording is in progress.
        if id == "cancel" {
            continue;
        }
        if id == "transcribe_with_post_process" && !settings.post_process_enabled {
            continue;
        }
        // No meeting shortcut while the beta switch is off, even if a key was
        // assigned earlier.
        #[cfg(feature = "meetings")]
        if id == "meeting" && !settings.meetings_enabled {
            continue;
        }
        let binding = settings
            .bindings
            .get(&id)
            .cloned()
            .unwrap_or(default_binding);
        candidates.push(ShortcutCandidate {
            id: id.clone(),
            binding: binding.current_binding.clone(),
        });
        bindings.insert(id, binding);
    }

    (candidates, bindings)
}

/// Active shortcut candidates that should be registered right now, filtered
/// to omit intentionally skipped bindings (empty bindings and disabled
/// iterative correction).
fn active_shortcut_candidates<R: tauri::Runtime>(app: &AppHandle<R>) -> Vec<ShortcutCandidate> {
    let settings = settings::get_settings(app);
    let (candidates, _) = active_shortcut_candidates_from_settings(&settings);
    candidates
        .into_iter()
        .filter(|candidate| {
            !shortcut_intentionally_skipped(
                &candidate.id,
                &candidate.binding,
                settings.iterative_correction_enabled,
            )
        })
        .collect()
}

/// Build one [`ShortcutFailure`] per active binding when the hotkey manager
/// itself fails to start.
pub(crate) fn start_failures<R: tauri::Runtime>(
    app: &AppHandle<R>,
    cause: ShortcutFailureCause,
    error: &str,
) -> Vec<ShortcutFailure> {
    active_shortcut_candidates(app)
        .into_iter()
        .map(|candidate| ShortcutFailure {
            id: candidate.id,
            binding: candidate.binding,
            error: error.to_string(),
            cause,
        })
        .collect()
}

/// Bindings the active settings say should be registered right now.
fn register_active_shortcuts(app: &AppHandle) -> Vec<ShortcutFailure> {
    let settings = settings::load_or_create_app_settings(app);
    let (candidates, bindings) = active_shortcut_candidates_from_settings(&settings);

    let mut registrar = SettingsRegistrar { app, bindings };
    collect_shortcut_failures(
        &candidates,
        settings.iterative_correction_enabled,
        &mut registrar,
    )
    .failures
}

pub fn emit_shortcut_registration_failures<R: tauri::Runtime>(
    app: &AppHandle<R>,
    failures: &[ShortcutFailure],
) {
    if failures.is_empty() {
        return;
    }
    let _ = app.emit("shortcut-registration-failed", failures);
}

pub fn emit_shortcuts_registered<R: tauri::Runtime>(app: &AppHandle<R>) {
    let _ = app.emit("shortcuts-registered", ());
}

fn record_switch_registration<R: tauri::Runtime>(app: &AppHandle<R>, failures: &[ShortcutFailure]) {
    let next = Registration::from_failures(failures);
    set_registration(app, next);
    if next == Registration::Ok {
        emit_shortcuts_registered(app);
    } else {
        emit_shortcut_registration_failures(app, failures);
    }
}

// ============================================================================
// Binding Management Commands
// ============================================================================

#[derive(Serialize, Type)]
pub struct BindingResponse {
    success: bool,
    binding: Option<ShortcutBinding>,
    error: Option<String>,
}

/// The response for a binding id that is in neither the stored settings nor the defaults.
fn binding_not_found(id: &str) -> BindingResponse {
    let error_msg = format!("Binding with id '{}' not found in defaults", id);
    warn!("binding error: {}", error_msg);
    BindingResponse {
        success: false,
        binding: None,
        error: Some(error_msg),
    }
}

#[cfg(test)]
mod binding_not_found_tests {
    use super::*;

    #[test]
    fn unknown_binding_id_returns_not_found_instead_of_panicking() {
        let response = binding_not_found("missing");
        assert!(!response.success);
        assert!(response.binding.is_none());
        assert_eq!(
            response.error.as_deref(),
            Some("Binding with id 'missing' not found in defaults")
        );
    }
}

/// Replaces the registration of `old` with `new`. If registering `new` fails,
/// `old` is registered again so the user is never left without a working hotkey.
fn swap_registration<B>(
    old: &B,
    new: &B,
    unregister: impl Fn(&B) -> Result<(), String>,
    register: impl Fn(&B) -> Result<(), String>,
) -> Result<(), String> {
    // The old binding may already be unregistered (suspended while editing).
    let old_was_registered = match unregister(old) {
        Ok(()) => true,
        Err(e) => {
            error!("Failed to unregister old shortcut: {}", e);
            false
        }
    };
    register(new).map_err(|e| {
        // Best effort. If `old` could not be unregistered it may still be active,
        // so a failed restore then says nothing about the hotkey being lost.
        match register(old) {
            Ok(()) => e,
            Err(restore_err) if old_was_registered => {
                warn!("Could not restore the previous shortcut: {}", restore_err);
                format!("{e} (the previous shortcut could not be restored: {restore_err})")
            }
            Err(_) => e,
        }
    })
}

#[tauri::command]
#[specta::specta]
pub fn change_binding(
    app: AppHandle,
    id: String,
    binding: String,
) -> Result<BindingResponse, String> {
    // Reject empty bindings — every shortcut should have a value
    if binding.trim().is_empty() {
        return Err("Binding cannot be empty".to_string());
    }

    let settings = settings::get_settings(&app);

    // Get the binding to modify, or create it from defaults if it doesn't exist
    let binding_to_modify = match settings.bindings.get(&id) {
        Some(binding) => binding.clone(),
        None => {
            // Try to get the default binding for this id
            let default_settings = settings::get_default_settings();
            match default_settings.bindings.get(&id) {
                Some(default_binding) => {
                    warn!(
                        "Binding '{}' not found in settings, creating from defaults",
                        id
                    );
                    default_binding.clone()
                }
                None => return Ok(binding_not_found(&id)),
            }
        }
    };

    // If this is the cancel binding, just update the settings and return
    // It's managed dynamically, so we don't register/unregister here
    if id == "cancel" {
        if let Some(mut b) = settings.bindings.get(&id).cloned() {
            b.current_binding = binding;
            let saved = b.clone();
            settings::update_settings(&app, |s| {
                s.bindings.insert(id.clone(), saved);
            });
            return Ok(BindingResponse {
                success: true,
                binding: Some(b.clone()),
                error: None,
            });
        }
    }

    // Validate the new shortcut first, so a rejected combo leaves the old
    // hotkey registered.
    if let Err(e) = validate_shortcut_for_implementation(&binding, settings.keyboard_implementation)
    {
        warn!("change_binding validation error: {}", e);
        return Err(e);
    }

    // Create an updated binding
    let mut updated_binding = binding_to_modify.clone();
    updated_binding.current_binding = binding;

    // Swap the registration; if the new combo fails, the old one is put back.
    if let Err(e) = swap_registration(
        &binding_to_modify,
        &updated_binding,
        |b| unregister_shortcut(&app, b.clone()),
        |b| register_shortcut(&app, b.clone()),
    ) {
        let error_msg = format!("Failed to register shortcut: {}", e);
        error!("change_binding error: {}", error_msg);
        return Ok(BindingResponse {
            success: false,
            binding: None,
            error: Some(error_msg),
        });
    }

    // Re-read and save under the settings lock so a concurrent write to
    // another setting is not overwritten by this call's earlier snapshot.
    let saved = updated_binding.clone();
    settings::update_settings(&app, |s| {
        s.bindings.insert(id, saved);
    });

    // Return the updated binding
    Ok(BindingResponse {
        success: true,
        binding: Some(updated_binding),
        error: None,
    })
}

#[tauri::command]
#[specta::specta]
pub fn reset_binding(app: AppHandle, id: String) -> Result<BindingResponse, String> {
    match settings::get_stored_binding(&app, &id) {
        Some(binding) => change_binding(app, id, binding.default_binding),
        None => Ok(binding_not_found(&id)),
    }
}

/// Temporarily unregister a binding while the user is editing it in the UI.
/// This avoids firing the action while keys are being recorded.
#[tauri::command]
#[specta::specta]
pub fn suspend_binding(app: AppHandle, id: String) -> Result<(), String> {
    if let Some(b) = settings::get_bindings(&app).get(&id).cloned() {
        if let Err(e) = unregister_shortcut(&app, b) {
            error!("suspend_binding error for id '{}': {}", id, e);
            return Err(e);
        }
    }
    Ok(())
}

/// Re-register the binding after the user has finished editing.
#[tauri::command]
#[specta::specta]
pub fn resume_binding(app: AppHandle, id: String) -> Result<(), String> {
    if let Some(b) = settings::get_bindings(&app).get(&id).cloned() {
        if let Err(e) = register_shortcut(&app, b) {
            error!("resume_binding error for id '{}': {}", id, e);
            return Err(e);
        }
    }
    Ok(())
}

// ============================================================================
// Keyboard Implementation Switching
// ============================================================================

/// Result of changing keyboard implementation
#[derive(Serialize, Type)]
pub struct ImplementationChangeResult {
    pub success: bool,
    /// List of binding IDs that were reset to defaults due to incompatibility
    pub reset_bindings: Vec<String>,
}

/// Change the keyboard implementation with runtime switching.
/// This will unregister all shortcuts from the old implementation,
/// validate shortcuts for the new implementation (resetting invalid ones to defaults),
/// and register them with the new implementation.
#[tauri::command]
#[specta::specta]
pub fn change_keyboard_implementation_setting(
    app: AppHandle,
    implementation: String,
) -> Result<ImplementationChangeResult, String> {
    let current_settings = settings::get_settings(&app);
    let current_impl = current_settings.keyboard_implementation;
    let new_impl = parse_keyboard_implementation(&implementation);

    // If same implementation, nothing to do
    if current_impl == new_impl {
        return Ok(ImplementationChangeResult {
            success: true,
            reset_bindings: vec![],
        });
    }

    info!(
        "Switching keyboard implementation from {:?} to {:?}",
        current_impl, new_impl
    );

    // Unregister all shortcuts from the current implementation
    unregister_all_shortcuts(&app, current_impl);

    // Re-read under the lock. Shortcut init below is slow and must not run
    // while the settings lock is held (it is also not reentrant).
    settings::update_settings(&app, |s| s.keyboard_implementation = new_impl);

    // Initialize new implementation if needed (CocoVoiceKeys needs state)
    if new_impl == KeyboardImplementation::CocoVoiceKeys
        && initialize_handy_keys_with_rollback(&app)?
    {
        // Shortcuts already registered during init
        return Ok(ImplementationChangeResult {
            success: true,
            reset_bindings: vec![],
        });
    }

    // Register all shortcuts with new implementation, resetting invalid ones
    let reset_bindings = register_all_shortcuts_for_implementation(&app, new_impl);

    // Emit event to notify frontend of the change
    let _ = app.emit(
        "settings-changed",
        serde_json::json!({
            "setting": "keyboard_implementation",
            "value": implementation,
            "reset_bindings": reset_bindings
        }),
    );

    info!("Keyboard implementation switched to {:?}", new_impl);

    Ok(ImplementationChangeResult {
        success: true,
        reset_bindings,
    })
}

/// Get the current keyboard implementation
#[tauri::command]
#[specta::specta]
pub fn get_keyboard_implementation(app: AppHandle) -> String {
    let settings = settings::get_settings(&app);
    match settings.keyboard_implementation {
        KeyboardImplementation::Tauri => "tauri".to_string(),
        KeyboardImplementation::CocoVoiceKeys => "coco_keys".to_string(),
    }
}

// ============================================================================
// Validation Helpers
// ============================================================================

/// Validate a shortcut for a specific implementation
fn validate_shortcut_for_implementation(
    raw: &str,
    implementation: KeyboardImplementation,
) -> Result<(), String> {
    match implementation {
        KeyboardImplementation::Tauri => tauri_impl::validate_shortcut(raw),
        KeyboardImplementation::CocoVoiceKeys => coco_keys::validate_shortcut(raw),
    }
}

/// Parse a keyboard implementation string into the enum
fn parse_keyboard_implementation(s: &str) -> KeyboardImplementation {
    match s {
        "tauri" => KeyboardImplementation::Tauri,
        // "handy_keys" is a legacy alias for backward compat
        "coco_keys" | "handy_keys" => KeyboardImplementation::CocoVoiceKeys,
        other => {
            warn!(
                "Invalid keyboard implementation '{}', defaulting to tauri",
                other
            );
            KeyboardImplementation::Tauri
        }
    }
}

/// Unregister all shortcuts for the current implementation
fn unregister_all_shortcuts(app: &AppHandle, implementation: KeyboardImplementation) {
    // The new backend registers from a clean slate. Ids left in the set would
    // be skipped and never grabbed by the implementation we just switched to.
    clear_registered_shortcuts();
    let bindings = settings::get_bindings(app);

    for (id, binding) in bindings {
        // Skip cancel shortcut as it's dynamically registered
        if id == "cancel" {
            continue;
        }

        let result = match implementation {
            KeyboardImplementation::Tauri => tauri_impl::unregister_shortcut(app, binding),
            KeyboardImplementation::CocoVoiceKeys => coco_keys::unregister_shortcut(app, binding),
        };

        if let Err(e) = result {
            warn!(
                "Failed to unregister shortcut '{}' during switch: {}",
                id, e
            );
        }
    }
}

/// Register all shortcuts for a specific implementation, validating and resetting invalid ones
fn register_all_shortcuts_for_implementation(
    app: &AppHandle,
    implementation: KeyboardImplementation,
) -> Vec<String> {
    let mut reset_bindings = Vec::new();
    let mut reset_values: Vec<(String, ShortcutBinding)> = Vec::new();
    let mut pending: Vec<(String, ShortcutBinding)> = Vec::new();
    let default_bindings = settings::get_default_settings().bindings;
    let current_settings = settings::get_settings(app);

    for (id, default_binding) in &default_bindings {
        // Skip cancel shortcut as it's dynamically registered
        if id == "cancel" {
            continue;
        }

        // Skip post-processing shortcut when the feature is disabled
        if id == "transcribe_with_post_process" && !current_settings.post_process_enabled {
            continue;
        }

        // No meeting shortcut while the beta switch is off.
        #[cfg(feature = "meetings")]
        if id == "meeting" && !current_settings.meetings_enabled {
            continue;
        }

        // Skip the correction shortcut when iterative correction is disabled.
        if id == "correction" && !current_settings.iterative_correction_enabled {
            continue;
        }

        let mut binding = current_settings
            .bindings
            .get(id)
            .cloned()
            .unwrap_or_else(|| default_binding.clone());

        // Skip bindings with no key assigned (e.g. the correction shortcut before
        // the user picks a key): there is nothing to register, and an empty string
        // would only fail validation and get pointlessly "reset" to another empty.
        if binding.current_binding.trim().is_empty() {
            continue;
        }

        // Validate the shortcut for the target implementation
        if let Err(e) =
            validate_shortcut_for_implementation(&binding.current_binding, implementation)
        {
            info!(
                "Shortcut '{}' ({}) is invalid for {:?}: {}. Resetting to default.",
                id, binding.current_binding, implementation, e
            );

            // Reset to default. Registration is slow, so collect the new
            // binding and apply it under the lock after the loop.
            binding.current_binding = default_binding.current_binding.clone();
            reset_values.push((id.clone(), binding.clone()));
            reset_bindings.push(id.clone());
        }

        pending.push((id.clone(), binding));
    }

    // Save settings if any bindings were reset. Re-read and write only the
    // bindings this pass reset, so a concurrent settings change is kept.
    if !reset_bindings.is_empty() {
        settings::update_settings(app, |s| {
            for (id, binding) in reset_values {
                s.bindings.insert(id, binding);
            }
        });
    }

    let correction_enabled = current_settings.iterative_correction_enabled;
    let candidates: Vec<ShortcutCandidate> = pending
        .iter()
        .map(|(id, binding)| ShortcutCandidate {
            id: id.clone(),
            binding: binding.current_binding.clone(),
        })
        .collect();
    let bindings: HashMap<String, ShortcutBinding> = pending.into_iter().collect();
    let mut registrar = SettingsRegistrar { app, bindings };
    let outcome = collect_shortcut_failures(&candidates, correction_enabled, &mut registrar);
    for failure in &outcome.failures {
        error!(
            "Failed to register shortcut '{}' for {:?}: {}",
            failure.id, implementation, failure.error
        );
    }
    emit_shortcut_registration_failures(app, &outcome.failures);

    reset_bindings
}

/// Initialize CocoVoiceKeys if not already initialized, with rollback on failure
fn initialize_handy_keys_with_rollback(app: &AppHandle) -> Result<bool, String> {
    if app.try_state::<coco_keys::CocoVoiceKeysState>().is_some() {
        return Ok(false); // Already initialized, caller should continue
    }

    match coco_keys::init_shortcuts(app) {
        Ok(failures) => {
            // init_shortcuts already registered what it could.
            record_switch_registration(app, &failures);
            Ok(true)
        }
        Err(e) => {
            error!("Failed to initialize CocoVoiceKeys: {}", e);
            // Rollback to Tauri. init_shortcuts runs after the lock is released.
            settings::update_settings(app, |s| {
                s.keyboard_implementation = KeyboardImplementation::Tauri;
            });
            let failures = tauri_impl::init_shortcuts(app);
            emit_shortcut_registration_failures(app, &failures);
            Err(format!(
                "Failed to initialize CocoVoiceKeys: {}. Reverted to Tauri.",
                e
            ))
        }
    }
}

// ============================================================================
// General Settings Commands
// ============================================================================

#[tauri::command]
#[specta::specta]
pub fn change_ptt_setting(app: AppHandle, enabled: bool) -> Result<(), String> {
    settings::update_settings(&app, |s| s.push_to_talk = enabled);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_audio_feedback_setting(app: AppHandle, enabled: bool) -> Result<(), String> {
    settings::update_settings(&app, |s| s.audio_feedback = enabled);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_audio_feedback_volume_setting(app: AppHandle, volume: f32) -> Result<(), String> {
    settings::update_settings(&app, |s| s.audio_feedback_volume = volume);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_sound_theme_setting(app: AppHandle, theme: String) -> Result<(), String> {
    let parsed = match theme.as_str() {
        "marimba" => SoundTheme::Marimba,
        "pop" => SoundTheme::Pop,
        "custom" => SoundTheme::Custom,
        other => {
            warn!("Invalid sound theme '{}', defaulting to marimba", other);
            SoundTheme::Marimba
        }
    };
    settings::update_settings(&app, |s| s.sound_theme = parsed);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_theme_setting(app: AppHandle, theme: String) -> Result<(), String> {
    let parsed = match theme.as_str() {
        "system" => Theme::System,
        "light" => Theme::Light,
        "dark" => Theme::Dark,
        other => {
            warn!("Invalid theme '{}', defaulting to system", other);
            Theme::System
        }
    };
    settings::update_settings(&app, |s| s.theme = parsed);
    #[cfg(target_os = "windows")]
    apply_window_theme(&app, parsed);
    Ok(())
}

/// Applies the appearance setting to the Windows title bar, which CSS
/// `data-theme` cannot reach. `System` clears the override so the window follows
/// Windows. Call this on startup and whenever the setting changes to keep the
/// title bar in sync with the in-app palette.
#[cfg(target_os = "windows")]
pub fn apply_window_theme(app: &AppHandle, theme: Theme) {
    let window_theme = match theme {
        Theme::System => None,
        Theme::Light => Some(tauri::Theme::Light),
        Theme::Dark => Some(tauri::Theme::Dark),
    };
    if let Some(window) = app.get_webview_window("main") {
        if let Err(e) = window.set_theme(window_theme) {
            warn!("Failed to apply window theme: {}", e);
        }
    }
}

#[tauri::command]
#[specta::specta]
pub fn change_translate_to_english_setting(app: AppHandle, enabled: bool) -> Result<(), String> {
    settings::update_settings(&app, |s| s.translate_to_english = enabled);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_selected_language_setting(app: AppHandle, language: String) -> Result<(), String> {
    settings::update_settings(&app, |s| s.selected_language = language);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_double_tap_hands_free_setting(app: AppHandle, enabled: bool) -> Result<(), String> {
    settings::update_settings(&app, |s| {
        s.double_tap_hands_free = enabled;
        s.hands_free_enabled = enabled;
    });

    let _ = app.emit(
        "settings-changed",
        serde_json::json!({
            "setting": "double_tap_hands_free",
            "value": enabled
        }),
    );

    Ok(())
}

#[cfg(feature = "meetings")]
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq, Type)]
pub struct MeetingLanguagePlanView {
    pub language: String,
    pub model_name: Option<String>,
}

#[cfg(feature = "meetings")]
#[tauri::command]
#[specta::specta]
pub fn change_meeting_language_setting(app: AppHandle, language: String) -> Result<(), String> {
    let normalized = crate::meeting_language::normalize_meeting_language(&language);
    settings::update_settings(&app, |s| s.meeting_language = normalized.clone());

    let _ = app.emit(
        "settings-changed",
        serde_json::json!({
            "setting": "meeting_language",
            "value": normalized
        }),
    );

    Ok(())
}

#[cfg(feature = "meetings")]
#[tauri::command]
#[specta::specta]
pub fn set_meeting_language_override_cmd(
    app: AppHandle,
    language: Option<String>,
) -> Result<(), String> {
    if let Some(tm) =
        app.try_state::<std::sync::Arc<crate::managers::transcription::TranscriptionManager>>()
    {
        tm.set_meeting_language_override(language.as_deref());
    }
    Ok(())
}

#[cfg(feature = "meetings")]
#[tauri::command]
#[specta::specta]
pub fn meeting_language_plan(app: AppHandle) -> Result<MeetingLanguagePlanView, String> {
    let language = if let Some(tm) =
        app.try_state::<std::sync::Arc<crate::managers::transcription::TranscriptionManager>>()
    {
        tm.resolved_meeting_language()
    } else {
        let s = settings::get_settings(&app);
        crate::meeting_language::normalize_meeting_language(&s.meeting_language)
    };
    Ok(MeetingLanguagePlanView {
        language,
        model_name: None,
    })
}

#[tauri::command]
#[specta::specta]
pub fn change_overlay_position_setting(app: AppHandle, position: String) -> Result<(), String> {
    let parsed = match position.as_str() {
        // "none" is retired (visibility is overlay_style now); fold legacy callers
        // onto Bottom rather than warn.
        "none" | "bottom" => OverlayPosition::Bottom,
        "top" => OverlayPosition::Top,
        other => {
            warn!("Invalid overlay position '{}', defaulting to bottom", other);
            OverlayPosition::Bottom
        }
    };
    settings::update_settings(&app, |s| s.overlay_position = parsed);

    // Whether the overlay shows at all is owned by overlay_style now; position
    // only ever toggles Top/Bottom, so the enabled cache is untouched here.
    // Update overlay position without recreating window
    crate::utils::update_overlay_position(&app);

    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_overlay_style_setting(app: AppHandle, style: String) -> Result<(), String> {
    let parsed = match style.as_str() {
        "none" => OverlayStyle::None,
        "minimal" => OverlayStyle::Minimal,
        "live" => OverlayStyle::Live,
        other => {
            warn!("Invalid overlay style '{}', defaulting to minimal", other);
            OverlayStyle::Minimal
        }
    };
    settings::update_settings(&app, |s| s.overlay_style = parsed);

    // Keep the cached overlay-enabled flag in sync so emit_levels stops (or
    // resumes) emitting on the next audio callback.
    crate::overlay::update_overlay_enabled_cache(parsed != OverlayStyle::None);

    // Reposition in case the window needs to re-center for the new style.
    crate::utils::update_overlay_position(&app);

    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_debug_mode_setting(app: AppHandle, enabled: bool) -> Result<(), String> {
    settings::update_settings(&app, |s| s.debug_mode = enabled);

    // Keep webview log streaming in sync: the live log viewer only exists in
    // debug mode, so logs are forwarded to the frontend only while it is on.
    crate::WEBVIEW_LOG_STREAMING.store(enabled, std::sync::atomic::Ordering::Relaxed);

    // Emit event to notify frontend of debug mode change
    let _ = app.emit(
        "settings-changed",
        serde_json::json!({
            "setting": "debug_mode",
            "value": enabled
        }),
    );

    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_start_hidden_setting(app: AppHandle, enabled: bool) -> Result<(), String> {
    settings::update_settings(&app, |s| s.start_hidden = enabled);

    // Notify frontend
    let _ = app.emit(
        "settings-changed",
        serde_json::json!({
            "setting": "start_hidden",
            "value": enabled
        }),
    );

    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_autostart_setting(app: AppHandle, enabled: bool) -> Result<(), String> {
    settings::update_settings(&app, |s| s.autostart_enabled = enabled);

    // Apply the autostart setting immediately
    let autostart_manager = app.autolaunch();
    if enabled {
        let _ = autostart_manager.enable();
    } else {
        let _ = autostart_manager.disable();
    }

    // Notify frontend
    let _ = app.emit(
        "settings-changed",
        serde_json::json!({
            "setting": "autostart_enabled",
            "value": enabled
        }),
    );

    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_update_checks_setting(app: AppHandle, enabled: bool) -> Result<(), String> {
    settings::update_settings(&app, |s| s.update_checks_enabled = enabled);

    let _ = app.emit(
        "settings-changed",
        serde_json::json!({
            "setting": "update_checks_enabled",
            "value": enabled
        }),
    );

    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_show_whats_new_on_update_setting(
    app: AppHandle,
    enabled: bool,
) -> Result<(), String> {
    settings::update_settings(&app, |s| s.show_whats_new_on_update = enabled);

    let _ = app.emit(
        "settings-changed",
        serde_json::json!({
            "setting": "show_whats_new_on_update",
            "value": enabled
        }),
    );

    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_whats_new_last_seen_version_setting(
    app: AppHandle,
    version: String,
) -> Result<(), String> {
    let version = version.trim().to_string();
    settings::update_settings(&app, |s| s.whats_new_last_seen_version = version.clone());

    let _ = app.emit(
        "settings-changed",
        serde_json::json!({
            "setting": "whats_new_last_seen_version",
            "value": version
        }),
    );

    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn update_custom_words(app: AppHandle, words: Vec<String>) -> Result<(), String> {
    settings::update_settings(&app, |s| s.custom_words = words);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn update_corrections(
    app: AppHandle,
    corrections: Vec<settings::CorrectionPair>,
) -> Result<(), String> {
    settings::update_settings(&app, |s| s.corrections = corrections);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_word_correction_threshold_setting(
    app: AppHandle,
    threshold: f64,
) -> Result<(), String> {
    settings::update_settings(&app, |s| s.word_correction_threshold = threshold);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_extra_recording_buffer_setting(app: AppHandle, ms: u64) -> Result<(), String> {
    settings::update_settings(&app, |s| s.extra_recording_buffer_ms = ms);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_paste_delay_ms_setting(app: AppHandle, ms: u64) -> Result<(), String> {
    settings::update_settings(&app, |s| s.paste_delay_ms = ms);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_paste_delay_after_ms_setting(app: AppHandle, ms: u64) -> Result<(), String> {
    settings::update_settings(&app, |s| s.paste_delay_after_ms = ms);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_paste_method_setting(app: AppHandle, method: String) -> Result<(), String> {
    let parsed = match method.as_str() {
        "ctrl_v" => PasteMethod::CtrlV,
        "direct" => PasteMethod::Direct,
        "none" => PasteMethod::None,
        "shift_insert" => PasteMethod::ShiftInsert,
        "ctrl_shift_v" => PasteMethod::CtrlShiftV,
        "external_script" => PasteMethod::ExternalScript,
        other => {
            warn!("Invalid paste method '{}', defaulting to ctrl_v", other);
            PasteMethod::CtrlV
        }
    };
    settings::update_settings(&app, |s| s.paste_method = parsed);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn get_available_typing_tools() -> Vec<String> {
    #[cfg(target_os = "linux")]
    {
        crate::clipboard::get_available_typing_tools()
    }
    #[cfg(not(target_os = "linux"))]
    {
        vec!["auto".to_string()]
    }
}

#[tauri::command]
#[specta::specta]
pub fn change_typing_tool_setting(app: AppHandle, tool: String) -> Result<(), String> {
    let parsed = match tool.as_str() {
        "auto" => TypingTool::Auto,
        "wtype" => TypingTool::Wtype,
        "kwtype" => TypingTool::Kwtype,
        "dotool" => TypingTool::Dotool,
        "ydotool" => TypingTool::Ydotool,
        "xdotool" => TypingTool::Xdotool,
        other => {
            warn!("Invalid typing tool '{}', defaulting to auto", other);
            TypingTool::Auto
        }
    };
    settings::update_settings(&app, |s| s.typing_tool = parsed);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_external_script_path_setting(
    app: AppHandle,
    path: Option<String>,
) -> Result<(), String> {
    settings::update_settings(&app, |s| s.external_script_path = path);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_clipboard_handling_setting(app: AppHandle, handling: String) -> Result<(), String> {
    let parsed = match handling.as_str() {
        "dont_modify" => ClipboardHandling::DontModify,
        "copy_to_clipboard" => ClipboardHandling::CopyToClipboard,
        other => {
            warn!(
                "Invalid clipboard handling '{}', defaulting to dont_modify",
                other
            );
            ClipboardHandling::DontModify
        }
    };
    settings::update_settings(&app, |s| {
        s.clipboard_handling = parsed;
        s.clipboard_handling_user_set = true;
        // An explicit choice makes the "now stays on the clipboard" notice moot.
        s.clipboard_default_notice_pending = false;
    });
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn dismiss_clipboard_default_notice(app: AppHandle) -> Result<(), String> {
    settings::update_settings(&app, |s| s.clipboard_default_notice_pending = false);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_auto_submit_setting(app: AppHandle, enabled: bool) -> Result<(), String> {
    settings::update_settings(&app, |s| s.auto_submit = enabled);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_auto_submit_key_setting(app: AppHandle, key: String) -> Result<(), String> {
    let parsed = match key.as_str() {
        "enter" => AutoSubmitKey::Enter,
        "ctrl_enter" => AutoSubmitKey::CtrlEnter,
        "cmd_enter" => AutoSubmitKey::CmdEnter,
        other => {
            warn!("Invalid auto submit key '{}', defaulting to enter", other);
            AutoSubmitKey::Enter
        }
    };
    settings::update_settings(&app, |s| s.auto_submit_key = parsed);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_post_process_enabled_setting(app: AppHandle, enabled: bool) -> Result<(), String> {
    // Hotkey register/unregister reads settings and must run after the lock drops.
    let binding = settings::update_settings(&app, |s| {
        s.post_process_enabled = enabled;
        s.bindings.get("transcribe_with_post_process").cloned()
    });

    // Register or unregister the post-processing shortcut
    if let Some(binding) = binding {
        if enabled {
            let _ = register_shortcut(&app, binding);
        } else {
            let _ = unregister_shortcut(&app, binding);
        }
    }

    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_iterative_correction_setting(app: AppHandle, enabled: bool) -> Result<(), String> {
    // Hotkey register/unregister reads settings and must run after the lock drops.
    let binding = settings::update_settings(&app, |s| {
        s.iterative_correction_enabled = enabled;
        s.bindings.get("correction").cloned()
    });

    // Register or unregister the correction shortcut to match the setting. Only
    // register when a key is actually assigned — the correction binding ships
    // empty, so enabling the feature must not attempt to grab an empty shortcut.
    if let Some(binding) = binding {
        if enabled {
            if !binding.current_binding.trim().is_empty() {
                let _ = register_shortcut(&app, binding);
            }
        } else {
            let _ = unregister_shortcut(&app, binding);
        }
    }

    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_experimental_enabled_setting(app: AppHandle, enabled: bool) -> Result<(), String> {
    settings::update_settings(&app, |s| s.experimental_enabled = enabled);
    Ok(())
}

#[cfg(feature = "meetings")]
fn report_meeting_shortcut_failure<R: tauri::Runtime>(
    app: &AppHandle<R>,
    binding: &ShortcutBinding,
    error: String,
) -> String {
    let failure = ShortcutFailure {
        id: binding.id.clone(),
        binding: binding.current_binding.clone(),
        cause: classify_shortcut_error(&error),
        error,
    };
    // The binding string is the shortcut text. The error repeats that string
    // and nothing else about the keys.
    error!(
        "meeting shortcut '{}' ({}) failed: {}",
        failure.id, failure.binding, failure.error
    );
    emit_shortcut_registration_failures(app, std::slice::from_ref(&failure));
    failure.error
}

#[cfg(feature = "meetings")]
#[tauri::command]
#[specta::specta]
pub fn change_meetings_enabled_setting(app: AppHandle, enabled: bool) -> Result<(), String> {
    // Hotkey register/unregister reads settings and must run after the lock drops.
    let binding = settings::update_settings(&app, |s| {
        s.meetings_enabled = enabled;
        s.bindings.get("meeting").cloned()
    });

    // The meeting shortcut opens the consent dialog only, so there is nothing to
    // register until the user assigns a key. Turning the switch off releases it.
    // An empty binding is not a failure: the default ships with no key.
    if let Some(binding) = binding.filter(|binding| !binding.current_binding.trim().is_empty()) {
        let result = if enabled {
            register_shortcut(&app, binding.clone())
        } else {
            unregister_shortcut(&app, binding.clone())
        };
        if let Err(error) = result {
            settings::update_settings(&app, |s| s.meetings_enabled = !enabled);
            return Err(report_meeting_shortcut_failure(&app, &binding, error));
        }
    }

    tray::update_tray_menu(&app, None);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_post_process_base_url_setting(
    app: AppHandle,
    provider_id: String,
    base_url: String,
) -> Result<(), String> {
    settings::update_settings(&app, |settings| {
        let label = settings
            .post_process_provider(&provider_id)
            .map(|provider| provider.label.clone())
            .ok_or_else(|| format!("Provider '{}' not found", provider_id))?;

        let provider = settings
            .post_process_provider_mut(&provider_id)
            .expect("Provider looked up above must exist");

        if provider.id != "custom" {
            return Err(format!(
                "Provider '{}' does not allow editing the base URL",
                label
            ));
        }

        provider.base_url = base_url;
        Ok(())
    })
}

/// Generic helper to validate provider exists
fn validate_provider_exists(
    settings: &settings::AppSettings,
    provider_id: &str,
) -> Result<(), String> {
    if !settings
        .post_process_providers
        .iter()
        .any(|provider| provider.id == provider_id)
    {
        return Err(format!("Provider '{}' not found", provider_id));
    }
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub async fn change_post_process_api_key_setting(
    app: AppHandle,
    provider_id: String,
    api_key: String,
) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || {
        #[cfg(target_os = "macos")]
        {
            if api_key == crate::secret_store::SAVED_KEY_MASK {
                return Ok(());
            }
            settings::write_post_process_key(&app, &provider_id, &api_key).map_err(str::to_string)
        }
        #[cfg(not(target_os = "macos"))]
        {
            settings::update_settings(&app, |settings| {
                validate_provider_exists(settings, &provider_id)?;
                settings.post_process_api_keys.insert(provider_id, api_key);
                Ok(())
            })
        }
    })
    .await
    .map_err(|_| "settings_save_failed".to_string())?
}

#[tauri::command]
#[specta::specta]
pub fn change_post_process_model_setting(
    app: AppHandle,
    provider_id: String,
    model: String,
) -> Result<(), String> {
    settings::update_settings(&app, |settings| {
        validate_provider_exists(settings, &provider_id)?;
        settings.post_process_models.insert(provider_id, model);
        Ok(())
    })
}

#[tauri::command]
#[specta::specta]
pub fn set_post_process_provider(app: AppHandle, provider_id: String) -> Result<(), String> {
    settings::update_settings(&app, |settings| {
        validate_provider_exists(settings, &provider_id)?;
        settings.post_process_provider_id = provider_id;
        Ok(())
    })
}

#[tauri::command]
#[specta::specta]
pub fn add_post_process_prompt(
    app: AppHandle,
    name: String,
    prompt: String,
) -> Result<LLMPrompt, String> {
    let new_prompt = settings::update_settings(&app, |settings| {
        // Generate unique ID using timestamp and random component
        let id = format!("prompt_{}", chrono::Utc::now().timestamp_millis());

        let new_prompt = LLMPrompt { id, name, prompt };

        settings.post_process_prompts.push(new_prompt.clone());
        new_prompt
    });

    Ok(new_prompt)
}

#[tauri::command]
#[specta::specta]
pub fn update_post_process_prompt(
    app: AppHandle,
    id: String,
    name: String,
    prompt: String,
) -> Result<(), String> {
    settings::update_settings(&app, |settings| {
        if let Some(existing_prompt) = settings
            .post_process_prompts
            .iter_mut()
            .find(|p| p.id == id)
        {
            existing_prompt.name = name;
            existing_prompt.prompt = prompt;
            Ok(())
        } else {
            Err(format!("Prompt with id '{}' not found", id))
        }
    })
}

#[tauri::command]
#[specta::specta]
pub fn delete_post_process_prompt(app: AppHandle, id: String) -> Result<(), String> {
    settings::update_settings(&app, |settings| {
        // Don't allow deleting the last prompt
        if settings.post_process_prompts.len() <= 1 {
            return Err("Cannot delete the last prompt".to_string());
        }

        if !settings.post_process_prompts.iter().any(|p| p.id == id) {
            return Err(format!("Prompt with id '{}' not found", id));
        }

        settings.post_process_prompts.retain(|p| p.id != id);

        // If the deleted prompt was selected, select the first one or None
        if settings.post_process_selected_prompt_id.as_ref() == Some(&id) {
            settings.post_process_selected_prompt_id =
                settings.post_process_prompts.first().map(|p| p.id.clone());
        }

        Ok(())
    })
}

#[tauri::command]
#[specta::specta]
pub async fn fetch_post_process_models(
    app: AppHandle,
    provider_id: String,
) -> Result<Vec<String>, String> {
    let settings = settings::get_settings(&app);

    // Find the provider
    let provider = settings
        .post_process_providers
        .iter()
        .find(|p| p.id == provider_id)
        .ok_or_else(|| format!("Provider '{}' not found", provider_id))?;

    if provider.id == APPLE_INTELLIGENCE_PROVIDER_ID {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        {
            return Ok(vec![APPLE_INTELLIGENCE_DEFAULT_MODEL_ID.to_string()]);
        }

        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        {
            return Err("Apple Intelligence is only available on Apple silicon Macs running macOS 15 or later.".to_string());
        }
    }

    // Local models come from the catalog; there is no endpoint and no API key.
    if provider.id == crate::settings::LOCAL_LLM_PROVIDER_ID {
        return Ok(crate::catalog::local_llm_model_ids());
    }

    // Read the key off the async worker: on macOS this asks the Keychain,
    // which can wait on securityd or an unlock prompt.
    let key_settings = settings.clone();
    let key_provider = provider_id.clone();
    let api_key = tauri::async_runtime::spawn_blocking(move || {
        key_settings.post_process_api_key(&key_provider)
    })
    .await
    .unwrap_or(Err("keychain_read_failed"))
    .map_err(str::to_string)?
    .unwrap_or_default();

    // Skip fetching if no API key for providers that typically need one
    if api_key.trim().is_empty() && provider.id != "custom" {
        return Err(format!(
            "API key is required for {}. Please add an API key to list available models.",
            provider.label
        ));
    }

    crate::llm_client::fetch_models(provider, api_key)
        .await
        .map_err(|error| error.to_string())
}

#[tauri::command]
#[specta::specta]
pub fn set_post_process_selected_prompt(app: AppHandle, id: String) -> Result<(), String> {
    settings::update_settings(&app, |settings| {
        if !settings.post_process_prompts.iter().any(|p| p.id == id) {
            return Err(format!("Prompt with id '{}' not found", id));
        }

        settings.post_process_selected_prompt_id = Some(id);
        Ok(())
    })
}

#[tauri::command]
#[specta::specta]
pub fn change_mute_while_recording_setting(app: AppHandle, enabled: bool) -> Result<(), String> {
    settings::update_settings(&app, |s| s.mute_while_recording = enabled);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_append_trailing_space_setting(app: AppHandle, enabled: bool) -> Result<(), String> {
    settings::update_settings(&app, |s| s.append_trailing_space = enabled);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_lazy_stream_close_setting(app: AppHandle, enabled: bool) -> Result<(), String> {
    settings::update_settings(&app, |s| s.lazy_stream_close = enabled);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_vad_enabled_setting(app: AppHandle, enabled: bool) -> Result<(), String> {
    settings::update_settings(&app, |s| s.vad_enabled = enabled);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_app_language_setting(app: AppHandle, language: String) -> Result<(), String> {
    settings::update_settings(&app, |s| s.app_language = language.clone());

    // Refresh the tray menu with the new language
    tray::update_tray_menu(&app, Some(&language));

    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_show_tray_icon_setting(app: AppHandle, enabled: bool) -> Result<(), String> {
    settings::update_settings(&app, |s| s.show_tray_icon = enabled);

    // Apply change immediately
    tray::set_tray_visibility(&app, enabled);

    Ok(())
}

/// Save one accelerator field, then mark the cached engine stale.
/// The reload flag is set after the settings lock drops. The currently running
/// transcription, if any, keeps its existing engine.
fn save_accelerator_and_reload_next_use(
    app: &AppHandle,
    mutate: impl FnOnce(&mut settings::AppSettings),
) {
    settings::update_settings(app, mutate);

    let tm = app.state::<std::sync::Arc<crate::managers::transcription::TranscriptionManager>>();
    tm.reload_model_on_next_use();
}

#[tauri::command]
#[specta::specta]
pub fn change_transcribe_accelerator_setting(
    app: AppHandle,
    accelerator: settings::TranscribeAcceleratorSetting,
) -> Result<(), String> {
    save_accelerator_and_reload_next_use(&app, |s| s.transcribe_accelerator = accelerator);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_ort_accelerator_setting(
    app: AppHandle,
    accelerator: settings::OrtAcceleratorSetting,
) -> Result<(), String> {
    save_accelerator_and_reload_next_use(&app, |s| s.ort_accelerator = accelerator);
    Ok(())
}

#[tauri::command]
#[specta::specta]
pub fn change_transcribe_gpu_device(app: AppHandle, device: i32) -> Result<(), String> {
    save_accelerator_and_reload_next_use(&app, |s| s.transcribe_gpu_device = device);
    Ok(())
}

/// Return which accelerators and GPU devices are available for this build.
///
/// First-call cost is dominated by enumerating GPU devices through the
/// transcribe.cpp Metal/Vulkan backend, which loads dynamic libraries and
/// probes hardware. Run it on the blocking pool so the webview thread
/// stays responsive — see also the startup pre-warm in `lib.rs`.
#[tauri::command]
#[specta::specta]
pub async fn get_available_accelerators() -> crate::managers::transcription::AvailableAccelerators {
    tauri::async_runtime::spawn_blocking(crate::managers::transcription::get_available_accelerators)
        .await
        .expect("get_available_accelerators panicked")
}

#[cfg(test)]
mod ordered_tests {
    use super::*;
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::Duration;

    #[test]
    fn run_ordered_preserves_submission_order() {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let (done_tx, done_rx) = mpsc::channel();
        for i in 0..200 {
            let seen = Arc::clone(&seen);
            let done_tx = done_tx.clone();
            run_ordered(move || {
                seen.lock().unwrap().push(i);
                if i == 199 {
                    done_tx.send(()).unwrap();
                }
            });
        }
        done_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(*seen.lock().unwrap(), (0..200).collect::<Vec<_>>());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn failed_register_restores_old_binding() {
        let calls = RefCell::new(Vec::new());
        let result = swap_registration(
            &"old",
            &"new",
            |b| {
                calls.borrow_mut().push(format!("unregister {b}"));
                Ok(())
            },
            |b| {
                calls.borrow_mut().push(format!("register {b}"));
                if *b == "new" {
                    Err("rejected".to_string())
                } else {
                    Ok(())
                }
            },
        );
        assert_eq!(result, Err("rejected".to_string()));
        assert_eq!(
            *calls.borrow(),
            ["unregister old", "register new", "register old"]
        );
    }

    #[test]
    fn failed_restore_is_reported() {
        let result = swap_registration(&"old", &"new", |_| Ok(()), |_| Err("busy".to_string()));
        assert_eq!(
            result,
            Err("busy (the previous shortcut could not be restored: busy)".to_string())
        );
    }

    #[test]
    fn successful_swap_does_not_reregister_old() {
        let calls = RefCell::new(Vec::new());
        let result = swap_registration(
            &"old",
            &"new",
            |_| Ok(()),
            |b| {
                calls.borrow_mut().push(*b);
                Ok(())
            },
        );
        assert!(result.is_ok());
        assert_eq!(*calls.borrow(), ["new"]);
    }
}

#[cfg(test)]
mod collect_failure_tests {
    use super::{
        collect_shortcut_failures, ShortcutCandidate, ShortcutFailure, ShortcutFailureCause,
        ShortcutRegistrar,
    };
    use std::collections::HashSet;

    /// A register function the init decision can be driven with.
    /// Calling register for an id already held fails the way the real backends do,
    /// so a retry that forgets to skip shows up as a failure.
    struct FakeRegistrar {
        registered: HashSet<String>,
        fail: HashSet<String>,
    }

    impl ShortcutRegistrar for FakeRegistrar {
        fn is_registered(&self, id: &str) -> bool {
            self.registered.contains(id)
        }

        fn register(&mut self, id: &str, _binding: &str) -> Result<(), String> {
            if self.registered.contains(id) {
                return Err(format!("{id} is already in use"));
            }
            if self.fail.contains(id) {
                return Err(format!("could not register {id}"));
            }
            self.registered.insert(id.to_string());
            Ok(())
        }
    }

    fn candidate(id: &str, binding: &str) -> ShortcutCandidate {
        ShortcutCandidate {
            id: id.to_string(),
            binding: binding.to_string(),
        }
    }

    #[test]
    fn all_succeed_reports_no_failures_and_initialized() {
        let mut registrar = FakeRegistrar {
            registered: HashSet::new(),
            fail: HashSet::new(),
        };
        let candidates = vec![
            candidate("transcribe", "ctrl+space"),
            candidate("paste", "ctrl+shift+v"),
        ];
        let outcome = collect_shortcut_failures(&candidates, true, &mut registrar);
        assert!(outcome.failures.is_empty());
        assert!(outcome.initialized);
        assert!(registrar.registered.contains("transcribe"));
        assert!(registrar.registered.contains("paste"));
    }

    #[test]
    fn one_failure_records_id_binding_and_error_and_is_not_initialized() {
        let mut registrar = FakeRegistrar {
            registered: HashSet::new(),
            fail: HashSet::from(["paste".to_string()]),
        };
        let candidates = vec![
            candidate("transcribe", "ctrl+space"),
            candidate("paste", "ctrl+shift+v"),
        ];
        let outcome = collect_shortcut_failures(&candidates, true, &mut registrar);
        assert!(!outcome.initialized);
        assert_eq!(
            outcome.failures,
            vec![ShortcutFailure {
                id: "paste".to_string(),
                binding: "ctrl+shift+v".to_string(),
                error: "could not register paste".to_string(),
                cause: ShortcutFailureCause::Other,
            }]
        );
        assert!(registrar.registered.contains("transcribe"));
        assert!(!registrar.registered.contains("paste"));
    }

    #[test]
    fn empty_and_disabled_correction_are_not_failures() {
        let mut registrar = FakeRegistrar {
            registered: HashSet::new(),
            fail: HashSet::new(),
        };
        let candidates = vec![
            candidate("transcribe", "  "),
            candidate("correction", "ctrl+shift+c"),
            candidate("paste", "ctrl+shift+v"),
        ];
        let outcome = collect_shortcut_failures(&candidates, false, &mut registrar);
        assert!(outcome.failures.is_empty());
        assert!(outcome.initialized);
        assert_eq!(registrar.registered, HashSet::from(["paste".to_string()]));
    }

    #[test]
    fn retry_after_a_failure_does_not_report_already_registered_bindings() {
        let mut registrar = FakeRegistrar {
            registered: HashSet::new(),
            fail: HashSet::from(["paste".to_string()]),
        };
        let candidates = vec![
            candidate("transcribe", "ctrl+space"),
            candidate("paste", "ctrl+shift+v"),
        ];
        let first = collect_shortcut_failures(&candidates, true, &mut registrar);
        assert_eq!(first.failures.len(), 1);
        assert!(!first.initialized);

        registrar.fail.clear();
        let second = collect_shortcut_failures(&candidates, true, &mut registrar);
        assert!(second.failures.is_empty(), "{:?}", second.failures);
        assert!(second.initialized);
        assert!(registrar.registered.contains("transcribe"));
        assert!(registrar.registered.contains("paste"));
    }
}

#[cfg(test)]
mod classify_shortcut_error_tests {
    use super::{classify_shortcut_error, ShortcutFailureCause};

    /// Display texts copied from the error enums. `{…}` is a sample of the
    /// interpolated value; the fixed wording is the crate's `#[error]` string.
    #[test]
    fn known_display_strings_classify() {
        let cases = [
            (
                // global-hotkey 0.7.0 src/error.rs — AlreadyRegistered
                // #[error("HotKey already registered: {0:?}")]
                "HotKey already registered: HotKey { mods: ALT, key: Space, id: 1 }",
                ShortcutFailureCause::Taken,
            ),
            (
                // handy-keys 0.3.4 src/error.rs — HotkeyAlreadyRegistered
                // #[error("Hotkey already registered: {0}")]
                // manager.rs fills {0} as "{hotkey} (id: {:?})"
                "Hotkey already registered: Opt+Space (id: HotkeyId(1))",
                ShortcutFailureCause::Taken,
            ),
            (
                // global-hotkey 0.7.0 src/error.rs — UnrecognizedHotKeyCode
                "Couldn't recognize \"Fn\" as a valid HotKey Code, if you feel like it should be, please report this to https://github.com/tauri-apps/global-hotkey",
                ShortcutFailureCause::Rejected,
            ),
            (
                // global-hotkey 0.7.0 src/error.rs — EmptyHotKeyToken
                "Unexpected empty token while parsing hotkey: \"ctrl++a\"",
                ShortcutFailureCause::Rejected,
            ),
            (
                // global-hotkey 0.7.0 src/error.rs — UnexpectedHotKeyFormat
                "Unexpected hotkey string format: \"a+ctrl\", a hotkey should have the modifiers first and only contain one main key",
                ShortcutFailureCause::Rejected,
            ),
            (
                // global-hotkey 0.7.0 src/hotkey.rs — HotKeyParseError::UnsupportedKey
                "Couldn't recognize \"Fn\" as a valid key for hotkey, if you feel like it should be, please report this to https://github.com/tauri-apps/muda",
                ShortcutFailureCause::Rejected,
            ),
            (
                // global-hotkey 0.7.0 src/hotkey.rs — HotKeyParseError::EmptyToken
                "Found empty token while parsing hotkey: ctrl++a",
                ShortcutFailureCause::Rejected,
            ),
            (
                // global-hotkey 0.7.0 src/hotkey.rs — HotKeyParseError::InvalidFormat
                "Invalid hotkey format: \"a+ctrl\", an hotkey should have the modifiers first and only one main key, for example: \"Shift + Alt + K\"",
                ShortcutFailureCause::Rejected,
            ),
            (
                // handy-keys 0.3.4 src/error.rs — EmptyHotkey
                "Hotkey cannot be empty (must have at least a key or modifiers)",
                ShortcutFailureCause::Rejected,
            ),
            (
                // handy-keys 0.3.4 src/error.rs — InvalidHotkeyFormat
                // hotkey.rs fills {0} with "Multiple keys specified: already have a key, found '{}'"
                // "already have a key" must stay Rejected, not Taken.
                "Invalid hotkey format: Multiple keys specified: already have a key, found 'B'",
                ShortcutFailureCause::Rejected,
            ),
            (
                // handy-keys 0.3.4 src/error.rs — UnknownKey
                "Unknown key: Fn",
                ShortcutFailureCause::Rejected,
            ),
            (
                // handy-keys 0.3.4 src/error.rs — UnknownModifier
                "Unknown modifier: Foo",
                ShortcutFailureCause::Rejected,
            ),
        ];
        for (message, expected) in cases {
            assert_eq!(classify_shortcut_error(message), expected, "{message}");
        }
    }

    #[test]
    fn exists_wording_is_taken() {
        // Neither enum prints "exists" today. The notice still treats that
        // collision wording as Taken.
        assert_eq!(
            classify_shortcut_error("hotkey already exists"),
            ShortcutFailureCause::Taken
        );
    }

    #[test]
    fn unknown_message_is_other() {
        assert_eq!(
            classify_shortcut_error("the shortcut engine stopped"),
            ShortcutFailureCause::Other
        );
        // AccessibilityNotGranted is a manager start error. init_shortcuts reports
        // it as cause Permission (row F-g), and a register call never returns it.
        assert_eq!(
            classify_shortcut_error(
                "Accessibility permission not granted. Please enable it in System Settings > Privacy & Security > Accessibility"
            ),
            ShortcutFailureCause::Other
        );
        // global-hotkey 0.7.0 src/error.rs — FailedToRegister, FailedToWatchMediaKeyEvent
        assert_eq!(
            classify_shortcut_error(
                "Unable to register hotkey: RegisterEventHotKey failed for Space"
            ),
            ShortcutFailureCause::Other
        );
        assert_eq!(
            classify_shortcut_error("Failed to watch media key event"),
            ShortcutFailureCause::Other
        );
        // handy-keys 0.3.4 src/error.rs — MutexPoisoned
        assert_eq!(
            classify_shortcut_error("Internal error: Mutex poisoned"),
            ShortcutFailureCause::Other
        );
    }

    #[test]
    fn cause_serializes_lowercase() {
        assert_eq!(
            serde_json::to_string(&ShortcutFailureCause::Taken).unwrap(),
            "\"taken\""
        );
        assert_eq!(
            serde_json::to_string(&ShortcutFailureCause::Rejected).unwrap(),
            "\"rejected\""
        );
        assert_eq!(
            serde_json::to_string(&ShortcutFailureCause::Other).unwrap(),
            "\"other\""
        );
    }

    #[cfg(feature = "meetings")]
    #[test]
    fn report_meeting_shortcut_failure_emits_classified_failure_and_returns_error() {
        use std::sync::mpsc;
        use std::time::Duration;
        use tauri::Listener;

        use super::{report_meeting_shortcut_failure, ShortcutBinding, ShortcutFailure};

        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let (tx, rx) = mpsc::channel();
        app.listen("shortcut-registration-failed", move |event| {
            let _ = tx.send(event.payload().to_string());
        });

        let binding = ShortcutBinding {
            id: "meeting".to_string(),
            name: "Meeting".to_string(),
            description: "Open meeting consent".to_string(),
            default_binding: String::new(),
            current_binding: "Opt+M".to_string(),
        };
        let raw_error = "Hotkey already registered: Opt+M".to_string();
        let returned = report_meeting_shortcut_failure(app.handle(), &binding, raw_error.clone());
        assert_eq!(returned, raw_error);

        let payload = rx
            .recv_timeout(Duration::from_secs(1))
            .expect("shortcut-registration-failed event was not emitted");
        let expected = serde_json::to_string(&[ShortcutFailure {
            id: "meeting".to_string(),
            binding: "Opt+M".to_string(),
            error: raw_error,
            cause: ShortcutFailureCause::Taken,
        }])
        .unwrap();
        assert_eq!(payload, expected);
    }

    #[test]
    fn double_tap_hands_free_round_trips_in_settings() {
        let mut s = crate::settings::get_default_settings();
        assert!(!s.double_tap_hands_free);
        s.double_tap_hands_free = true;
        let json = serde_json::to_string(&s).expect("serialize settings");
        let parsed: crate::settings::AppSettings =
            serde_json::from_str(&json).expect("deserialize settings");
        assert!(parsed.double_tap_hands_free);
    }

    #[cfg(feature = "meetings")]
    #[test]
    fn meeting_language_normalization_and_plan_view_contract() {
        assert_eq!(
            crate::meeting_language::normalize_meeting_language("hi"),
            "hi"
        );
        assert_eq!(
            crate::meeting_language::normalize_meeting_language("es-ES"),
            "es"
        );
        assert_eq!(
            crate::meeting_language::normalize_meeting_language("  "),
            "auto"
        );

        let view = super::MeetingLanguagePlanView {
            language: "hi".to_string(),
            model_name: None,
        };
        let encoded = serde_json::to_value(&view).expect("serialize plan view");
        assert_eq!(encoded["language"], "hi");
        assert!(encoded["model_name"].is_null());
    }

    #[test]
    fn t_g7_permission_cause_serializes_and_registration_retries_until_ok() {
        use super::{
            current_registration, record_switch_registration, Registration, ShortcutFailure,
            ShortcutInit,
        };
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::{mpsc, Arc};
        use std::time::Duration;
        use tauri::Listener;

        assert_eq!(
            serde_json::to_string(&ShortcutFailureCause::Permission).unwrap(),
            "\"permission\""
        );

        let app = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let (reg_tx, reg_rx) = mpsc::channel();
        app.listen("shortcuts-registered", move |_| {
            let _ = reg_tx.send(());
        });

        let calls = Arc::new(AtomicUsize::new(0));
        let failure = ShortcutFailure {
            id: "transcribe".to_string(),
            binding: "fn".to_string(),
            error: "Accessibility permission not granted".to_string(),
            cause: ShortcutFailureCause::Permission,
        };

        // First call fails -> Registration::Failed { Permission }, does not emit shortcuts-registered.
        let c1 = Arc::clone(&calls);
        let f1 = failure.clone();
        crate::commands::run_initialize_shortcuts(app.handle(), move |_| {
            c1.fetch_add(1, Ordering::SeqCst);
            ShortcutInit::from_failures(vec![f1])
        })
        .expect("first init");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(
            current_registration(app.handle()),
            Registration::Failed {
                cause: ShortcutFailureCause::Permission
            }
        );
        assert!(reg_rx.try_recv().is_err());

        // Second call while Failed -> runs init again and succeeds -> Registration::Ok + emits shortcuts-registered.
        let c2 = Arc::clone(&calls);
        crate::commands::run_initialize_shortcuts(app.handle(), move |_| {
            c2.fetch_add(1, Ordering::SeqCst);
            ShortcutInit::from_failures(vec![])
        })
        .expect("second init");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(current_registration(app.handle()), Registration::Ok);
        reg_rx
            .recv_timeout(Duration::from_secs(1))
            .expect("shortcuts-registered event was not emitted");

        // Third call while Ok -> returns early without running init again.
        let c3 = Arc::clone(&calls);
        crate::commands::run_initialize_shortcuts(app.handle(), move |_| {
            c3.fetch_add(1, Ordering::SeqCst);
            ShortcutInit::from_failures(vec![])
        })
        .expect("third init");
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // Switch path with Ok(failures) sets Registration::Failed so Try again retries.
        record_switch_registration(
            app.handle(),
            &[ShortcutFailure {
                id: "transcribe".to_string(),
                binding: "fn".to_string(),
                error: "Hotkey already registered: fn".to_string(),
                cause: ShortcutFailureCause::Taken,
            }],
        );
        assert_eq!(
            current_registration(app.handle()),
            Registration::Failed {
                cause: ShortcutFailureCause::Taken
            }
        );
        let c4 = Arc::clone(&calls);
        crate::commands::run_initialize_shortcuts(app.handle(), move |_| {
            c4.fetch_add(1, Ordering::SeqCst);
            ShortcutInit::from_failures(vec![])
        })
        .expect("retry after switch failure");
        assert_eq!(calls.load(Ordering::SeqCst), 3);
        assert_eq!(current_registration(app.handle()), Registration::Ok);
    }
}

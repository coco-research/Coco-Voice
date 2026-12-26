use crate::managers::history::{HistoryEntry, HistoryManager};
use crate::managers::model::ModelManager;
use crate::managers::transcription::TranscriptionManager;
use crate::settings;
use crate::tray_i18n::get_tray_translations;
use log::{debug, error, info, warn};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use tauri::image::Image;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::TrayIcon;
use tauri::{AppHandle, Manager, Theme};
use tauri_plugin_clipboard_manager::ClipboardExt;

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum TrayIconState {
    Idle,
    Recording,
    Transcribing,
}

/// Tauri managed state holding the last icon state set via `change_tray_icon`.
pub struct CurrentTrayIconState(pub Mutex<TrayIconState>);

impl CurrentTrayIconState {
    pub fn new() -> Self {
        Self(Mutex::new(TrayIconState::Idle))
    }

    pub fn get(&self) -> TrayIconState {
        *self.0.lock().unwrap()
    }

    fn set(&self, state: TrayIconState) {
        *self.0.lock().unwrap() = state;
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum AppTheme {
    Dark,
    Light,
    Colored, // Pink/colored theme for Linux
}

/// Gets the current app theme, with Linux defaulting to Colored theme
pub fn get_current_theme(app: &AppHandle) -> AppTheme {
    if cfg!(target_os = "linux") {
        // On Linux, always use the colored theme
        AppTheme::Colored
    } else {
        // On Windows the tray icon sits on the taskbar, which follows the
        // *system* theme (SystemUsesLightTheme), not the app theme. With the
        // "Custom" personalization mode the two can differ (e.g. dark taskbar
        // + light apps), and the window theme would pick an icon that is
        // invisible against the taskbar.
        #[cfg(target_os = "windows")]
        if let Some(theme) = windows_taskbar_theme() {
            return theme;
        }

        // On other platforms, map system theme to our app theme
        if let Some(main_window) = app.get_webview_window("main") {
            match main_window.theme().unwrap_or(Theme::Dark) {
                Theme::Light => AppTheme::Light,
                Theme::Dark => AppTheme::Dark,
                _ => AppTheme::Dark, // Default fallback
            }
        } else {
            AppTheme::Dark
        }
    }
}

/// Reads the Windows taskbar theme from the registry.
///
/// Returns None if the value is missing (older Windows 10 builds default to a
/// dark taskbar there, but falling back to the window theme is safer than
/// guessing).
#[cfg(target_os = "windows")]
fn windows_taskbar_theme() -> Option<AppTheme> {
    use winreg::enums::HKEY_CURRENT_USER;
    use winreg::RegKey;

    let personalize = RegKey::predef(HKEY_CURRENT_USER)
        .open_subkey("Software\\Microsoft\\Windows\\CurrentVersion\\Themes\\Personalize")
        .ok()?;
    let system_uses_light: u32 = personalize.get_value("SystemUsesLightTheme").ok()?;
    Some(if system_uses_light == 1 {
        AppTheme::Light
    } else {
        AppTheme::Dark
    })
}

/// Gets the appropriate icon path for the given theme and state
pub fn get_icon_path(theme: AppTheme, state: TrayIconState) -> &'static str {
    match (theme, state) {
        // Dark theme uses light icons
        (AppTheme::Dark, TrayIconState::Idle) => "resources/tray_idle.png",
        (AppTheme::Dark, TrayIconState::Recording) => "resources/tray_recording.png",
        (AppTheme::Dark, TrayIconState::Transcribing) => "resources/tray_transcribing.png",
        // Light theme uses dark icons
        (AppTheme::Light, TrayIconState::Idle) => "resources/tray_idle_dark.png",
        (AppTheme::Light, TrayIconState::Recording) => "resources/tray_recording_dark.png",
        (AppTheme::Light, TrayIconState::Transcribing) => "resources/tray_transcribing_dark.png",
        // Colored theme uses pink icons (for Linux)
        (AppTheme::Colored, TrayIconState::Idle) => "resources/coco-voice.png",
        (AppTheme::Colored, TrayIconState::Recording) => "resources/recording.png",
        (AppTheme::Colored, TrayIconState::Transcribing) => "resources/transcribing.png",
    }
}

pub(crate) fn has_tray(app: &AppHandle) -> bool {
    app.try_state::<TrayIcon>().is_some()
}

pub(crate) fn is_tray_available(
    show_tray_icon: bool,
    no_tray: bool,
    tray_initialized: bool,
) -> bool {
    show_tray_icon && !no_tray && tray_initialized
}

pub fn change_tray_icon(app: &AppHandle, icon: TrayIconState) {
    // Store current state even when running without a system tray
    if let Some(state) = app.try_state::<CurrentTrayIconState>() {
        state.set(icon);
    }
    let Some(tray) = app.try_state::<TrayIcon>() else {
        return;
    };
    let theme = get_current_theme(app);

    let icon_path = get_icon_path(theme, icon);

    let icon_started = std::time::Instant::now();
    if let Err(err) = load_tray_icon(
        app.path()
            .resolve(icon_path, tauri::path::BaseDirectory::Resource),
    )
    .and_then(|image| tray.set_icon(Some(image)))
    {
        error!("Failed to update tray icon '{icon_path}': {err}");
    }
    let icon_elapsed = icon_started.elapsed();

    // Update menu based on state
    let menu_started = std::time::Instant::now();
    update_tray_menu(app, None);
    debug!(
        "tray icon change ({:?}): icon={} set_icon={:?} menu={:?}",
        icon,
        icon_path,
        icon_elapsed,
        menu_started.elapsed()
    );
}

/// Re-applies the last known tray state — for when only the *theme* changed
/// and the state itself (idle/recording/transcribing) should be preserved.
pub fn refresh_tray_icon(app: &AppHandle) {
    let Some(state) = app.try_state::<CurrentTrayIconState>() else {
        return;
    };
    change_tray_icon(app, state.get());
}

pub(crate) fn load_tray_icon(
    resolved_icon_path: tauri::Result<PathBuf>,
) -> tauri::Result<Image<'static>> {
    let resolved_icon_path = resolved_icon_path?;
    Image::from_path(&resolved_icon_path).map(Image::to_owned)
}

pub fn tray_tooltip() -> String {
    version_label()
}

fn version_label() -> String {
    if cfg!(debug_assertions) {
        format!("Coco Voice v{} (Dev)", env!("CARGO_PKG_VERSION"))
    } else {
        format!("Coco Voice v{}", env!("CARGO_PKG_VERSION"))
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayMenuMode {
    Idle,
    RecordingDictation,
    RecordingMeeting,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrayItem {
    Cancel,
    StartMeeting,
    StopMeeting,
    PasteLastTake,
    CopyLastTake,
    OpenApp,
    Separator,
    ModelSubmenu,
    UnloadModel,
    Settings,
    Version,
    CheckUpdates,
    Quit,
}

impl TrayItem {
    /// Canonical Tauri menu item id used by `lib.rs`'s `on_menu_event` match.
    pub const fn menu_id(self) -> Option<&'static str> {
        match self {
            Self::Cancel => Some("cancel"),
            Self::StartMeeting => Some("start_meeting"),
            Self::StopMeeting => Some("stop_meeting"),
            Self::PasteLastTake => Some("paste_last_transcript"),
            Self::CopyLastTake => Some("copy_last_transcript"),
            Self::OpenApp => Some("open_app"),
            Self::Separator => None,
            Self::ModelSubmenu => Some("model_submenu"),
            Self::UnloadModel => Some("unload_model"),
            Self::Settings => Some("settings"),
            Self::Version => Some("version"),
            Self::CheckUpdates => Some("check_updates"),
            Self::Quit => Some("quit"),
        }
    }
}

/// Pure M-c4 helper deciding whether the tray's meeting slot (Start or Stop)
/// appears. On a meetings build, Stop is never hidden while a meeting records;
/// Start shows only when Meetings is visible on this host.
pub(crate) fn tray_includes_meetings(
    meetings_feature: bool,
    mode: TrayMenuMode,
    meetings_visible: bool,
) -> bool {
    meetings_feature && (mode == TrayMenuMode::RecordingMeeting || meetings_visible)
}

/// Pure tray item order matching the approved 0.20 menu bar design (E4):
/// Idle: Start recording a meeting, Paste last take, Copy last take, Open Coco Voice,
///       —, model submenu, Unload model, Settings…, —, version, Check for updates, —, Quit.
/// Dictation recording: Cancel first, then the idle list without model submenu & Unload.
/// Meeting recording: item 1 becomes Stop recording the meeting.
pub fn tray_items(mode: TrayMenuMode, include_meetings: bool) -> Vec<TrayItem> {
    let mut items = Vec::with_capacity(16);
    if mode == TrayMenuMode::RecordingDictation {
        items.push(TrayItem::Cancel);
        items.push(TrayItem::Separator);
    }
    if include_meetings {
        items.push(match mode {
            TrayMenuMode::RecordingMeeting => TrayItem::StopMeeting,
            TrayMenuMode::Idle | TrayMenuMode::RecordingDictation => TrayItem::StartMeeting,
        });
    }
    items.push(TrayItem::PasteLastTake);
    items.push(TrayItem::CopyLastTake);
    items.push(TrayItem::OpenApp);
    items.push(TrayItem::Separator);
    if mode != TrayMenuMode::RecordingDictation {
        items.push(TrayItem::ModelSubmenu);
        items.push(TrayItem::UnloadModel);
    }
    items.push(TrayItem::Settings);
    items.push(TrayItem::Separator);
    items.push(TrayItem::Version);
    items.push(TrayItem::CheckUpdates);
    items.push(TrayItem::Separator);
    items.push(TrayItem::Quit);
    items
}

pub fn update_tray_menu(app: &AppHandle, locale: Option<&str>) {
    let Some(tray) = app.try_state::<TrayIcon>() else {
        return;
    };
    let state = app.state::<CurrentTrayIconState>().get();
    let settings = settings::get_settings(app);

    let locale = locale.unwrap_or(&settings.app_language);
    let strings = get_tray_translations(Some(locale.to_string()));

    // Platform-specific accelerators
    #[cfg(target_os = "macos")]
    let (settings_accelerator, quit_accelerator) = (Some("Cmd+,"), Some("Cmd+Q"));
    #[cfg(not(target_os = "macos"))]
    let (settings_accelerator, quit_accelerator) = (Some("Ctrl+,"), Some("Ctrl+Q"));

    // Create common menu items
    let version_label = version_label();
    let version_i = MenuItem::with_id(app, "version", &version_label, false, None::<&str>)
        .expect("failed to create version item");
    let settings_i = MenuItem::with_id(
        app,
        "settings",
        &strings.settings,
        true,
        settings_accelerator,
    )
    .expect("failed to create settings item");
    let check_updates_i = MenuItem::with_id(
        app,
        "check_updates",
        &strings.check_updates,
        settings.update_checks_enabled,
        None::<&str>,
    )
    .expect("failed to create check updates item");
    let copy_last_label = if strings.copy_last_take.trim().is_empty() {
        &strings.copy_last_transcript
    } else {
        &strings.copy_last_take
    };
    let copy_last_transcript_i = MenuItem::with_id(
        app,
        "copy_last_transcript",
        copy_last_label,
        true,
        None::<&str>,
    )
    .expect("failed to create copy last transcript item");
    let paste_last_transcript_i = MenuItem::with_id(
        app,
        "paste_last_transcript",
        &strings.paste_last_take,
        true,
        None::<&str>,
    )
    .expect("failed to create paste last transcript item");
    let open_app_i = MenuItem::with_id(app, "open_app", &strings.open_app, true, None::<&str>)
        .expect("failed to create open app item");
    let start_meeting_i = MenuItem::with_id(
        app,
        "start_meeting",
        &strings.start_recording_meeting,
        true,
        None::<&str>,
    )
    .expect("failed to create start meeting item");
    let stop_meeting_i = MenuItem::with_id(
        app,
        "stop_meeting",
        &strings.stop_recording_meeting,
        true,
        None::<&str>,
    )
    .expect("failed to create stop meeting item");
    let cancel_i = MenuItem::with_id(app, "cancel", &strings.cancel, true, None::<&str>)
        .expect("failed to create cancel item");
    let model_loaded = app.state::<Arc<TranscriptionManager>>().is_model_loaded();
    let quit_i = MenuItem::with_id(app, "quit", &strings.quit, true, quit_accelerator)
        .expect("failed to create quit item");

    // Build model submenu — label is the active model name
    let model_manager = app.state::<Arc<ModelManager>>();
    let models = model_manager.get_available_models();
    let current_model_id = &settings.selected_model;

    let mut downloaded: Vec<_> = models.into_iter().filter(|m| m.is_downloaded).collect();
    downloaded.sort_by(|a, b| a.name.cmp(&b.name));

    let submenu_label = downloaded
        .iter()
        .find(|m| m.id == *current_model_id)
        .map(|m| m.name.clone())
        .unwrap_or_else(|| strings.model.clone());

    let model_submenu = {
        let submenu = Submenu::with_id(app, "model_submenu", &submenu_label, true)
            .expect("failed to create model submenu");

        for model in &downloaded {
            let is_active = model.id == *current_model_id;
            let item_id = format!("model_select:{}", model.id);
            let item =
                CheckMenuItem::with_id(app, &item_id, &model.name, true, is_active, None::<&str>)
                    .expect("failed to create model item");
            let _ = submenu.append(&item);
        }

        submenu
    };

    let unload_model_i = MenuItem::with_id(
        app,
        "unload_model",
        &strings.unload_model,
        model_loaded,
        None::<&str>,
    )
    .expect("failed to create unload model item");

    #[cfg(feature = "meetings")]
    let meeting_active = crate::managers::meetings::meeting_is_active();
    #[cfg(not(feature = "meetings"))]
    let meeting_active = false;

    let mode = match state {
        TrayIconState::Recording | TrayIconState::Transcribing => TrayMenuMode::RecordingDictation,
        TrayIconState::Idle if meeting_active => TrayMenuMode::RecordingMeeting,
        TrayIconState::Idle => TrayMenuMode::Idle,
    };

    #[cfg(feature = "meetings")]
    let meetings_visible = settings::meetings_visible_on_this_host(settings.meetings_enabled);
    #[cfg(not(feature = "meetings"))]
    let meetings_visible = false;
    let include_meetings =
        tray_includes_meetings(cfg!(feature = "meetings"), mode, meetings_visible);
    let plan = tray_items(mode, include_meetings);
    let menu = Menu::new(app).expect("failed to create menu");
    for entry in plan {
        let res = match entry {
            TrayItem::Cancel => menu.append(&cancel_i),
            TrayItem::StartMeeting => menu.append(&start_meeting_i),
            TrayItem::StopMeeting => menu.append(&stop_meeting_i),
            TrayItem::PasteLastTake => menu.append(&paste_last_transcript_i),
            TrayItem::CopyLastTake => menu.append(&copy_last_transcript_i),
            TrayItem::OpenApp => menu.append(&open_app_i),
            TrayItem::Separator => {
                let sep = PredefinedMenuItem::separator(app).expect("failed to create separator");
                menu.append(&sep)
            }
            TrayItem::ModelSubmenu => menu.append(&model_submenu),
            TrayItem::UnloadModel => menu.append(&unload_model_i),
            TrayItem::Settings => menu.append(&settings_i),
            TrayItem::Version => menu.append(&version_i),
            TrayItem::CheckUpdates => menu.append(&check_updates_i),
            TrayItem::Quit => menu.append(&quit_i),
        };
        if let Err(err) = res {
            error!("Failed to append tray menu item {:?}: {}", entry, err);
        }
    }

    let _ = tray.set_menu(Some(menu));
    let _ = tray.set_icon_as_template(true);
    let _ = tray.set_tooltip(Some(version_label));
}

fn last_transcript_text(entry: &HistoryEntry) -> &str {
    entry
        .post_processed_text
        .as_deref()
        .unwrap_or(&entry.transcription_text)
}

pub fn set_tray_visibility(app: &AppHandle, visible: bool) {
    let Some(tray) = app.try_state::<TrayIcon>() else {
        return;
    };
    if let Err(e) = tray.set_visible(visible) {
        error!("Failed to set tray visibility: {}", e);
    } else {
        info!("Tray visibility set to: {}", visible);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasteLastTakeError {
    BlockedApp,
    FrontmostAppUnknown,
    NoCompletedTake,
    EmptyTake,
}

impl std::fmt::Display for PasteLastTakeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let code = match self {
            Self::BlockedApp => "blocked_app",
            Self::FrontmostAppUnknown => "frontmost_app_unknown",
            Self::NoCompletedTake => "no_completed_take",
            Self::EmptyTake => "empty_take",
        };
        f.write_str(code)
    }
}

fn has_blocked_apps(blocked_apps: &[String]) -> bool {
    blocked_apps.iter().any(|b| !b.trim().is_empty())
}

/// Parses an exact bundle identifier from `lsappinfo info -only bundleid` output
/// (`"CFBundleIdentifier"="com.apple.Notes"` or `"bundleID"="com.apple.Notes"`),
/// returning `None` on non-zero exit status, `[ NULL ]`, or malformed lines.
pub fn parse_lsappinfo_bundle_id(status_ok: bool, stdout: &str) -> Option<String> {
    if !status_ok {
        return None;
    }
    for line in stdout.lines() {
        let Some((lhs, rhs)) = line.split_once('=') else {
            continue;
        };
        let key = lhs.trim().trim_matches('"');
        if !key.eq_ignore_ascii_case("CFBundleIdentifier") && !key.eq_ignore_ascii_case("bundleID")
        {
            continue;
        }
        let quoted = rhs.trim();
        let inner = quoted.strip_prefix('"')?.strip_suffix('"')?.trim();
        if inner.is_empty()
            || inner.eq_ignore_ascii_case("null")
            || inner.chars().any(|c| c.is_whitespace() || c == '"')
        {
            return None;
        }
        return Some(inner.to_string());
    }
    None
}

pub fn is_app_blocked_for_paste(active_bundle_id: Option<&str>, blocked_apps: &[String]) -> bool {
    if !has_blocked_apps(blocked_apps) {
        return false;
    }
    let Some(bundle_id) = active_bundle_id.map(str::trim).filter(|s| !s.is_empty()) else {
        // Fail closed when a block list is configured and the frontmost app cannot be identified.
        return true;
    };
    blocked_apps.iter().any(|entry| {
        let candidate = entry.trim();
        !candidate.is_empty() && bundle_id.eq_ignore_ascii_case(candidate)
    })
}

pub fn resolve_last_take_for_paste_in_app(
    entry: Option<&HistoryEntry>,
    active_bundle_id: Option<&str>,
    blocked_apps: &[String],
) -> Result<String, PasteLastTakeError> {
    if has_blocked_apps(blocked_apps) {
        let Some(bundle_id) = active_bundle_id.map(str::trim).filter(|s| !s.is_empty()) else {
            return Err(PasteLastTakeError::FrontmostAppUnknown);
        };
        if is_app_blocked_for_paste(Some(bundle_id), blocked_apps) {
            return Err(PasteLastTakeError::BlockedApp);
        }
    }
    let entry = entry.ok_or(PasteLastTakeError::NoCompletedTake)?;
    let text = last_transcript_text(entry);
    if text.trim().is_empty() {
        return Err(PasteLastTakeError::EmptyTake);
    }
    Ok(text.to_string())
}

pub fn resolve_last_take_for_paste(
    entry: Option<&HistoryEntry>,
) -> Result<String, PasteLastTakeError> {
    resolve_last_take_for_paste_in_app(entry, None, &[])
}

fn frontmost_app_identifier() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        let front = std::process::Command::new("lsappinfo")
            .arg("front")
            .output()
            .ok()?;
        if !front.status.success() {
            return None;
        }
        let asn = std::str::from_utf8(&front.stdout).ok()?.trim();
        if asn.is_empty() || !asn.starts_with("ASN:") {
            return None;
        }
        let info = std::process::Command::new("lsappinfo")
            .args(["info", "-only", "bundleid", asn])
            .output()
            .ok()?;
        let stdout = String::from_utf8(info.stdout).ok()?;
        parse_lsappinfo_bundle_id(info.status.success(), &stdout)
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

pub fn resolve_last_take_with_memory_in_app(
    never_store_history: bool,
    in_memory: Option<&str>,
    entry: Option<&HistoryEntry>,
    active_bundle_id: Option<&str>,
    blocked_apps: &[String],
) -> Result<String, PasteLastTakeError> {
    if has_blocked_apps(blocked_apps) {
        let Some(bundle_id) = active_bundle_id.map(str::trim).filter(|s| !s.is_empty()) else {
            return Err(PasteLastTakeError::FrontmostAppUnknown);
        };
        if is_app_blocked_for_paste(Some(bundle_id), blocked_apps) {
            return Err(PasteLastTakeError::BlockedApp);
        }
    }
    if let Some(mem) = in_memory.map(str::trim).filter(|s| !s.is_empty()) {
        return Ok(mem.to_string());
    }
    if never_store_history {
        return Err(PasteLastTakeError::NoCompletedTake);
    }
    resolve_last_take_for_paste_in_app(entry, active_bundle_id, blocked_apps)
}

pub fn paste_last_transcript(app: &AppHandle) {
    let app_clone = app.clone();
    std::thread::spawn(move || {
        let settings = settings::get_settings(&app_clone);
        if crate::app_profiles::check_active_app_start(&settings).is_blocked() {
            warn!("Skipping tray paste_last_transcript: blocked by dictation gate");
            return;
        }
        let active_app = if has_blocked_apps(&settings.never_dictate_apps) {
            frontmost_app_identifier()
        } else {
            None
        };
        let in_memory = app_clone
            .try_state::<crate::last_take::LastTake>()
            .and_then(|lt| lt.get());
        let entry = if in_memory.is_some() || settings.never_store_history {
            None
        } else {
            let history_manager = app_clone.state::<Arc<HistoryManager>>();
            match history_manager.get_latest_completed_entry() {
                Ok(entry) => entry,
                Err(err) => {
                    error!("Failed to fetch last completed transcription entry for paste: {err}");
                    return;
                }
            }
        };
        let text = match resolve_last_take_with_memory_in_app(
            settings.never_store_history,
            in_memory.as_deref(),
            entry.as_ref(),
            active_app.as_deref(),
            &settings.never_dictate_apps,
        ) {
            Ok(text) => text,
            Err(reason) => {
                warn!("Skipping tray paste_last_transcript: {reason}");
                return;
            }
        };
        match crate::utils::replace_previous(0, text, app_clone) {
            Ok(_) => info!("Pasted last transcript via tray."),
            Err(err) => error!("Failed to paste last transcript via tray: {err}"),
        }
    });
}

pub fn copy_last_transcript(app: &AppHandle) {
    let settings = settings::get_settings(app);
    let in_memory = app
        .try_state::<crate::last_take::LastTake>()
        .and_then(|lt| lt.get());
    let text = if let Some(mem) = in_memory.filter(|s| !s.trim().is_empty()) {
        mem
    } else if settings.never_store_history {
        warn!("No in-memory take available for tray copy in Never store mode.");
        return;
    } else {
        let history_manager = app.state::<Arc<HistoryManager>>();
        let entry = match history_manager.get_latest_completed_entry() {
            Ok(Some(entry)) => entry,
            Ok(None) => {
                warn!("No completed transcription history entries available for tray copy.");
                return;
            }
            Err(err) => {
                error!(
                    "Failed to fetch last completed transcription entry: {}",
                    err
                );
                return;
            }
        };
        let db_text = last_transcript_text(&entry).to_string();
        if db_text.trim().is_empty() {
            warn!("Last completed transcription is empty; skipping tray copy.");
            return;
        }
        db_text
    };

    if let Err(err) = app.clipboard().write_text(text) {
        error!("Failed to copy last transcript to clipboard: {}", err);
        return;
    }

    info!("Copied last transcript to clipboard via tray.");
}

#[cfg(test)]
mod tests {
    use super::{
        is_app_blocked_for_paste, last_transcript_text, load_tray_icon, parse_lsappinfo_bundle_id,
        resolve_last_take_for_paste, resolve_last_take_for_paste_in_app, PasteLastTakeError,
    };
    use crate::managers::history::HistoryEntry;

    fn build_entry(transcription: &str, post_processed: Option<&str>) -> HistoryEntry {
        HistoryEntry {
            id: 1,
            file_name: "coco-voice-1.wav".to_string(),
            timestamp: 0,
            saved: false,
            title: "Recording".to_string(),
            transcription_text: transcription.to_string(),
            post_processed_text: post_processed.map(|text| text.to_string()),
            post_process_prompt: None,
            post_process_requested: false,
            app_name: None,
            detected_language: None,
        }
    }

    #[test]
    fn uses_post_processed_text_when_available() {
        let entry = build_entry("raw", Some("processed"));
        assert_eq!(last_transcript_text(&entry), "processed");
    }

    #[test]
    fn falls_back_to_raw_transcription() {
        let entry = build_entry("raw", None);
        assert_eq!(last_transcript_text(&entry), "raw");
    }

    #[test]
    fn tray_icon_resolution_failure_is_returned_instead_of_panicking() {
        assert!(load_tray_icon(Err(tauri::Error::UnknownPath)).is_err());
    }

    #[test]
    fn tray_icon_returns_err_when_file_does_not_exist() {
        let dir = tempfile::tempdir().expect("failed to create tempdir");
        let missing = dir.path().join("does_not_exist.png");
        assert!(load_tray_icon(Ok(missing)).is_err());
    }

    #[test]
    fn paste_last_take_prefers_cleaned_text_and_rejects_missing_or_empty_entry() {
        assert_eq!(
            resolve_last_take_for_paste(None),
            Err(PasteLastTakeError::NoCompletedTake)
        );
        let empty = build_entry("   ", None);
        assert_eq!(
            resolve_last_take_for_paste(Some(&empty)),
            Err(PasteLastTakeError::EmptyTake)
        );
        let raw_only = build_entry("raw spoken words", None);
        assert_eq!(
            resolve_last_take_for_paste(Some(&raw_only)),
            Ok("raw spoken words".to_string())
        );
        let cleaned = build_entry("raw spoken words", Some("Cleaned spoken words."));
        assert_eq!(
            resolve_last_take_for_paste(Some(&cleaned)),
            Ok("Cleaned spoken words.".to_string())
        );
        let blocked = vec!["com.1password.1password".to_string()];
        assert_eq!(
            resolve_last_take_for_paste_in_app(
                Some(&cleaned),
                Some("com.1password.1password"),
                &blocked
            ),
            Err(PasteLastTakeError::BlockedApp)
        );
        assert_eq!(
            resolve_last_take_for_paste_in_app(Some(&cleaned), Some("com.apple.Notes"), &blocked),
            Ok("Cleaned spoken words.".to_string())
        );
    }

    #[test]
    fn block_list_matches_exact_bundle_id_and_fails_closed_when_frontmost_unknown() {
        let cleaned = build_entry("raw", Some("Cleaned spoken words."));
        let notes_blocked = vec!["com.apple.notes".to_string(), "note".to_string()];

        assert!(is_app_blocked_for_paste(
            Some("com.apple.Notes"),
            &notes_blocked
        ));
        assert!(!is_app_blocked_for_paste(
            Some("com.somevendor.notesplus"),
            &notes_blocked
        ));
        assert_eq!(
            resolve_last_take_for_paste_in_app(
                Some(&cleaned),
                Some("com.somevendor.notesplus"),
                &notes_blocked
            ),
            Ok("Cleaned spoken words.".to_string())
        );
        assert_eq!(
            resolve_last_take_for_paste_in_app(
                Some(&cleaned),
                Some("com.apple.Notes"),
                &["note".to_string()]
            ),
            Ok("Cleaned spoken words.".to_string())
        );
        // Fail closed when block list has entries and frontmost bundle ID is unknown.
        assert!(is_app_blocked_for_paste(None, &notes_blocked));
        assert_eq!(
            resolve_last_take_for_paste_in_app(Some(&cleaned), None, &notes_blocked),
            Err(PasteLastTakeError::FrontmostAppUnknown)
        );
        // Empty block list allows paste without needing frontmost inspection.
        assert!(!is_app_blocked_for_paste(None, &[]));
        assert_eq!(
            resolve_last_take_for_paste_in_app(Some(&cleaned), None, &[String::from("   ")]),
            Ok("Cleaned spoken words.".to_string())
        );
    }

    #[test]
    fn parse_lsappinfo_bundle_id_checks_exit_status_and_extracts_exact_quoted_id() {
        assert_eq!(
            parse_lsappinfo_bundle_id(true, "\"CFBundleIdentifier\"=\"com.apple.Notes\"\n"),
            Some("com.apple.Notes".to_string())
        );
        assert_eq!(
            parse_lsappinfo_bundle_id(
                true,
                "\"LSDisplayName\"=\"1Password\"\n\"bundleID\"=\"com.1password.1password\"\n"
            ),
            Some("com.1password.1password".to_string())
        );
        assert_eq!(
            parse_lsappinfo_bundle_id(false, "\"CFBundleIdentifier\"=\"com.apple.Notes\"\n"),
            None
        );
        assert_eq!(
            parse_lsappinfo_bundle_id(true, "\"CFBundleIdentifier\"=[ NULL ]\n"),
            None
        );
        assert_eq!(parse_lsappinfo_bundle_id(true, "malformed output"), None);
        assert_eq!(parse_lsappinfo_bundle_id(true, ""), None);
    }

    #[test]
    fn paste_last_take_label_is_present_across_all_locales() {
        assert!(crate::tray_i18n::TRANSLATIONS.len() >= 22);
        for (lang, strings) in crate::tray_i18n::TRANSLATIONS.iter() {
            assert!(
                !strings.paste_last_take.trim().is_empty(),
                "missing tray.pasteLastTake for locale {lang}"
            );
        }
    }

    #[test]
    fn never_mode_paste_last_take_uses_in_memory_take_and_is_empty_without_one() {
        use super::resolve_last_take_with_memory_in_app;
        let db_row = build_entry("older db text", None);

        // Never mode with in-memory take returns the in-memory take.
        assert_eq!(
            resolve_last_take_with_memory_in_app(
                true,
                Some("purple elephant forty two"),
                Some(&db_row),
                None,
                &[],
            ),
            Ok("purple elephant forty two".to_string())
        );

        // Never mode after restart (in-memory None) returns NoCompletedTake even if a starred DB row exists.
        assert_eq!(
            resolve_last_take_with_memory_in_app(true, None, Some(&db_row), None, &[]),
            Err(PasteLastTakeError::NoCompletedTake)
        );

        // Normal mode falls back to DB when in-memory is empty.
        assert_eq!(
            resolve_last_take_with_memory_in_app(false, None, Some(&db_row), None, &[]),
            Ok("older db text".to_string())
        );
    }

    #[test]
    fn tray_items_match_drawn_order_for_idle_dictation_and_meeting() {
        use super::{tray_items, TrayItem, TrayMenuMode};

        assert_eq!(
            tray_items(TrayMenuMode::Idle, true),
            vec![
                TrayItem::StartMeeting,
                TrayItem::PasteLastTake,
                TrayItem::CopyLastTake,
                TrayItem::OpenApp,
                TrayItem::Separator,
                TrayItem::ModelSubmenu,
                TrayItem::UnloadModel,
                TrayItem::Settings,
                TrayItem::Separator,
                TrayItem::Version,
                TrayItem::CheckUpdates,
                TrayItem::Separator,
                TrayItem::Quit,
            ]
        );

        assert_eq!(
            tray_items(TrayMenuMode::RecordingDictation, true),
            vec![
                TrayItem::Cancel,
                TrayItem::Separator,
                TrayItem::StartMeeting,
                TrayItem::PasteLastTake,
                TrayItem::CopyLastTake,
                TrayItem::OpenApp,
                TrayItem::Separator,
                TrayItem::Settings,
                TrayItem::Separator,
                TrayItem::Version,
                TrayItem::CheckUpdates,
                TrayItem::Separator,
                TrayItem::Quit,
            ]
        );

        let meeting = tray_items(TrayMenuMode::RecordingMeeting, true);
        assert_eq!(meeting.first(), Some(&TrayItem::StopMeeting));
        assert_eq!(meeting.last(), Some(&TrayItem::Quit));

        // Without meetings feature, neither StartMeeting nor StopMeeting appears.
        let no_meetings = tray_items(TrayMenuMode::Idle, false);
        assert!(!no_meetings.contains(&TrayItem::StartMeeting));
        assert!(!no_meetings.contains(&TrayItem::StopMeeting));
        assert_eq!(no_meetings.first(), Some(&TrayItem::PasteLastTake));
    }

    #[test]
    fn tray_item_ids_map_to_canonical_handlers() {
        use super::TrayItem;

        let expected = [
            (TrayItem::Cancel, Some("cancel")),
            (TrayItem::StartMeeting, Some("start_meeting")),
            (TrayItem::StopMeeting, Some("stop_meeting")),
            (TrayItem::PasteLastTake, Some("paste_last_transcript")),
            (TrayItem::CopyLastTake, Some("copy_last_transcript")),
            (TrayItem::OpenApp, Some("open_app")),
            (TrayItem::Separator, None),
            (TrayItem::ModelSubmenu, Some("model_submenu")),
            (TrayItem::UnloadModel, Some("unload_model")),
            (TrayItem::Settings, Some("settings")),
            (TrayItem::Version, Some("version")),
            (TrayItem::CheckUpdates, Some("check_updates")),
            (TrayItem::Quit, Some("quit")),
        ];
        for (item, id) in expected {
            assert_eq!(item.menu_id(), id);
        }
    }

    #[test]
    fn plan_e_tray_labels_are_present_across_all_locales() {
        assert!(crate::tray_i18n::TRANSLATIONS.len() >= 22);
        for (lang, strings) in crate::tray_i18n::TRANSLATIONS.iter() {
            assert!(
                !strings.start_recording_meeting.trim().is_empty(),
                "missing tray.startRecordingMeeting for locale {lang}"
            );
            assert!(
                !strings.stop_recording_meeting.trim().is_empty(),
                "missing tray.stopRecordingMeeting for locale {lang}"
            );
            assert!(
                !strings.copy_last_take.trim().is_empty(),
                "missing tray.copyLastTake for locale {lang}"
            );
            assert!(
                !strings.open_app.trim().is_empty(),
                "missing tray.openApp for locale {lang}"
            );
        }
    }

    /// T-mc5 (M-c4): tray meeting slot follows the Meetings switch in Idle/Dictation
    /// and never hides Stop while a meeting is recording.
    #[test]
    fn t_mc5_tray_meeting_slot_follows_switch_and_keeps_stop_while_recording() {
        use super::{tray_includes_meetings, tray_items, TrayItem, TrayMenuMode};

        // Switch off & idle: no Start item.
        let off_idle_inc = tray_includes_meetings(true, TrayMenuMode::Idle, false);
        assert!(!off_idle_inc);
        let off_idle = tray_items(TrayMenuMode::Idle, off_idle_inc);
        assert!(!off_idle.contains(&TrayItem::StartMeeting));
        assert!(!off_idle.contains(&TrayItem::StopMeeting));

        // Switch off & dictation: no Start item.
        let off_dict_inc = tray_includes_meetings(true, TrayMenuMode::RecordingDictation, false);
        assert!(!off_dict_inc);
        let off_dict = tray_items(TrayMenuMode::RecordingDictation, off_dict_inc);
        assert!(!off_dict.contains(&TrayItem::StartMeeting));

        // Switch on & idle: Start is first.
        let on_idle_inc = tray_includes_meetings(true, TrayMenuMode::Idle, true);
        assert!(on_idle_inc);
        let on_idle = tray_items(TrayMenuMode::Idle, on_idle_inc);
        assert_eq!(on_idle.first(), Some(&TrayItem::StartMeeting));

        // Switch off while a meeting records: Stop is still first.
        let off_rec_inc = tray_includes_meetings(true, TrayMenuMode::RecordingMeeting, false);
        assert!(off_rec_inc);
        let off_rec = tray_items(TrayMenuMode::RecordingMeeting, off_rec_inc);
        assert_eq!(off_rec.first(), Some(&TrayItem::StopMeeting));

        // Without the meetings feature: never included, even in RecordingMeeting.
        assert!(!tray_includes_meetings(false, TrayMenuMode::Idle, true));
        assert!(!tray_includes_meetings(
            false,
            TrayMenuMode::RecordingMeeting,
            true
        ));
    }

    fn non_test_source(src: &str) -> String {
        let mut out = String::with_capacity(src.len());
        let lines: Vec<&str> = src.lines().collect();
        let mut i = 0;
        while i < lines.len() {
            if lines[i].trim() == "#[cfg(test)]"
                && lines
                    .get(i + 1)
                    .is_some_and(|l| l.trim_start().starts_with("mod ") && l.contains('{'))
            {
                let mut depth = 0i32;
                i += 1;
                while i < lines.len() {
                    depth +=
                        lines[i].matches('{').count() as i32 - lines[i].matches('}').count() as i32;
                    i += 1;
                    if depth <= 0 {
                        break;
                    }
                }
                continue;
            }
            out.push_str(lines[i]);
            out.push('\n');
            i += 1;
        }
        out
    }

    fn has_unwrap_after_call(src: &str, needle: &str) -> bool {
        let (mut off, open) = (0, needle.find('(').expect("needle needs '('"));
        while let Some(pos) = src[off..].find(needle) {
            let start = off + pos + open;
            let (mut depth, mut end) = (0i32, None);
            for (idx, ch) in src[start..].char_indices() {
                depth += i32::from(ch == '(') - i32::from(ch == ')');
                if depth == 0 {
                    end = Some(start + idx + 1);
                    break;
                }
            }
            let Some(after) = end else { break };
            let rest = src[after..].trim_start();
            if rest.starts_with(".unwrap(") || rest.starts_with(".expect(") {
                return true;
            }
            off = after;
        }
        false
    }

    #[test]
    fn load_tray_icon_returns_err_for_missing_path() {
        let dir = tempfile::tempdir().expect("failed to create tempdir");
        assert!(load_tray_icon(Ok(dir.path().join("missing-coco-voice.png"))).is_err());
    }

    #[test]
    fn load_tray_icon_propagates_resolve_err() {
        assert!(load_tray_icon(Err(tauri::Error::UnknownPath)).is_err());
    }

    #[test]
    fn is_tray_available_false_when_tray_not_initialized() {
        use super::is_tray_available;
        assert!(!is_tray_available(true, false, false));
        assert!(!is_tray_available(true, true, true));
        assert!(!is_tray_available(false, false, true));
        assert!(is_tray_available(true, false, true));
    }

    #[test]
    fn tray_failsoft_source_guard() {
        let tray_prod = non_test_source(include_str!("tray.rs"));
        let lib_prod = non_test_source(include_str!("lib.rs"));
        let tray_idx = lib_prod
            .find("TrayIconBuilder::new(")
            .expect("TrayIconBuilder::new( missing in lib.rs");
        assert!(tray_prod.contains("pub fn change_tray_icon"));
        for (name, src) in [("tray.rs", &tray_prod), ("lib.rs", &lib_prod)] {
            assert!(
                !src.contains(".state::<TrayIcon>()")
                    && !src.contains(".state::<tauri::tray::TrayIcon>()"),
                "{name} must not call .state::<TrayIcon>() directly"
            );
            assert!(
                !has_unwrap_after_call(src, "Image::from_path("),
                "{name} must not unwrap Image::from_path(...)"
            );
        }
        assert!(
            !has_unwrap_after_call(&lib_prod, "resolve(initial_icon_path"),
            "lib.rs must not unwrap resolve(initial_icon_path, ...)"
        );
        assert!(
            !has_unwrap_after_call(&lib_prod[tray_idx..], ".build(app_handle)"),
            "lib.rs must not unwrap TrayIconBuilder::build(app_handle)"
        );
        assert!(
            !lib_prod[..tray_idx].contains("ActivationPolicy::Accessory"),
            "macOS Accessory policy must not run before tray init"
        );
    }
}

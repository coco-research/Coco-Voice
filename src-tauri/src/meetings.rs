//! Start-notes offer. Looks at running apps and emits at most one offer.
//! Never starts capture, never writes a meeting row, and never asks for Accessibility.

use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Emitter, Manager};

use crate::settings;

const POLL_SECS: u64 = 5;
const ZOOM_BUNDLE: &str = "us.zoom.xos";
const TEAMS_BUNDLES: &[&str] = &["com.microsoft.teams2", "com.microsoft.teams"];
/// Plan table order. The first browser whose title matches is the one offer.
const MEET_BROWSERS: &[&str] = &[
    "com.google.Chrome",
    "com.apple.Safari",
    "company.thebrowser.Browser",
    "com.microsoft.edgemac",
    "com.brave.Browser",
    "org.mozilla.firefox",
];
/// Zoom's call phrase is the literal "Zoom Meeting". The plan gives Teams the same
/// window-title rule and no literal, so a title containing "Meeting" is the call signal.
const TEAMS_CALL_MARK: &str = "Meeting";

static MEETING_RECORDING: AtomicBool = AtomicBool::new(false);
static OFFER_POLL_RUNNING: AtomicBool = AtomicBool::new(false);

/// Later capture PRs set this for the whole time a meeting is recording.
/// The poll does not look at apps while it is true. Nothing in this module sets it.
#[allow(dead_code)]
pub fn set_meeting_recording(recording: bool) {
    MEETING_RECORDING.store(recording, Ordering::Relaxed);
}

pub fn meeting_is_recording() -> bool {
    MEETING_RECORDING.load(Ordering::Relaxed)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct RunningApp {
    bundle_id: String,
    window_titles: Vec<String>,
}

struct DetectInput<'a> {
    meetings_enabled: bool,
    os: &'a str,
    os_version: &'a str,
    recording: bool,
    accessibility_granted: bool,
    apps: &'a [RunningApp],
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, specta::Type)]
#[serde(rename_all = "camelCase")]
pub struct MeetingOffer {
    pub bundle_id: String,
    pub app: String,
    pub in_call: bool,
    /// English sentence locked by the Rust tests. The panel translates `app` + `inCall`.
    pub body: String,
    /// Always false. This module has no capture path.
    pub starts_capture: bool,
    /// Cleaned meeting name from the app or browser window title, when present.
    #[serde(default)]
    pub window_title: Option<String>,
}

#[derive(Default)]
struct OfferState {
    suppressed: HashSet<String>,
}

impl OfferState {
    fn dismiss(&mut self, bundle_id: &str) {
        if !bundle_id.is_empty() {
            self.suppressed.insert(bundle_id.to_string());
        }
    }

    fn decide(&mut self, input: &DetectInput<'_>) -> Option<MeetingOffer> {
        if input.recording
            || !settings::meetings_visible(input.meetings_enabled, input.os, input.os_version)
        {
            return None;
        }
        self.suppressed
            .retain(|id| input.apps.iter().any(|app| app.bundle_id == *id));
        let native = self.native_offer(input);
        if native.as_ref().is_some_and(|offer| offer.in_call) {
            return native;
        }
        let browser = self.browser_offer(input);
        if browser.as_ref().is_some_and(|offer| offer.in_call) {
            return browser;
        }
        native.or(browser)
    }

    fn native_offer(&self, input: &DetectInput<'_>) -> Option<MeetingOffer> {
        let mut first_open: Option<MeetingOffer> = None;
        if !self.suppressed.contains(ZOOM_BUNDLE) {
            if let Some(app) = find_app(input.apps, ZOOM_BUNDLE) {
                let (in_call, window_title) = zoom_window_state(app, input.accessibility_granted);
                let offer = native("zoom", ZOOM_BUNDLE, in_call, window_title);
                if offer.in_call {
                    return Some(offer);
                }
                first_open = Some(offer);
            }
        }
        for bundle_id in TEAMS_BUNDLES {
            if self.suppressed.contains(*bundle_id) {
                continue;
            }
            if let Some(app) = find_app(input.apps, bundle_id) {
                let (in_call, window_title) =
                    native_teams_window_state(app, input.accessibility_granted);
                let offer = native("teams", bundle_id, in_call, window_title);
                if offer.in_call {
                    return Some(offer);
                }
                if first_open.is_none() {
                    first_open = Some(offer);
                }
            }
        }
        first_open
    }

    fn browser_offer(&self, input: &DetectInput<'_>) -> Option<MeetingOffer> {
        // Titles are the only signal. Without Accessibility already granted there is no offer.
        if !input.accessibility_granted {
            return None;
        }
        let mut first_open: Option<MeetingOffer> = None;
        for bundle_id in MEET_BROWSERS {
            if self.suppressed.contains(*bundle_id) {
                continue;
            }
            let Some(app) = find_app(input.apps, bundle_id) else {
                continue;
            };
            if let Some(offer) = browser_offer_for_app(bundle_id, app) {
                if offer.in_call {
                    return Some(offer);
                }
                if first_open.is_none() {
                    first_open = Some(offer);
                }
            }
        }
        first_open
    }
}

fn find_app<'a>(apps: &'a [RunningApp], bundle_id: &str) -> Option<&'a RunningApp> {
    apps.iter().find(|app| app.bundle_id == bundle_id)
}

fn browser_offer_for_app(bundle_id: &str, app: &RunningApp) -> Option<MeetingOffer> {
    let mut open_offer: Option<MeetingOffer> = None;

    // Check browser-hosted Microsoft Teams windows first if any is in a call.
    let mut teams_seen = false;
    let mut teams_in_call = false;
    let mut teams_title: Option<String> = None;
    for raw in &app.window_titles {
        if let Some((in_call, cleaned)) = classify_browser_teams_title(raw) {
            teams_seen = true;
            if in_call {
                teams_in_call = true;
                if teams_title.is_none() {
                    teams_title = cleaned;
                }
            }
        }
    }
    if teams_in_call {
        return Some(native("teams", bundle_id, true, teams_title));
    }

    // Check Google Meet windows.
    let mut meet_seen = false;
    let mut meet_in_call = false;
    let mut meet_call_cleaned: Option<String> = None;
    let mut meet_open_cleaned: Option<String> = None;
    for raw in &app.window_titles {
        let stripped = strip_leading_unread_badge(strip_browser_suffix(raw));
        if meet_title(stripped) {
            meet_seen = true;
            let cleaned = clean_meet_window_title(stripped);
            if meet_call_title(stripped) {
                meet_in_call = true;
                if meet_call_cleaned.is_none() {
                    meet_call_cleaned = cleaned;
                }
            } else if meet_open_cleaned.is_none() {
                meet_open_cleaned = cleaned;
            }
        }
    }
    if meet_in_call {
        return Some(MeetingOffer {
            bundle_id: bundle_id.to_string(),
            app: "meet".to_string(),
            in_call: true,
            body: "Google Meet is in a call.".to_string(),
            starts_capture: false,
            window_title: meet_call_cleaned.or(meet_open_cleaned),
        });
    }

    if teams_seen {
        open_offer = Some(native("teams", bundle_id, false, None));
    } else if meet_seen {
        open_offer = Some(MeetingOffer {
            bundle_id: bundle_id.to_string(),
            app: "meet".to_string(),
            in_call: false,
            body: "Google Meet may be open.".to_string(),
            starts_capture: false,
            window_title: meet_open_cleaned,
        });
    }
    open_offer
}

fn zoom_window_state(app: &RunningApp, accessibility_granted: bool) -> (bool, Option<String>) {
    if !accessibility_granted {
        return (false, None);
    }
    let mut in_call = false;
    let mut call_title: Option<String> = None;
    let mut named_title: Option<String> = None;
    for raw in &app.window_titles {
        let trimmed = strip_leading_unread_badge(raw.trim());
        let is_call = trimmed.contains("Zoom Meeting") || trimmed.contains("Zoom Webinar");
        let cleaned = clean_zoom_window_title(trimmed);
        if is_call {
            in_call = true;
            if call_title.is_none() {
                call_title = cleaned;
            }
        } else if named_title.is_none() {
            named_title = cleaned;
        }
    }
    let window_title = if in_call {
        call_title.or(named_title)
    } else {
        named_title
    };
    (in_call, window_title)
}

fn native_teams_window_state(
    app: &RunningApp,
    accessibility_granted: bool,
) -> (bool, Option<String>) {
    if !accessibility_granted {
        return (false, None);
    }
    let mut in_call = false;
    let mut call_title: Option<String> = None;
    for raw in &app.window_titles {
        let trimmed = strip_leading_unread_badge(raw.trim());
        if let Some((is_call, cleaned)) = classify_teams_core_title(trimmed, false) {
            if is_call {
                in_call = true;
                if call_title.is_none() {
                    call_title = cleaned;
                }
            }
        }
    }
    (in_call, call_title)
}

fn classify_browser_teams_title(raw: &str) -> Option<(bool, Option<String>)> {
    let stripped = strip_leading_unread_badge(strip_browser_suffix(raw));
    classify_teams_core_title(stripped, true)
}

fn classify_teams_core_title(
    title: &str,
    require_teams_suffix: bool,
) -> Option<(bool, Option<String>)> {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some((prefix, explicit_meeting)) = strip_teams_suffix(trimmed) {
        let prefix = prefix.trim();
        if explicit_meeting {
            let cleaned = finalize_meeting_window_title(prefix);
            return Some((true, cleaned));
        }
        if is_teams_non_call_view(prefix) {
            return Some((false, None));
        }
        if prefix.contains(TEAMS_CALL_MARK) {
            let cleaned = finalize_meeting_window_title(prefix);
            return Some((true, cleaned));
        }
        let cleaned = finalize_meeting_window_title(prefix);
        return Some((cleaned.is_some(), cleaned));
    }
    if require_teams_suffix {
        return None;
    }
    if trimmed.contains(TEAMS_CALL_MARK) {
        let cleaned = finalize_meeting_window_title(trimmed);
        return Some((true, cleaned));
    }
    None
}

fn strip_browser_suffix(title: &str) -> &str {
    let mut s = title.trim();
    const BROWSER_MARKERS: &[&str] = &[
        " - Google Chrome",
        " – Google Chrome",
        " — Google Chrome",
        " - Microsoft Edge",
        " – Microsoft Edge",
        " — Microsoft Edge",
        " - Brave",
        " – Brave",
        " — Brave",
        " - Mozilla Firefox",
        " – Mozilla Firefox",
        " — Mozilla Firefox",
        " - Safari",
        " – Safari",
        " — Safari",
        " - Arc",
        " – Arc",
        " — Arc",
    ];
    for marker in BROWSER_MARKERS {
        if let Some(idx) = rfind_ascii_case_insensitive(s, marker) {
            let after = &s[idx + marker.len()..];
            if after.is_empty()
                || after.starts_with(" - ")
                || after.starts_with(" – ")
                || after.starts_with(" — ")
                || after.starts_with(" (")
            {
                s = s[..idx].trim_end();
                break;
            }
        }
    }
    for audio_suffix in [
        " - Audio playing",
        " – Audio playing",
        " - Audio muted",
        " – Audio muted",
    ] {
        if let Some(prefix) = strip_suffix_ascii_case_insensitive(s, audio_suffix) {
            s = prefix.trim_end();
        }
    }
    s
}

fn strip_leading_unread_badge(mut title: &str) -> &str {
    loop {
        let trimmed = title.trim_start();
        let bytes = trimmed.as_bytes();
        let close = match bytes.first() {
            Some(b'(') => b')',
            Some(b'[') => b']',
            _ => return trimmed,
        };
        let Some(end) = bytes.iter().position(|&b| b == close) else {
            return trimmed;
        };
        if end <= 1
            || !bytes[1..end]
                .iter()
                .all(|b| b.is_ascii_digit() || *b == b'+')
        {
            return trimmed;
        }
        let rest = &trimmed[end + 1..];
        if !rest.starts_with(' ') {
            return trimmed;
        }
        title = rest.trim_start();
    }
}

fn strip_teams_suffix(title: &str) -> Option<(&str, bool)> {
    const MEETING_SUFFIXES: &[&str] = &[
        " | Microsoft Teams Meeting",
        " - Microsoft Teams Meeting",
        " – Microsoft Teams Meeting",
        " — Microsoft Teams Meeting",
        " | Teams Meeting",
        " - Teams Meeting",
    ];
    for suffix in MEETING_SUFFIXES {
        if let Some(prefix) = strip_suffix_ascii_case_insensitive(title, suffix) {
            return Some((prefix.trim_end(), true));
        }
    }
    if title.eq_ignore_ascii_case("Microsoft Teams Meeting") {
        return Some(("", true));
    }
    const APP_SUFFIXES: &[&str] = &[
        " | Microsoft Teams",
        " - Microsoft Teams",
        " – Microsoft Teams",
        " — Microsoft Teams",
        " | Microsoft Teams (work or school)",
        " - Microsoft Teams (work or school)",
        " | Microsoft Teams classic",
        " - Microsoft Teams classic",
    ];
    for suffix in APP_SUFFIXES {
        if let Some(prefix) = strip_suffix_ascii_case_insensitive(title, suffix) {
            let prefix = prefix.trim_end();
            let prefix = strip_suffix_ascii_case_insensitive(prefix, " (Meeting)")
                .map(str::trim_end)
                .unwrap_or(prefix);
            return Some((prefix, false));
        }
    }
    if title.eq_ignore_ascii_case("Microsoft Teams")
        || title.eq_ignore_ascii_case("Microsoft Teams (work or school)")
        || title.eq_ignore_ascii_case("Microsoft Teams classic")
    {
        return Some(("", false));
    }
    None
}

fn is_teams_non_call_view(prefix: &str) -> bool {
    let trimmed = prefix.trim();
    if trimmed.is_empty() {
        return true;
    }
    let first_segment = trimmed
        .split('|')
        .next()
        .unwrap_or(trimmed)
        .trim()
        .to_ascii_lowercase();
    matches!(
        first_segment.as_str(),
        "" | "chat"
            | "activity"
            | "calendar"
            | "calls"
            | "teams"
            | "files"
            | "apps"
            | "assignments"
            | "feed"
            | "home"
            | "settings"
            | "people"
            | "wiki"
            | "meet"
            | "notifications"
            | "search"
            | "microsoft teams"
            | "sign in"
            | "loading"
    )
}

fn clean_zoom_window_title(title: &str) -> Option<String> {
    let trimmed = title.trim();
    if trimmed.is_empty() {
        return None;
    }
    for prefix in [
        "Zoom Meeting - ",
        "Zoom Meeting – ",
        "Zoom Meeting — ",
        "Zoom Meeting | ",
        "Zoom Meeting: ",
        "Zoom Webinar - ",
        "Zoom Webinar – ",
        "Zoom Webinar — ",
        "Zoom Webinar | ",
        "Zoom Webinar: ",
    ] {
        if let Some(rest) = strip_prefix_ascii_case_insensitive(trimmed, prefix) {
            return finalize_meeting_window_title(rest);
        }
    }
    for suffix in [
        " - Zoom Meeting",
        " – Zoom Meeting",
        " — Zoom Meeting",
        " | Zoom Meeting",
        " - Zoom Webinar",
        " – Zoom Webinar",
        " — Zoom Webinar",
        " | Zoom Webinar",
        " - Zoom Workplace",
        " – Zoom Workplace",
        " — Zoom Workplace",
        " | Zoom Workplace",
        " - Zoom",
        " – Zoom",
        " — Zoom",
        " | Zoom",
    ] {
        if let Some(rest) = strip_suffix_ascii_case_insensitive(trimmed, suffix) {
            if is_zoom_non_call_view(rest) {
                return None;
            }
            return finalize_meeting_window_title(rest);
        }
    }
    None
}

fn is_zoom_non_call_view(prefix: &str) -> bool {
    let lower = prefix.trim().to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "" | "zoom"
            | "zoom workplace"
            | "zoom meeting"
            | "zoom webinar"
            | "home"
            | "settings"
            | "preferences"
            | "chat"
            | "team chat"
            | "mail"
            | "calendar"
            | "meetings"
            | "contacts"
            | "clips"
            | "whiteboards"
            | "notes"
            | "sign in"
    )
}

fn clean_meet_window_title(title: &str) -> Option<String> {
    let trimmed = title.trim();
    if let Some(rest) = trimmed.strip_prefix("Meet - ") {
        let rest = rest.trim();
        if is_bare_meet_code(rest) {
            return None;
        }
        return finalize_meeting_window_title(rest);
    }
    for suffix in [
        " - Google Meet",
        " – Google Meet",
        " — Google Meet",
        " | Google Meet",
    ] {
        if let Some(prefix) = strip_suffix_ascii_case_insensitive(trimmed, suffix) {
            return finalize_meeting_window_title(prefix);
        }
    }
    None
}

fn is_bare_meet_code(s: &str) -> bool {
    let bytes = s.trim().as_bytes();
    bytes.len() == 12
        && bytes[0..3].iter().all(|b| b.is_ascii_lowercase())
        && bytes[3] == b'-'
        && bytes[4..8].iter().all(|b| b.is_ascii_lowercase())
        && bytes[8] == b'-'
        && bytes[9..12].iter().all(|b| b.is_ascii_lowercase())
}

fn finalize_meeting_window_title(raw: &str) -> Option<String> {
    let cleaned: String = raw
        .trim()
        .trim_matches(|c: char| matches!(c, '-' | '–' | '—' | '|' | ':' | '·'))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if cleaned.is_empty() {
        return None;
    }
    let lower = cleaned.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "meeting"
            | "meetings"
            | "call"
            | "untitled"
            | "untitled meeting"
            | "zoom"
            | "zoom meeting"
            | "zoom workplace"
            | "zoom webinar"
            | "teams"
            | "microsoft teams"
            | "microsoft teams meeting"
            | "google meet"
            | "meet"
            | "new tab"
    ) {
        return None;
    }
    if crate::meeting_pipeline::is_generic_or_duration_title(&cleaned) {
        return None;
    }
    // Reject bare numeric meeting IDs like "123 456 7890" or "Meeting ID: 123 456 7890".
    let id_body = strip_prefix_ascii_case_insensitive(&cleaned, "meeting id:")
        .or_else(|| strip_prefix_ascii_case_insensitive(&cleaned, "id:"))
        .unwrap_or(&cleaned)
        .trim();
    if !id_body.is_empty()
        && id_body
            .chars()
            .all(|c| c.is_ascii_digit() || matches!(c, ' ' | '-' | '_'))
    {
        return None;
    }
    Some(cleaned)
}

fn rfind_ascii_case_insensitive(haystack: &str, needle: &str) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() {
        return None;
    }
    let h = haystack.as_bytes();
    let n = needle.as_bytes();
    (0..=h.len() - n.len()).rev().find(|&i| {
        haystack.is_char_boundary(i)
            && haystack.is_char_boundary(i + n.len())
            && h[i..i + n.len()].eq_ignore_ascii_case(n)
    })
}

fn strip_suffix_ascii_case_insensitive<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    if suffix.len() > s.len() {
        return None;
    }
    let split = s.len() - suffix.len();
    if s.is_char_boundary(split) && s[split..].eq_ignore_ascii_case(suffix) {
        Some(&s[..split])
    } else {
        None
    }
}

fn strip_prefix_ascii_case_insensitive<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if prefix.len() > s.len() {
        return None;
    }
    if s.is_char_boundary(prefix.len()) && s[..prefix.len()].eq_ignore_ascii_case(prefix) {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

/// Pure helper that extracts the best cleaned meeting window title from running apps,
/// ignoring offer dismissal suppression. Prefers active calls over idle open meeting tabs.
fn detect_meeting_window_title(accessibility_granted: bool, apps: &[RunningApp]) -> Option<String> {
    if !accessibility_granted {
        return None;
    }
    let mut open_fallback: Option<String> = None;

    if let Some(app) = find_app(apps, ZOOM_BUNDLE) {
        let (in_call, title) = zoom_window_state(app, true);
        if in_call {
            if let Some(t) = title {
                return Some(t);
            }
        } else if open_fallback.is_none() {
            open_fallback = title;
        }
    }

    for bundle_id in TEAMS_BUNDLES {
        if let Some(app) = find_app(apps, bundle_id) {
            let (in_call, title) = native_teams_window_state(app, true);
            if in_call {
                if let Some(t) = title {
                    return Some(t);
                }
            }
        }
    }

    for bundle_id in MEET_BROWSERS {
        let Some(app) = find_app(apps, bundle_id) else {
            continue;
        };
        if let Some(offer) = browser_offer_for_app(bundle_id, app) {
            if offer.in_call {
                if let Some(t) = offer.window_title {
                    return Some(t);
                }
            } else if open_fallback.is_none() {
                open_fallback = offer.window_title;
            }
        }
    }

    open_fallback
}

/// Read any cleaned meeting window title cached on the latest offer without blocking on AX.
pub fn cached_offer_window_title(app: &AppHandle) -> Option<String> {
    let runtime = app.try_state::<OfferRuntime>()?;
    let title = lock(&runtime.last)
        .as_ref()
        .and_then(|offer| offer.window_title.clone());
    title
}

/// Snapshot running apps and return a cleaned meeting window title if one is open/in a call.
pub fn detect_live_window_title() -> Option<String> {
    let (accessibility_granted, apps) = snapshot_running_apps();
    detect_meeting_window_title(accessibility_granted, &apps)
}

fn meet_title(title: &str) -> bool {
    title.starts_with("Meet - ") || title.contains("Google Meet")
}

fn meet_call_title(title: &str) -> bool {
    let Some(rest) = title.strip_prefix("Meet - ") else {
        return false;
    };
    let bytes = rest.as_bytes();
    if bytes.len() < 12 {
        return false;
    }
    let is_lower = |b: u8| b.is_ascii_lowercase();
    let code_ok = bytes[0..3].iter().all(|&b| is_lower(b))
        && bytes[3] == b'-'
        && bytes[4..8].iter().all(|&b| is_lower(b))
        && bytes[8] == b'-'
        && bytes[9..12].iter().all(|&b| is_lower(b));
    if !code_ok {
        return false;
    }
    match bytes.get(12) {
        None => true,
        Some(&b) => !matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-'),
    }
}

fn native(app: &str, bundle_id: &str, in_call: bool, window_title: Option<String>) -> MeetingOffer {
    let body = match (app, in_call) {
        ("zoom", true) => "Zoom is in a call.",
        ("zoom", false) => "Zoom is open.",
        ("teams", true) => "Teams is in a call.",
        _ => "Teams is open.",
    };
    MeetingOffer {
        bundle_id: bundle_id.to_string(),
        app: app.to_string(),
        in_call,
        body: body.to_string(),
        starts_capture: false,
        window_title,
    }
}

#[cfg(target_os = "macos")]
fn wants_titles(bundle_id: &str) -> bool {
    bundle_id == ZOOM_BUNDLE
        || TEAMS_BUNDLES.contains(&bundle_id)
        || MEET_BROWSERS.contains(&bundle_id)
}

pub struct OfferRuntime {
    state: Mutex<OfferState>,
    last: Mutex<Option<MeetingOffer>>,
    /// One publish at a time. A poll that already chose an offer must not emit it after Not now.
    publish_lock: Mutex<()>,
}

impl OfferRuntime {
    fn new() -> Self {
        Self {
            state: Mutex::new(OfferState::default()),
            last: Mutex::new(None),
            publish_lock: Mutex::new(()),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|err| err.into_inner())
}

/// Start the 5-second poll. No-op on the headless path; `setup` calls this only for the GUI.
pub fn install(app: &AppHandle) {
    app.manage(OfferRuntime::new());
    OFFER_POLL_RUNNING.store(true, Ordering::Relaxed);
    let app = app.clone();
    if let Err(err) = std::thread::Builder::new()
        .name("meetings-offer".into())
        .spawn(move || poll_loop(app))
    {
        log::warn!("meetings offer poll did not start: {err}");
    }
}

pub fn stop_offer_poll() {
    OFFER_POLL_RUNNING.store(false, Ordering::Relaxed);
}

fn poll_loop(app: AppHandle) {
    while OFFER_POLL_RUNNING.load(Ordering::Relaxed) {
        publish(&app);
        for _ in 0..POLL_SECS {
            if !OFFER_POLL_RUNNING.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

fn publish(app: &AppHandle) {
    let Some(runtime) = app.try_state::<OfferRuntime>() else {
        return;
    };
    let _one = lock(&runtime.publish_lock);
    publish_locked(app, &runtime);
}

fn is_recording_for_state(
    controller_state: Option<crate::meeting_controller::MeetingState>,
) -> bool {
    meeting_is_recording()
        || matches!(
            controller_state,
            Some(
                crate::meeting_controller::MeetingState::Recording
                    | crate::meeting_controller::MeetingState::Stopping
            )
        )
}

fn publish_locked(app: &AppHandle, runtime: &OfferRuntime) {
    let enabled = settings::get_settings(app).meetings_enabled;
    let os = tauri_plugin_os::platform();
    let version = tauri_plugin_os::version().to_string();
    publish_with(
        app,
        runtime,
        enabled,
        crate::meeting_controller::state(app),
        os,
        &version,
        snapshot_running_apps,
    );
}

fn publish_with<R: tauri::Runtime>(
    app: &AppHandle<R>,
    runtime: &OfferRuntime,
    enabled: bool,
    controller_state: Option<crate::meeting_controller::MeetingState>,
    os: &str,
    version: &str,
    snapshot: impl FnOnce() -> (bool, Vec<RunningApp>),
) {
    let state = controller_state.or_else(|| {
        app.try_state::<std::sync::Arc<crate::meeting_controller::MeetingController>>()
            .map(|controller| controller.state())
    });
    let recording = is_recording_for_state(state);
    if recording || !settings::meetings_visible(enabled, os, version) {
        emit_if_changed(app, runtime, None);
        return;
    }
    let (accessibility_granted, apps) = snapshot();
    let offer = lock(&runtime.state).decide(&DetectInput {
        meetings_enabled: enabled,
        os,
        os_version: version,
        recording,
        accessibility_granted,
        apps: &apps,
    });
    emit_if_changed(app, runtime, offer);
}

fn emit_if_changed<R: tauri::Runtime>(
    app: &AppHandle<R>,
    runtime: &OfferRuntime,
    next: Option<MeetingOffer>,
) {
    if *lock(&runtime.last) == next {
        return;
    }
    if let Err(err) = app.emit("meetings-offer", &next) {
        log::warn!("Could not emit the meetings offer: {err}");
        return;
    }
    *lock(&runtime.last) = next;
}

#[tauri::command]
#[specta::specta]
pub fn current_meeting_offer(app: AppHandle) -> Result<Option<MeetingOffer>, String> {
    let runtime = app
        .try_state::<OfferRuntime>()
        .ok_or_else(|| "meetings offer is not running".to_string())?;
    let offer = lock(&runtime.last).clone();
    Ok(offer)
}

// `async`: Tauri runs plain sync commands on the main thread, and the snapshot below can wait
// seconds on an unresponsive app's Accessibility reply.
#[tauri::command(async)]
#[specta::specta]
pub fn dismiss_meeting_offer(app: AppHandle, bundle_id: String) -> Result<(), String> {
    let runtime = app
        .try_state::<OfferRuntime>()
        .ok_or_else(|| "meetings offer is not running".to_string())?;
    let _one = lock(&runtime.publish_lock);
    lock(&runtime.state).dismiss(&bundle_id);
    publish_locked(&app, &runtime);
    Ok(())
}

fn snapshot_running_apps() -> (bool, Vec<RunningApp>) {
    #[cfg(target_os = "macos")]
    {
        macos::snapshot()
    }
    #[cfg(not(target_os = "macos"))]
    {
        (false, Vec::new())
    }
}

/// Running apps come from `NSWorkspace`. Window titles are read only when
/// `AXIsProcessTrusted` is already true. That call does not prompt.
/// `AXIsProcessTrustedWithOptions` is never called.
#[cfg(target_os = "macos")]
mod macos {
    use super::{wants_titles, RunningApp};
    use std::ffi::{c_char, c_void, CStr};

    #[link(name = "objc", kind = "dylib")]
    extern "C" {
        fn objc_msgSend();
        fn objc_autoreleasePoolPush() -> *mut c_void;
        fn objc_autoreleasePoolPop(pool: *mut c_void);
        fn sel_registerName(name: *const c_char) -> *mut c_void;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        fn CFGetTypeID(cf: *const c_void) -> usize;
        fn CFStringGetTypeID() -> usize;
        fn CFStringCreateWithCString(
            alloc: *const c_void,
            c_str: *const c_char,
            encoding: u32,
        ) -> *const c_void;
        fn CFStringGetLength(the_string: *const c_void) -> isize;
        fn CFStringGetMaximumSizeForEncoding(length: isize, encoding: u32) -> isize;
        fn CFStringGetCString(
            the_string: *const c_void,
            buffer: *mut c_char,
            buffer_size: isize,
            encoding: u32,
        ) -> u8;
        fn CFArrayGetCount(array: *const c_void) -> isize;
        fn CFArrayGetValueAtIndex(array: *const c_void, index: isize) -> *const c_void;
        fn CFRelease(cf: *const c_void);
    }

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXIsProcessTrusted() -> u8;
        fn AXUIElementCreateApplication(pid: i32) -> *mut c_void;
        fn AXUIElementSetMessagingTimeout(element: *mut c_void, timeout_in_seconds: f32) -> i32;
        fn AXUIElementCopyAttributeValue(
            element: *mut c_void,
            attribute: *const c_void,
            value: *mut *const c_void,
        ) -> i32;
    }

    #[link(name = "AppKit", kind = "framework")]
    extern "C" {
        #[link_name = "OBJC_CLASS_$_NSWorkspace"]
        static OBJC_CLASS_NSWorkspace: u8;
    }

    const UTF8: u32 = 0x0800_0100;

    struct Pool(*mut c_void);

    impl Drop for Pool {
        fn drop(&mut self) {
            unsafe { objc_autoreleasePoolPop(self.0) }
        }
    }

    fn sel(name: &str) -> *mut c_void {
        let c = std::ffi::CString::new(name).expect("selector");
        unsafe { sel_registerName(c.as_ptr()) }
    }

    /// `objc_msgSend` has to be cast to the real argument types. Apple's header says so.
    unsafe fn msg0(recv: *mut c_void, selector: *mut c_void) -> *mut c_void {
        unsafe {
            type F = unsafe extern "C" fn(*mut c_void, *mut c_void) -> *mut c_void;
            let f: F = std::mem::transmute::<*const (), F>(objc_msgSend as *const ());
            f(recv, selector)
        }
    }

    unsafe fn msg_usize(recv: *mut c_void, selector: *mut c_void) -> usize {
        unsafe {
            type F = unsafe extern "C" fn(*mut c_void, *mut c_void) -> usize;
            let f: F = std::mem::transmute::<*const (), F>(objc_msgSend as *const ());
            f(recv, selector)
        }
    }

    unsafe fn msg_i32(recv: *mut c_void, selector: *mut c_void) -> i32 {
        unsafe {
            type F = unsafe extern "C" fn(*mut c_void, *mut c_void) -> i32;
            let f: F = std::mem::transmute::<*const (), F>(objc_msgSend as *const ());
            f(recv, selector)
        }
    }

    unsafe fn msg1(recv: *mut c_void, selector: *mut c_void, index: usize) -> *mut c_void {
        unsafe {
            type F = unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void;
            let f: F = std::mem::transmute::<*const (), F>(objc_msgSend as *const ());
            f(recv, selector, index)
        }
    }

    pub(super) fn cf_string(value: *const c_void) -> Option<String> {
        if value.is_null() {
            return None;
        }
        if unsafe { CFGetTypeID(value) != CFStringGetTypeID() } {
            return None;
        }
        let char_len = unsafe { CFStringGetLength(value) };
        if char_len <= 0 {
            return None;
        }
        let max_bytes =
            unsafe { CFStringGetMaximumSizeForEncoding(char_len, UTF8) }.checked_add(1)?;
        if max_bytes <= 1 {
            return None;
        }
        let mut buf = vec![0u8; max_bytes as usize];
        let ok = unsafe {
            CFStringGetCString(
                value,
                buf.as_mut_ptr() as *mut c_char,
                buf.len() as isize,
                UTF8,
            )
        };
        if ok == 0 {
            return None;
        }
        let text = unsafe { CStr::from_ptr(buf.as_ptr() as *const c_char) };
        let owned = text.to_string_lossy().into_owned();
        if owned.is_empty() {
            None
        } else {
            Some(owned)
        }
    }

    pub(super) unsafe fn window_titles(pid: i32) -> Vec<String> {
        // SAFETY: `ax_windows`, `ax_title`, `element`, `windows` and each `title` come from
        // Create/Copy calls, so we own them (+1) and release each non-null ref once. Array items
        // are borrowed (+0) from `windows`, read only while it is alive, at indexes below count.
        unsafe {
            let ax_windows = CFStringCreateWithCString(
                std::ptr::null(),
                b"AXWindows\0".as_ptr() as *const c_char,
                UTF8,
            );
            let ax_title = CFStringCreateWithCString(
                std::ptr::null(),
                b"AXTitle\0".as_ptr() as *const c_char,
                UTF8,
            );
            if ax_windows.is_null() || ax_title.is_null() {
                if !ax_windows.is_null() {
                    CFRelease(ax_windows);
                }
                if !ax_title.is_null() {
                    CFRelease(ax_title);
                }
                return Vec::new();
            }
            let element = AXUIElementCreateApplication(pid);
            if element.is_null() {
                CFRelease(ax_windows);
                CFRelease(ax_title);
                return Vec::new();
            }
            let _ = AXUIElementSetMessagingTimeout(element, 0.5);
            let mut windows: *const c_void = std::ptr::null();
            let err = AXUIElementCopyAttributeValue(element, ax_windows, &mut windows);
            CFRelease(element);
            CFRelease(ax_windows);
            if err != 0 || windows.is_null() {
                CFRelease(ax_title);
                return Vec::new();
            }
            let count = CFArrayGetCount(windows);
            let mut titles = Vec::new();
            for index in 0..count {
                let window = CFArrayGetValueAtIndex(windows, index);
                if window.is_null() {
                    continue;
                }
                let mut title: *const c_void = std::ptr::null();
                let title_err =
                    AXUIElementCopyAttributeValue(window as *mut c_void, ax_title, &mut title);
                if title_err == 0 && !title.is_null() {
                    if CFGetTypeID(title) == CFStringGetTypeID() {
                        if let Some(text) = cf_string(title) {
                            titles.push(text);
                        }
                    }
                    CFRelease(title);
                }
            }
            CFRelease(windows);
            CFRelease(ax_title);
            titles
        }
    }

    pub fn snapshot() -> (bool, Vec<RunningApp>) {
        let _pool = Pool(unsafe { objc_autoreleasePoolPush() });
        // Trusted check only. The prompt variant is intentionally not linked.
        let granted = unsafe { AXIsProcessTrusted() != 0 };
        let class = std::ptr::addr_of!(OBJC_CLASS_NSWorkspace) as *mut c_void;
        let workspace = unsafe { msg0(class, sel("sharedWorkspace")) };
        let running = unsafe { msg0(workspace, sel("runningApplications")) };
        if workspace.is_null() || running.is_null() {
            return (granted, Vec::new());
        }
        let count = unsafe { msg_usize(running, sel("count")) };
        let mut apps: Vec<RunningApp> = Vec::new();
        for index in 0..count {
            let app = unsafe { msg1(running, sel("objectAtIndex:"), index) };
            if app.is_null() {
                continue;
            }
            let bundle = unsafe { msg0(app, sel("bundleIdentifier")) };
            let Some(bundle_id) = cf_string(bundle) else {
                continue;
            };
            let pid = unsafe { msg_i32(app, sel("processIdentifier")) };
            let window_titles = if granted && wants_titles(&bundle_id) {
                unsafe { window_titles(pid) }
            } else {
                Vec::new()
            };
            if let Some(existing) = apps.iter_mut().find(|item| item.bundle_id == bundle_id) {
                existing.window_titles.extend(window_titles);
            } else {
                apps.push(RunningApp {
                    bundle_id,
                    window_titles,
                });
            }
        }
        (granted, apps)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn app(bundle_id: &str, titles: &[&str]) -> RunningApp {
        RunningApp {
            bundle_id: bundle_id.to_string(),
            window_titles: titles.iter().map(|title| (*title).to_string()).collect(),
        }
    }

    fn input<'a>(
        enabled: bool,
        version: &'a str,
        recording: bool,
        accessibility_granted: bool,
        apps: &'a [RunningApp],
    ) -> DetectInput<'a> {
        DetectInput {
            meetings_enabled: enabled,
            os: "macos",
            os_version: version,
            recording,
            accessibility_granted,
            apps,
        }
    }

    #[test]
    fn offer_never_starts_capture() {
        let mut state = OfferState::default();
        let zoom = vec![app(ZOOM_BUNDLE, &["Zoom Meeting"])];
        let offer = state
            .decide(&input(true, "14.4", false, true, &zoom))
            .expect("zoom running is an offer");
        assert_eq!(offer.app, "zoom");
        assert_eq!(offer.bundle_id, ZOOM_BUNDLE);
        assert_eq!(offer.body, "Zoom is in a call.");
        assert!(offer.in_call);
        assert!(!offer.starts_capture);

        // Accessibility not already granted: do not read the call title, and do not ask.
        let open = state
            .decide(&input(true, "14.4.1", false, false, &zoom))
            .expect("zoom still offers without accessibility");
        assert_eq!(open.body, "Zoom is open.");
        assert!(!open.in_call);
        assert!(!open.starts_capture);

        let meet_too = vec![
            app(ZOOM_BUNDLE, &["Zoom"]),
            app("com.google.Chrome", &["Google Meet"]),
        ];
        let one = state
            .decide(&input(true, "15.0", false, true, &meet_too))
            .expect("one offer");
        assert_eq!(one.app, "zoom");
        assert_eq!(one.body, "Zoom is open.");

        state.dismiss(ZOOM_BUNDLE);
        assert!(
            state
                .decide(&input(true, "14.4", false, true, &zoom))
                .is_none(),
            "not now suppresses that bundle id while the process is still running"
        );

        let gone: Vec<RunningApp> = Vec::new();
        assert!(state
            .decide(&input(true, "14.4", false, true, &gone))
            .is_none());
        let again = state
            .decide(&input(true, "14.4", false, true, &zoom))
            .expect("suppression lifts once the bundle id leaves the process list");
        assert_eq!(again.bundle_id, ZOOM_BUNDLE);
        assert!(!again.starts_capture);
    }

    #[test]
    fn meet_offer_claims_a_call_only_for_a_meeting_code_title() {
        let mut state = OfferState::default();
        let chrome = vec![app("com.google.Chrome", &["Weekly - Google Meet"])];
        let offer = state
            .decide(&input(true, "14.4", false, true, &chrome))
            .expect("a meet title is an offer");
        assert_eq!(offer.app, "meet");
        assert_eq!(offer.bundle_id, "com.google.Chrome");
        assert_eq!(offer.body, "Google Meet may be open.");
        assert!(!offer.in_call);
        assert!(!offer.starts_capture);

        let bare = vec![app("com.google.Chrome", &["Google Meet"])];
        let bare_offer = state
            .decide(&input(true, "14.4", false, true, &bare))
            .expect("a bare meet tab is an offer");
        assert_eq!(bare_offer.app, "meet");
        assert_eq!(bare_offer.body, "Google Meet may be open.");
        assert!(!bare_offer.body.contains("in a call"));
        assert!(!bare_offer.in_call);
        assert!(!bare_offer.starts_capture);

        let safari_tab = vec![app("com.apple.Safari", &["Meet - abc-defg-hij"])];
        let safari_offer = state
            .decide(&input(true, "14.4", false, true, &safari_tab))
            .expect("Meet - code in Safari is a call offer");
        assert_eq!(safari_offer.body, "Google Meet is in a call.");
        assert!(safari_offer.in_call);

        let chrome_tab = vec![app("com.google.Chrome", &["Meet - abc-defg-hij"])];
        let chrome_offer = state
            .decide(&input(true, "14.4", false, true, &chrome_tab))
            .expect("Meet - code in Chrome is a call offer");
        assert_eq!(chrome_offer.body, "Google Meet is in a call.");
        assert!(chrome_offer.in_call);

        let closed = vec![app("com.google.Chrome", &["Inbox - Gmail"])];
        assert!(state
            .decide(&input(true, "14.4", false, true, &closed))
            .is_none());

        let other_browser = vec![app("com.operasoftware.Opera", &["Google Meet"])];
        assert!(state
            .decide(&input(true, "14.4", false, true, &other_browser))
            .is_none());

        assert!(
            state
                .decide(&input(true, "14.4", false, false, &chrome))
                .is_none(),
            "without accessibility the detector does not read titles and does not ask"
        );
    }

    #[test]
    fn meet_call_title_needs_the_code_shape() {
        assert!(meet_call_title("Meet - abc-defg-hij"));
        for title in [
            "Meet - ",
            "Meet - abc",
            "Meet - ABC-DEFG-HIJ",
            "Meet - abcd-efg-hij",
            "Meet - abc-defg-hijk",
            "Meet - abc-defg-hij1",
            "Let's Meet - abc-defg-hij",
            "Google Meet",
        ] {
            assert!(!meet_call_title(title), "unexpected match for {title:?}");
        }
    }

    #[test]
    fn detector_does_nothing_when_disabled_or_os_too_old() {
        let mut state = OfferState::default();
        let zoom = vec![app(ZOOM_BUNDLE, &["Zoom Meeting"])];
        assert!(state
            .decide(&input(false, "14.4", false, true, &zoom))
            .is_none());
        assert!(state
            .decide(&input(true, "14.3", false, true, &zoom))
            .is_none());
        assert!(state
            .decide(&input(true, "14.3.1", false, true, &zoom))
            .is_none());
        assert!(state
            .decide(&input(true, "10.15.7", false, true, &zoom))
            .is_none());
        assert!(state
            .decide(&input(true, "14.4", true, true, &zoom))
            .is_none());
        assert!(state.suppressed.is_empty());
        assert!(state
            .decide(&input(true, "14.4", false, true, &zoom))
            .is_some());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_window_titles_and_snapshot_link_without_ax_statics() {
        let _ = unsafe { macos::window_titles(std::process::id() as i32) };
        let _ = macos::snapshot();
    }

    struct MeetingRecordingGuard {
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl MeetingRecordingGuard {
        fn acquire() -> Self {
            let _lock = crate::managers::meetings::test_lock();
            set_meeting_recording(false);
            Self { _lock }
        }
    }

    impl Drop for MeetingRecordingGuard {
        fn drop(&mut self) {
            set_meeting_recording(false);
        }
    }

    #[test]
    fn recording_controller_emits_no_offer_and_clears_active_offer() {
        use crate::meeting_controller::{MeetingController, MeetingState};
        use std::sync::Arc;
        use tauri::Listener;

        let _recording_guard = MeetingRecordingGuard::acquire();

        let mock = tauri::test::mock_builder()
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock app");
        let controller = Arc::new(MeetingController::default());
        mock.manage(controller.clone());

        let emitted: Arc<Mutex<Vec<Option<MeetingOffer>>>> = Arc::new(Mutex::new(Vec::new()));
        let emitted_sink = emitted.clone();
        mock.listen("meetings-offer", move |event| {
            let payload: Option<MeetingOffer> =
                serde_json::from_str(event.payload()).expect("offer payload");
            emitted_sink.lock().unwrap().push(payload);
        });

        let zoom = vec![app(ZOOM_BUNDLE, &["Zoom Meeting"])];

        // 1. Fresh runtime while controller is Recording: never snapshots, emits nothing.
        controller.open_consent();
        controller.confirm_start().expect("start meeting");
        assert_eq!(controller.state(), MeetingState::Recording);

        let fresh_runtime = OfferRuntime::new();
        let mut snapshot_calls = 0usize;
        publish_with(
            mock.handle(),
            &fresh_runtime,
            true,
            None,
            "macos",
            "14.4",
            || {
                snapshot_calls += 1;
                (true, zoom.clone())
            },
        );
        assert_eq!(snapshot_calls, 0, "must not poll apps while recording");
        assert!(
            emitted.lock().unwrap().is_empty(),
            "no offer may be emitted while MeetingController is Recording"
        );
        assert!(lock(&fresh_runtime.last).is_none());

        // 2. An already-shown offer clears to None as soon as Recording begins.
        controller.stop();
        assert_eq!(controller.state(), MeetingState::Idle);
        let active_runtime = OfferRuntime::new();
        publish_with(
            mock.handle(),
            &active_runtime,
            true,
            None,
            "macos",
            "14.4",
            || (true, zoom.clone()),
        );
        assert_eq!(emitted.lock().unwrap().len(), 1);
        assert!(emitted.lock().unwrap()[0].is_some());

        controller.open_consent();
        controller.confirm_start().expect("start second meeting");
        publish_with(
            mock.handle(),
            &active_runtime,
            true,
            None,
            "macos",
            "14.4",
            || (true, zoom.clone()),
        );
        assert_eq!(emitted.lock().unwrap().len(), 2);
        assert_eq!(emitted.lock().unwrap()[1], None);
        assert!(is_recording_for_state(Some(MeetingState::Stopping)));
        assert!(!is_recording_for_state(Some(MeetingState::ConsentOpen)));
        controller.stop();
    }

    #[test]
    fn in_call_offer_outranks_idle_open_app() {
        let mut state = OfferState::default();
        let idle_zoom_and_teams_call = vec![
            app(ZOOM_BUNDLE, &["Zoom"]),
            app(
                "com.microsoft.teams2",
                &["Sprint Review | Microsoft Teams Meeting"],
            ),
        ];
        let offer = state
            .decide(&input(true, "14.4", false, true, &idle_zoom_and_teams_call))
            .expect("active Teams call should be offered");
        assert_eq!(offer.app, "teams");
        assert_eq!(offer.bundle_id, "com.microsoft.teams2");
        assert!(offer.in_call);
        assert_eq!(offer.body, "Teams is in a call.");

        let both_teams = vec![
            app("com.microsoft.teams2", &["Chat"]),
            app("com.microsoft.teams", &["Daily Sync Meeting"]),
        ];
        let second = state
            .decide(&input(true, "14.4", false, true, &both_teams))
            .expect("classic Teams in call outranks idle new Teams");
        assert_eq!(second.bundle_id, "com.microsoft.teams");
        assert!(second.in_call);
    }

    #[test]
    fn meet_title_requires_trailing_space_after_meet_dash() {
        let mut state = OfferState::default();
        let unrelated = vec![app("com.google.Chrome", &["Let's Meet - notes"])];
        assert!(
            state
                .decide(&input(true, "14.4", false, true, &unrelated))
                .is_none(),
            "unrelated page containing 'Meet -' must not trigger Meet offer"
        );
        let bare = vec![app("com.google.Chrome", &["Meet -"])];
        assert!(state
            .decide(&input(true, "14.4", false, true, &bare))
            .is_none());
        let real = vec![app("com.google.Chrome", &["Meet - abc-defg-hij"])];
        let offer = state
            .decide(&input(true, "14.4", false, true, &real))
            .expect("real Google Meet tab title matches");
        assert_eq!(offer.app, "meet");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn cf_string_handles_long_titles_and_rejects_non_strings() {
        use std::ffi::{c_char, c_void, CString};

        #[link(name = "CoreFoundation", kind = "framework")]
        extern "C" {
            fn CFStringCreateWithCString(
                alloc: *const c_void,
                c_str: *const c_char,
                encoding: u32,
            ) -> *const c_void;
            fn CFArrayCreate(
                allocator: *const c_void,
                values: *const *const c_void,
                num_values: isize,
                callbacks: *const c_void,
            ) -> *const c_void;
            fn CFRelease(cf: *const c_void);
        }

        let long_title = format!("Zoom Meeting {}", "x".repeat(4096));
        let c_long = CString::new(long_title.clone()).unwrap();
        let cf_long =
            unsafe { CFStringCreateWithCString(std::ptr::null(), c_long.as_ptr(), 0x0800_0100) };
        assert!(!cf_long.is_null());
        let decoded = macos::cf_string(cf_long);
        unsafe { CFRelease(cf_long) };
        assert_eq!(decoded.as_deref(), Some(long_title.as_str()));

        let non_string =
            unsafe { CFArrayCreate(std::ptr::null(), std::ptr::null(), 0, std::ptr::null()) };
        assert!(!non_string.is_null());
        let rejected = macos::cf_string(non_string);
        unsafe { CFRelease(non_string) };
        assert!(
            rejected.is_none(),
            "non-CFString must be rejected via CFGetTypeID"
        );
    }

    #[test]
    fn extracts_cleaned_window_titles_for_zoom_teams_chrome_teams_and_meet() {
        let mut state = OfferState::default();

        // Native Teams (new & classic) strips suffixes and carries cleaned title.
        let teams_call = vec![app(
            "com.microsoft.teams2",
            &["Sprint Review | Microsoft Teams Meeting"],
        )];
        let offer = state
            .decide(&input(true, "14.4", false, true, &teams_call))
            .expect("teams call offer");
        assert_eq!(offer.app, "teams");
        assert!(offer.in_call);
        assert_eq!(offer.window_title.as_deref(), Some("Sprint Review"));

        // Browser-hosted Teams in Chrome (with unread count and profile suffix).
        let chrome_teams = vec![app(
            "com.google.Chrome",
            &["(2) Q4 Architecture Review | Microsoft Teams - Google Chrome - Work"],
        )];
        let offer = state
            .decide(&input(true, "14.4", false, true, &chrome_teams))
            .expect("chrome teams call offer");
        assert_eq!(offer.app, "teams");
        assert_eq!(offer.bundle_id, "com.google.Chrome");
        assert!(offer.in_call);
        assert_eq!(offer.body, "Teams is in a call.");
        assert_eq!(
            offer.window_title.as_deref(),
            Some("Q4 Architecture Review")
        );

        // Browser Teams non-call tabs (Chat, Calendar, Chat about "Meeting notes") are not calls.
        for non_call in [
            "Chat | Microsoft Teams - Google Chrome",
            "Chat | Alice Smith | Microsoft Teams - Google Chrome",
            "Chat | Meeting notes | Microsoft Teams - Google Chrome",
            "Calendar | Microsoft Teams - Google Chrome",
            "Activity | Microsoft Teams",
            "Microsoft Teams - Google Chrome",
        ] {
            let apps = vec![app("com.google.Chrome", &[non_call])];
            let offer = state
                .decide(&input(true, "14.4", false, true, &apps))
                .expect("teams tab recognized as open");
            assert_eq!(offer.app, "teams", "expected teams for {non_call:?}");
            assert!(!offer.in_call, "must not be in_call for {non_call:?}");
            assert_eq!(
                offer.window_title, None,
                "non-call tab {non_call:?} must not become a meeting title"
            );
        }

        // Generic Teams call title ("Meeting | Microsoft Teams") is in_call with no window_title.
        let generic_teams = vec![app(
            "com.google.Chrome",
            &["Meeting | Microsoft Teams - Google Chrome"],
        )];
        let offer = state
            .decide(&input(true, "14.4", false, true, &generic_teams))
            .expect("generic teams call");
        assert!(offer.in_call);
        assert_eq!(offer.window_title, None);

        // Active browser Teams call outranks idle Zoom open window.
        let idle_zoom_active_chrome_teams = vec![
            app(ZOOM_BUNDLE, &["Zoom Workplace"]),
            app(
                "com.google.Chrome",
                &["Customer Onboarding | Microsoft Teams - Google Chrome"],
            ),
        ];
        let offer = state
            .decide(&input(
                true,
                "14.4",
                false,
                true,
                &idle_zoom_active_chrome_teams,
            ))
            .expect("active chrome teams outranks idle zoom");
        assert_eq!(offer.app, "teams");
        assert!(offer.in_call);
        assert_eq!(offer.window_title.as_deref(), Some("Customer Onboarding"));

        // Zoom named call title strips "Zoom Meeting" / "Zoom".
        let zoom_named = vec![app(
            ZOOM_BUNDLE,
            &["Zoom Workplace", "Zoom Meeting - Board Prep"],
        )];
        let offer = state
            .decide(&input(true, "14.4", false, true, &zoom_named))
            .expect("zoom named call");
        assert_eq!(offer.app, "zoom");
        assert!(offer.in_call);
        assert_eq!(offer.window_title.as_deref(), Some("Board Prep"));

        let zoom_bare = vec![app(ZOOM_BUNDLE, &["Zoom Meeting"])];
        let offer = state
            .decide(&input(true, "14.4", false, true, &zoom_bare))
            .expect("zoom bare call");
        assert!(offer.in_call);
        assert_eq!(offer.window_title, None);

        // Google Meet: named tab carries cleaned title, bare code does not.
        let meet_named = vec![app(
            "com.google.Chrome",
            &["Design Critique - Google Meet - Google Chrome"],
        )];
        let offer = state
            .decide(&input(true, "14.4", false, true, &meet_named))
            .expect("meet named tab");
        assert_eq!(offer.app, "meet");
        assert_eq!(offer.window_title.as_deref(), Some("Design Critique"));

        let meet_code = vec![app(
            "com.google.Chrome",
            &["Meet - abc-defg-hij - Google Chrome"],
        )];
        let offer = state
            .decide(&input(true, "14.4", false, true, &meet_code))
            .expect("meet code call");
        assert!(offer.in_call);
        assert_eq!(offer.window_title, None);

        // detect_meeting_window_title works even when the offer was dismissed.
        state.dismiss("com.google.Chrome");
        assert_eq!(
            detect_meeting_window_title(true, &chrome_teams).as_deref(),
            Some("Q4 Architecture Review")
        );
        assert_eq!(detect_meeting_window_title(false, &chrome_teams), None);
    }
}

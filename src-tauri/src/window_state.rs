use serde::{Deserialize, Serialize};
use std::sync::Mutex;
use tauri::Manager;
use tauri_plugin_store::StoreExt;

pub const DEFAULT_WIDTH: f64 = 1200.0;
pub const DEFAULT_HEIGHT: f64 = 800.0;
pub const MIN_WIDTH: f64 = 680.0;
pub const MIN_HEIGHT: f64 = 570.0;
pub const SMALL_SCREEN_RATIO: f64 = 0.90;

const WINDOW_STATE_STORE_PATH: &str = "window_state.json";
const MAIN_WINDOW_KEY: &str = "main_window";
const MIN_VISIBLE_OVERLAP_W: f64 = 80.0;
const MIN_VISIBLE_OVERLAP_H: f64 = 40.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MainWindowState {
    pub width: f64,
    pub height: f64,
    pub x: Option<i32>,
    pub y: Option<i32>,
    pub maximized: bool,
}

impl Default for MainWindowState {
    fn default() -> Self {
        Self {
            width: DEFAULT_WIDTH,
            height: DEFAULT_HEIGHT,
            x: None,
            y: None,
            maximized: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct InitialGeometry {
    pub width: f64,
    pub height: f64,
    pub position: Option<(f64, f64)>,
    pub maximized: bool,
}

pub struct MainWindowStateTracker(pub Mutex<MainWindowState>);

impl MainWindowStateTracker {
    pub fn from_geometry(geom: &InitialGeometry) -> Self {
        Self(Mutex::new(MainWindowState {
            width: geom.width,
            height: geom.height,
            x: geom.position.map(|(x, _)| x.round() as i32),
            y: geom.position.map(|(_, y)| y.round() as i32),
            maximized: geom.maximized,
        }))
    }
}

fn default_dim(screen: f64, default: f64, min: f64) -> f64 {
    if screen.is_finite() && screen > 0.0 {
        default.min(screen * SMALL_SCREEN_RATIO).max(min)
    } else {
        default
    }
}

pub fn default_size_for_logical_screen(screen_w: f64, screen_h: f64) -> (f64, f64) {
    (
        default_dim(screen_w, DEFAULT_WIDTH, MIN_WIDTH),
        default_dim(screen_h, DEFAULT_HEIGHT, MIN_HEIGHT),
    )
}

pub fn rect_visible_on_monitors(
    x: i32,
    y: i32,
    w: f64,
    h: f64,
    monitors: &[(f64, f64, f64, f64)],
) -> bool {
    if !w.is_finite() || !h.is_finite() || w <= 0.0 || h <= 0.0 {
        return false;
    }
    let window = (x as f64, y as f64, w, h);
    monitors.iter().any(|&monitor| {
        monitor_overlap(window, monitor).is_some_and(|(overlap_w, overlap_h)| {
            overlap_w >= MIN_VISIBLE_OVERLAP_W && overlap_h >= MIN_VISIBLE_OVERLAP_H
        })
    })
}

fn monitor_overlap(
    (wx, wy, w, h): (f64, f64, f64, f64),
    (mx, my, mw, mh): (f64, f64, f64, f64),
) -> Option<(f64, f64)> {
    if ![mx, my, mw, mh].into_iter().all(f64::is_finite) || mw <= 0.0 || mh <= 0.0 {
        return None;
    }
    Some((
        (wx + w).min(mx + mw) - wx.max(mx),
        (wy + h).min(my + mh) - wy.max(my),
    ))
}

fn clamp_dim(val: f64, default: f64, min: f64) -> f64 {
    if val.is_finite() {
        val.max(min)
    } else {
        default
    }
}

pub fn clamp_restored_state(
    saved: MainWindowState,
    monitors: &[(f64, f64, f64, f64)],
    primary: Option<(f64, f64, f64, f64)>,
) -> MainWindowState {
    let mut width = clamp_dim(saved.width, DEFAULT_WIDTH, MIN_WIDTH);
    let mut height = clamp_dim(saved.height, DEFAULT_HEIGHT, MIN_HEIGHT);
    let (x, y) = match (saved.x, saved.y) {
        (Some(sx), Some(sy)) if rect_visible_on_monitors(sx, sy, width, height, monitors) => {
            (Some(sx), Some(sy))
        }
        _ => (None, None),
    };
    let monitor = if let Some((wx, wy)) = x.zip(y) {
        let window = (wx as f64, wy as f64, width, height);
        monitors
            .iter()
            .filter_map(|&monitor| {
                let (overlap_w, overlap_h) = monitor_overlap(window, monitor)?;
                (overlap_w > 0.0 && overlap_h > 0.0).then_some((overlap_w * overlap_h, monitor))
            })
            .max_by(|(left, _), (right, _)| left.total_cmp(right))
            .map(|(_, monitor)| monitor)
    } else {
        primary
    };
    if let Some((_, _, mw, mh)) =
        monitor.filter(|&(_, _, mw, mh)| mw.is_finite() && mh.is_finite() && mw > 0.0 && mh > 0.0)
    {
        width = width.min(mw).max(MIN_WIDTH);
        height = height.min(mh).max(MIN_HEIGHT);
    }
    let (x, y) = match (x, y) {
        (Some(sx), Some(sy)) if rect_visible_on_monitors(sx, sy, width, height, monitors) => {
            (Some(sx), Some(sy))
        }
        _ => (None, None),
    };
    MainWindowState {
        width,
        height,
        x,
        y,
        maximized: saved.maximized,
    }
}

fn monitor_logical_rect(monitor: &tauri::Monitor) -> Option<(f64, f64, f64, f64)> {
    let scale = monitor.scale_factor();
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    Some((
        monitor.position().x as f64 / scale,
        monitor.position().y as f64 / scale,
        monitor.size().width as f64 / scale,
        monitor.size().height as f64 / scale,
    ))
}

fn load_saved_state(app: &tauri::AppHandle) -> Option<MainWindowState> {
    let store = app
        .store(crate::portable::store_path(WINDOW_STATE_STORE_PATH))
        .ok()?;
    let value = store.get(MAIN_WINDOW_KEY)?;
    serde_json::from_value::<MainWindowState>(value).ok()
}

pub fn resolve_initial_geometry(app: &tauri::AppHandle) -> InitialGeometry {
    let monitors: Vec<(f64, f64, f64, f64)> = app
        .available_monitors()
        .unwrap_or_default()
        .iter()
        .filter_map(monitor_logical_rect)
        .collect();
    let primary = app
        .primary_monitor()
        .ok()
        .flatten()
        .and_then(|m| monitor_logical_rect(&m));

    if let Some(saved) = load_saved_state(app) {
        let clamped = clamp_restored_state(saved, &monitors, primary);
        return InitialGeometry {
            width: clamped.width,
            height: clamped.height,
            position: clamped.x.zip(clamped.y).map(|(x, y)| (x as f64, y as f64)),
            maximized: clamped.maximized,
        };
    }

    let (width, height) = primary
        .map(|(_, _, mw, mh)| default_size_for_logical_screen(mw, mh))
        .unwrap_or((DEFAULT_WIDTH, DEFAULT_HEIGHT));

    InitialGeometry {
        width,
        height,
        position: None,
        maximized: false,
    }
}

pub fn record_main_window_event(
    app: &tauri::AppHandle,
    window: &tauri::Window,
    event: &tauri::WindowEvent,
) {
    if window.label() != "main" {
        return;
    }
    match event {
        tauri::WindowEvent::Moved(_) | tauri::WindowEvent::Resized(_) => {
            let Some(tracker) = app.try_state::<MainWindowStateTracker>() else {
                return;
            };
            let maximized = window.is_maximized().unwrap_or(false);
            let fullscreen = window.is_fullscreen().unwrap_or(false);
            let minimized = window.is_minimized().unwrap_or(false);

            let mut state = tracker.0.lock().unwrap_or_else(|e| e.into_inner());
            if fullscreen || minimized {
                return;
            }
            state.maximized = maximized;
            if maximized {
                return;
            }

            let scale = window
                .scale_factor()
                .ok()
                .filter(|s| s.is_finite() && *s > 0.0)
                .unwrap_or(1.0);
            if let Ok(size) = window.inner_size() {
                if size.width > 0 && size.height > 0 {
                    let w = (size.width as f64 / scale).round();
                    let h = (size.height as f64 / scale).round();
                    if w >= MIN_WIDTH && h >= MIN_HEIGHT {
                        state.width = w;
                        state.height = h;
                    }
                }
            }
            if let Ok(pos) = window.outer_position() {
                state.x = Some((pos.x as f64 / scale).round() as i32);
                state.y = Some((pos.y as f64 / scale).round() as i32);
            }
        }
        tauri::WindowEvent::CloseRequested { .. } => flush_window_state(app),
        _ => {}
    }
}

pub fn flush_window_state(app: &tauri::AppHandle) {
    let Some(tracker) = app.try_state::<MainWindowStateTracker>() else {
        return;
    };
    let snapshot = tracker.0.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let store = match app.store(crate::portable::store_path(WINDOW_STATE_STORE_PATH)) {
        Ok(store) => store,
        Err(e) => {
            log::warn!("Failed to open window state store ({e}); skipping flush");
            return;
        }
    };
    match serde_json::to_value(&snapshot) {
        Ok(val) => {
            store.set(MAIN_WINDOW_KEY, val);
            if let Err(e) = store.save() {
                log::warn!("Failed to save window state store ({e})");
            }
        }
        Err(e) => log::warn!("Failed to serialize window state ({e})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(
        width: f64,
        height: f64,
        x: Option<i32>,
        y: Option<i32>,
        maximized: bool,
    ) -> MainWindowState {
        MainWindowState {
            width,
            height,
            x,
            y,
            maximized,
        }
    }

    #[test]
    fn default_size_scaling_floor_and_invalid_inputs() {
        let f = default_size_for_logical_screen;
        assert_eq!(SMALL_SCREEN_RATIO, 0.90);
        assert_eq!(f(1512.0, 900.0), (1200.0, 800.0));
        assert_eq!(f(1280.0, 720.0), (1152.0, 648.0));
        assert_eq!(f(600.0, 500.0), (680.0, 570.0));
        assert_eq!(f(0.0, -10.0), (1200.0, 800.0));
        assert_eq!(f(f64::NAN, f64::INFINITY), (1200.0, 800.0));
    }

    #[test]
    fn rect_visibility_checks_overlap_and_offscreen_monitors() {
        let primary = [(0.0, 0.0, 1512.0, 900.0)];
        let vis = |x, y, m| rect_visible_on_monitors(x, y, 1200.0, 800.0, m);
        assert!(vis(100, 100, &primary));
        assert!(!vis(1920, 100, &primary));
        assert!(!vis((1512.0 - 80.0 + 1.0) as i32, 100, &primary));
        assert!(!vis(100, (900.0 - 40.0 + 1.0) as i32, &primary));
        assert!(vis((1512.0 - 80.0) as i32, (900.0 - 40.0) as i32, &primary));
        let dual = [(0.0, 0.0, 1512.0, 900.0), (-1920.0, 0.0, 1920.0, 1080.0)];
        assert!(vis(-1700, 80, &dual));
        assert!(!vis(100, 100, &[]));
    }

    #[test]
    fn clamp_restored_state_clamps_bounds_drops_offscreen_pos_and_keeps_maximized() {
        let monitors = [(0.0, 0.0, 1512.0, 900.0)];
        let offscreen = mk(500.0, 400.0, Some(2200), Some(120), true);
        assert_eq!(
            clamp_restored_state(offscreen, &monitors, Some(monitors[0])),
            mk(680.0, 570.0, None, None, true)
        );
        let visible = mk(1100.0, 750.0, Some(150), Some(60), false);
        assert_eq!(
            clamp_restored_state(visible.clone(), &monitors, Some(monitors[0])),
            visible
        );
    }

    #[test]
    fn restored_size_uses_the_destination_monitor_and_preserves_the_floor() {
        let saved = mk(2560.0, 1440.0, Some(2200), Some(120), true);
        let laptop = (0.0, 0.0, 1512.0, 982.0);
        assert_eq!(
            clamp_restored_state(saved.clone(), &[laptop], Some(laptop)),
            mk(1512.0, 982.0, None, None, true)
        );

        let smaller = (0.0, 0.0, 600.0, 500.0);
        assert_eq!(
            clamp_restored_state(saved.clone(), &[smaller], Some(smaller)),
            mk(680.0, 570.0, None, None, true)
        );

        // Even when the saved origin is on the primary, the external monitor
        // wins when more of the saved rectangle overlaps it.
        let external = (1512.0, 0.0, 1920.0, 1080.0);
        let straddling = mk(2560.0, 1440.0, Some(1350), Some(120), false);
        assert_eq!(
            clamp_restored_state(straddling, &[laptop, external], Some(laptop)),
            mk(1920.0, 1080.0, Some(1350), Some(120), false)
        );

        assert_eq!(
            clamp_restored_state(saved, &[], None),
            mk(2560.0, 1440.0, None, None, true)
        );
    }

    #[test]
    fn shrinking_oversized_negative_origin_discards_offscreen_position() {
        let small = (0.0, 0.0, 1280.0, 720.0);
        // Saved rectangle overlaps before clamp (-1500 + 2560 = 1060 >= 80),
        // but after clamping width to 1280 its right edge is -220 (offscreen).
        let neg_x = mk(2560.0, 1440.0, Some(-1500), Some(100), false);
        assert_eq!(
            clamp_restored_state(neg_x, &[small], Some(small)),
            mk(1280.0, 720.0, None, None, false)
        );
        // Same along the vertical axis (-800 + 1440 = 640 >= 40, after clamp -80).
        let neg_y = mk(1200.0, 1440.0, Some(100), Some(-800), false);
        assert_eq!(
            clamp_restored_state(neg_y, &[small], Some(small)),
            mk(1200.0, 720.0, None, None, false)
        );
    }

    #[test]
    fn window_state_json_round_trip() {
        let state = mk(1320.0, 840.0, Some(120), Some(-40), true);
        let parsed: MainWindowState =
            serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert_eq!(parsed, state);
        assert_eq!(
            serde_json::from_str::<MainWindowState>("{}").unwrap(),
            MainWindowState::default()
        );
    }
}

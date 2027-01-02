use tauri::AppHandle;

use crate::local_server::{classify_local_model, normalize_loopback_v1_url, LocalServerStatus};
use crate::settings;

#[tauri::command]
#[specta::specta]
pub async fn discover_local_servers() -> Result<Vec<LocalServerStatus>, String> {
    Ok(crate::llm_client::discover_local_servers().await)
}

#[tauri::command]
#[specta::specta]
pub fn select_local_server_model(
    app: AppHandle,
    base_url: String,
    model: String,
) -> Result<(), String> {
    let validated = normalize_loopback_v1_url(&base_url)?;
    let model = model.trim().to_string();
    if model.is_empty() || !classify_local_model(&model).0 {
        return Err("Selected local model is not eligible for instant clean-up.".into());
    }
    settings::update_settings(&app, |s| {
        let p = s
            .post_process_provider_mut("custom")
            .ok_or("Custom provider not found")?;
        p.base_url = validated;
        s.post_process_models.insert("custom".into(), model);
        s.post_process_provider_id = "custom".into();
        Ok(())
    })
}

#[tauri::command]
#[specta::specta]
pub fn select_local_notes_server_model(
    app: AppHandle,
    base_url: String,
    model: String,
) -> Result<(), String> {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app, base_url, model);
        return Err("Meeting notes are only available on macOS.".into());
    }
    #[cfg(target_os = "macos")]
    {
        let validated = normalize_loopback_v1_url(&base_url)?;
        let model = model.trim().to_string();
        if model.is_empty() || !classify_local_model(&model).1 {
            return Err("Selected local model is not eligible for meeting notes.".into());
        }
        settings::update_settings(&app, |s| {
            s.meeting_notes_local_server_url = Some(validated);
            s.meeting_notes_local_server_model = Some(model);
            Ok(())
        })
    }
}

#[tauri::command]
#[specta::specta]
pub fn clear_local_notes_server_model(app: AppHandle) -> Result<(), String> {
    settings::update_settings(&app, |s| {
        s.meeting_notes_local_server_url = None;
        s.meeting_notes_local_server_model = None;
        Ok(())
    })
}

//! Tauri commands of the notification settings UI (plan
//! stop-notifications): the honest authorization truth and the explicit,
//! user-initiated system permission request. The daemon never requests
//! authorization; this button is the only path that can produce the
//! system dialog, and it exists precisely because the user asked for it.

use crate::notify;

#[tauri::command]
pub async fn notify_auth_status() -> Result<String, String> {
    let receiver = notify::authorization_status();
    tokio::task::spawn_blocking(move || {
        receiver
            .recv_timeout(std::time::Duration::from_secs(10))
            .unwrap_or_else(|_| "unknown".to_owned())
    })
    .await
    .map_err(|error| error.to_string())
}

/// The system permission request — invoked only by the explicit
/// "开启系统通知" button. Returns the fresh status after the answer.
#[tauri::command]
pub async fn notify_request_auth() -> Result<String, String> {
    let granted = notify::request_authorization();
    let _granted = tokio::task::spawn_blocking(move || {
        granted
            .recv_timeout(std::time::Duration::from_secs(120))
            .unwrap_or(false)
    })
    .await
    .map_err(|error| error.to_string())?;
    notify_auth_status().await
}

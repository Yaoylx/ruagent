//! The UI-appearance commands: the WebView reads and writes its light /
//! dark choice through the shell, because the shell owns the one
//! preference file both pickers share — a write here never touches the
//! language field and vice versa (ui_prefs::for_write).
//!
//! Unlike the language, `system` is NOT resolved in the shell: what it
//! means is the WebView's own `prefers-color-scheme` media query, which
//! already follows the macOS appearance live. The native pieces that the
//! language owns (menu, trusted dialogs) have no appearance preference of
//! their own — they always follow the system. What the answer carries is
//! therefore exactly the persisted preference.

use serde::Serialize;
use serde_json::{Value, json};

use crate::ui_prefs::{self, AppearancePreference, UiPrefsRead};

fn shell_error(code: &str, message: impl Into<String>) -> Value {
    json!({"code": -32000, "message": message.into(), "data": {"code": code}})
}

fn preference_name(preference: AppearancePreference) -> &'static str {
    match preference {
        AppearancePreference::System => "system",
        AppearancePreference::Light => "light",
        AppearancePreference::Dark => "dark",
    }
}

fn parse_preference(value: &str) -> Result<AppearancePreference, Value> {
    match value {
        "system" => Ok(AppearancePreference::System),
        "light" => Ok(AppearancePreference::Light),
        "dark" => Ok(AppearancePreference::Dark),
        other => Err(shell_error(
            "INVALID_PARAMS",
            crate::lang::tr_args("未知外观偏好 {{v0}}；接受 system/light/dark", &[other]),
        )),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppearanceAnswer {
    preference: String,
}

fn answer(preference: AppearancePreference) -> AppearanceAnswer {
    AppearanceAnswer {
        preference: preference_name(preference).to_owned(),
    }
}

#[tauri::command]
pub fn ui_get_appearance() -> Result<AppearanceAnswer, Value> {
    let preference = match ui_prefs::read() {
        UiPrefsRead::Present(prefs) => prefs.appearance,
        UiPrefsRead::Absent => AppearancePreference::System,
        UiPrefsRead::Corrupt(detail) => return Err(shell_error("SHELL_REFUSED", detail)),
    };
    Ok(answer(preference))
}

/// Persist the choice atomically. Unlike the language there is no native
/// surface to rebuild: the WebView applies the answer itself on return.
/// The write keeps the language choice intact (ui_prefs::for_write).
#[tauri::command]
pub fn ui_set_appearance(preference: String) -> Result<AppearanceAnswer, Value> {
    let preference = parse_preference(&preference)?;
    let prefs = ui_prefs::UiPrefs {
        appearance: preference,
        ..ui_prefs::for_write()
    };
    ui_prefs::write(&prefs)
        .map_err(|error| shell_error("SHELL_ERROR", crate::lang::tr_args("保存外观偏好失败：{{v0}}", &[&error.to_string()])))?;
    Ok(answer(preference))
}

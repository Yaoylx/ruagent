//! The UI-language commands: the WebView reads and writes its language
//! preference through the shell, because the shell owns the one preference
//! file the native menu and the trusted dialogs already follow. `system`
//! is resolved HERE against the machine's preferred languages — the
//! WebView never re-implements the resolution, so the menu, the dialogs
//! and the webview can never disagree about what "system" means.

use serde::Serialize;
use serde_json::{Value, json};
use tauri::AppHandle;

use crate::ui_prefs::{self, Language, LanguagePreference, UiPrefsRead};

fn shell_error(code: &str, message: impl Into<String>) -> Value {
    json!({"code": -32000, "message": message.into(), "data": {"code": code}})
}

fn language_name(language: Language) -> &'static str {
    match language {
        Language::Zh => "zh",
        Language::En => "en",
    }
}

fn preference_name(preference: LanguagePreference) -> &'static str {
    match preference {
        LanguagePreference::System => "system",
        LanguagePreference::Zh => "zh",
        LanguagePreference::En => "en",
    }
}

fn parse_preference(value: &str) -> Result<LanguagePreference, Value> {
    match value {
        "system" => Ok(LanguagePreference::System),
        "zh" => Ok(LanguagePreference::Zh),
        "en" => Ok(LanguagePreference::En),
        other => Err(shell_error(
            "INVALID_PARAMS",
            crate::lang::tr_args("未知语言偏好 {{v0}}；接受 system/zh/en", &[other]),
        )),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LanguageAnswer {
    language: String,
    preference: String,
}

fn answer(preference: LanguagePreference) -> LanguageAnswer {
    let language = match preference {
        LanguagePreference::System => ui_prefs::effective_language(),
        LanguagePreference::Zh => Language::Zh,
        LanguagePreference::En => Language::En,
    };
    LanguageAnswer {
        language: language_name(language).to_owned(),
        preference: preference_name(preference).to_owned(),
    }
}

#[tauri::command]
pub fn ui_get_language() -> Result<LanguageAnswer, Value> {
    let preference = match ui_prefs::read() {
        UiPrefsRead::Present(prefs) => prefs.language,
        UiPrefsRead::Absent => LanguagePreference::System,
        UiPrefsRead::Corrupt(detail) => return Err(shell_error("SHELL_REFUSED", detail)),
    };
    Ok(answer(preference))
}

/// Persist the choice atomically, THEN rebuild the native menu. A write
/// failure changes nothing; a menu rebuild failure is reported but the
/// preference stands (the next launch rebuilds anyway). The write keeps
/// the OTHER ui-prefs choices intact (for_write): changing the language
/// never resets the appearance.
#[tauri::command]
pub fn ui_set_language(app: AppHandle, preference: String) -> Result<LanguageAnswer, Value> {
    let preference = parse_preference(&preference)?;
    let prefs = ui_prefs::UiPrefs { language: preference, ..ui_prefs::for_write() };
    ui_prefs::write(&prefs)
        .map_err(|error| shell_error("SHELL_ERROR", crate::lang::tr_args("保存语言偏好失败：{{v0}}", &[&error.to_string()])))?;
    crate::rebuild_menu(&app);
    Ok(answer(preference))
}

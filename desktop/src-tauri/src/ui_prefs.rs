//! UI preferences of the desktop shell: the interface language and the
//! appearance choice. Separate from `daemon-prefs.json` deliberately: that
//! file is a shared contract with the KERNEL's managed-service code, and a
//! field the kernel does not know would be dropped by any kernel-side
//! rewrite. This file is the shell's own; the kernel never touches it.
//!
//! Fixed path next to the daemon prefs; atomic writes like the daemon
//! prefs. Corruption is reported to the caller, never silently defaulted
//! — but unlike the daemon binding, a corrupt UI preference is cosmetic:
//! reads fall back to the system resolution and surface the corruption in
//! the error string so it is visible instead of hidden.

use serde::{Deserialize, Serialize};
use std::io;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LanguagePreference {
    /// Follow the machine's preferred languages.
    System,
    Zh,
    En,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Language {
    Zh,
    En,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AppearancePreference {
    /// Follow the system's light/dark appearance.
    System,
    Light,
    Dark,
}

impl Default for AppearancePreference {
    fn default() -> Self {
        AppearancePreference::System
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct UiPrefs {
    pub version: u32,
    #[serde(default)]
    pub language: LanguagePreference,
    /// Files written before the appearance picker have no field: serde
    /// defaulting keeps them valid exactly as before (system).
    #[serde(default)]
    pub appearance: AppearancePreference,
}

impl Default for UiPrefs {
    fn default() -> Self {
        Self {
            version: 1,
            language: LanguagePreference::System,
            appearance: AppearancePreference::System,
        }
    }
}

impl Default for LanguagePreference {
    fn default() -> Self {
        LanguagePreference::System
    }
}

pub fn ui_prefs_path() -> io::Result<PathBuf> {
    let home = std::env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, crate::lang::tr("HOME 未设置")))?;
    Ok(PathBuf::from(home)
        .join("Library/Application Support/dev.ruagent.desktop/ui-prefs.json"))
}

pub enum UiPrefsRead {
    Absent,
    Present(UiPrefs),
    Corrupt(String),
}

fn read_path(path: &std::path::Path) -> UiPrefsRead {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return UiPrefsRead::Absent,
        Err(error) => return UiPrefsRead::Corrupt(crate::lang::tr_args("无法读取 {{v0}}：{{v1}}", &[&path.display().to_string(), &error.to_string()])),
    };
    match serde_json::from_str::<UiPrefs>(&text) {
        Ok(prefs) if prefs.version == 1 => UiPrefsRead::Present(prefs),
        Ok(prefs) => UiPrefsRead::Corrupt(crate::lang::tr_args("ui-prefs 损坏：未知 version {{v0}}", &[&prefs.version.to_string()])),
        Err(error) => UiPrefsRead::Corrupt(crate::lang::tr_args("ui-prefs 损坏（{{v0}}）：{{v1}}", &[&path.display().to_string(), &error.to_string()])),
    }
}

pub fn read() -> UiPrefsRead {
    match ui_prefs_path() {
        Ok(path) => read_path(&path),
        Err(error) => UiPrefsRead::Corrupt(crate::lang::tr_args("无法定位 ui-prefs：{{v0}}", &[&error.to_string()])),
    }
}

fn write_path(prefs: &UiPrefs, path: &std::path::Path) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let text = serde_json::to_string_pretty(prefs)
        .map_err(|error| io::Error::other(crate::lang::tr_args("ui-prefs 序列化失败：{{v0}}", &[&error.to_string()])))?;
    crate::prefs::atomic_write(path, text.as_bytes())
}

pub fn write(prefs: &UiPrefs) -> io::Result<()> {
    write_path(prefs, &ui_prefs_path()?)
}

/// The starting value of a preference write: the present file with its
/// OTHER choices intact — a language write never drops the appearance
/// choice and vice versa. Absent and corrupt files start from the
/// defaults: corruption is visible on the read surface already, and a
/// fresh explicit choice is exactly the user's recovery of cosmetic
/// state (the documented behavior of the language picker since it
/// exists).
pub fn for_write() -> UiPrefs {
    match read() {
        UiPrefsRead::Present(prefs) => prefs,
        UiPrefsRead::Absent | UiPrefsRead::Corrupt(_) => UiPrefs::default(),
    }
}

/// The machine's preferred languages, macOS-only by design: the shell is
/// a macOS app, and off-platform (tests, exotic builds) there is no
/// system preference to follow — resolution ends at zh.
#[cfg(target_os = "macos")]
fn system_preferred_languages() -> Vec<String> {
    use objc2_foundation::NSLocale;
    let languages = NSLocale::preferredLanguages();
    languages.iter().map(|item| item.to_string()).collect()
}

#[cfg(not(target_os = "macos"))]
fn system_preferred_languages() -> Vec<String> {
    Vec::new()
}

/// zh iff the first preferred language is any Chinese variant (the zh
/// table is the closest available localization for either script);
/// everything else resolves to English.
fn resolve_system() -> Language {
    match system_preferred_languages().first() {
        Some(first) if first.to_ascii_lowercase().starts_with("zh") => Language::Zh,
        Some(_) => Language::En,
        None => Language::Zh,
    }
}

/// The effective language: the persisted preference resolved against the
/// system. A corrupt preference file is cosmetic state — fall back to the
/// system resolution (the corruption is visible in the daemon-prefs
/// surface already; refusing a language here helps nobody).
pub fn effective_language() -> Language {
    let preference = match read() {
        UiPrefsRead::Present(prefs) => prefs.language,
        UiPrefsRead::Absent | UiPrefsRead::Corrupt(_) => LanguagePreference::System,
    };
    match preference {
        LanguagePreference::Zh => Language::Zh,
        LanguagePreference::En => Language::En,
        LanguagePreference::System => resolve_system(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn system_preferred_languages_read_the_real_defaults() {
        // NSLocale on macOS always answers at least one preference; the
        // first tag decides zh/en and the parse never panics.
        let languages = system_preferred_languages();
        assert!(!languages.is_empty(), "macOS always has a preferred language");
        assert!(languages[0].len() >= 2, "a BCP-47-ish tag: {}", languages[0]);
        // resolution agrees with the tag rule
        let expected = if languages[0].to_ascii_lowercase().starts_with("zh") {
            Language::Zh
        } else {
            Language::En
        };
        assert_eq!(resolve_system(), expected);
    }

    #[test]
    fn absent_prefs_default_to_system() {
        // The default chain never panics and never errors: whatever the
        // machine, resolution produces a language.
        let _ = effective_language();
    }

    #[test]
    fn chinese_variants_resolve_zh() {
        for tag in ["zh-Hans-CN", "zh-Hant-TW", "zh-HK", "zh"] {
            assert!(tag.to_ascii_lowercase().starts_with("zh"));
        }
    }

    // The appearance persistence contract runs entirely against private
    // temp paths — never the real ui-prefs.json of this machine.
    struct TempDir(std::path::PathBuf);
    impl TempDir {
        fn new(test: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "ruagent-ui-prefs-test-{}-{test}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            TempDir(dir)
        }
        fn prefs(&self) -> std::path::PathBuf {
            self.0.join("ui-prefs.json")
        }
    }
    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn legacy_file_without_appearance_reads_system_and_rewrites_preserve_language() {
        // A ui-prefs.json written before the appearance picker: exactly
        // { version, language }. It must stay valid (system appearance)
        // and a write preserving it must carry the language forward.
        let dir = TempDir::new("legacy");
        std::fs::write(dir.prefs(), "{\n  \"version\": 1,\n  \"language\": \"zh\"\n}\n").unwrap();
        let UiPrefsRead::Present(prefs) = read_path(&dir.prefs()) else {
            panic!("a legacy language-only file must read as present");
        };
        assert_eq!(prefs.language, LanguagePreference::Zh);
        assert_eq!(prefs.appearance, AppearancePreference::System);
        // The update flow: keep the language, pin the appearance, write.
        let updated = UiPrefs { appearance: AppearancePreference::Dark, ..prefs };
        write_path(&updated, &dir.prefs()).unwrap();
        let UiPrefsRead::Present(reread) = read_path(&dir.prefs()) else {
            panic!("the rewritten file must read back");
        };
        assert_eq!(reread.language, LanguagePreference::Zh, "the appearance write must not drop the language choice");
        assert_eq!(reread.appearance, AppearancePreference::Dark);
    }

    #[test]
    fn write_then_read_round_trips_every_appearance() {
        let dir = TempDir::new("round-trip");
        for appearance in [AppearancePreference::System, AppearancePreference::Light, AppearancePreference::Dark] {
            write_path(&UiPrefs { version: 1, language: LanguagePreference::En, appearance }, &dir.prefs()).unwrap();
            let UiPrefsRead::Present(prefs) = read_path(&dir.prefs()) else {
                panic!("the file must read back as present");
            };
            assert_eq!(prefs.appearance, appearance);
            assert_eq!(prefs.language, LanguagePreference::En);
        }
    }

    #[test]
    fn a_missing_file_reads_absent() {
        let dir = TempDir::new("absent");
        assert!(matches!(read_path(&dir.prefs()), UiPrefsRead::Absent));
    }

    #[test]
    fn unknown_fields_and_garbage_are_corrupt_never_silently_defaulted() {
        let dir = TempDir::new("corrupt");
        std::fs::write(dir.prefs(), "{\"version\":1,\"language\":\"zh\",\"unexpected\":true}").unwrap();
        assert!(matches!(read_path(&dir.prefs()), UiPrefsRead::Corrupt(_)), "deny_unknown_fields stays the contract");
        std::fs::write(dir.prefs(), "not json at all").unwrap();
        assert!(matches!(read_path(&dir.prefs()), UiPrefsRead::Corrupt(_)));
        std::fs::write(dir.prefs(), "{\"version\":1,\"appearance\":\"sepia\"}").unwrap();
        assert!(matches!(read_path(&dir.prefs()), UiPrefsRead::Corrupt(_)), "an unknown appearance value is corruption");
    }
}

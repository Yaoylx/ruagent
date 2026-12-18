// Desktop UI bilingual layer (zh-Hans source strings ↔ English table).
// Deliberately tiny — no i18next, no detector, no resource pipeline: two
// languages, one flat lookup. The Chinese source string IS the key, so
// `t("设置")` reads as the product development language at every call
// site, and a missing entry renders the key itself (visible in zh,
// caught for en by scripts/verify-l10n.mjs).
//
// Resolution order: the persisted choice (`ui_get_language` → ui-prefs.json,
// read by the native shell) → `system` follows the shell-resolved system
// language → absent everything, zh. In plain node (unit tests) there is no
// shell; RUAGENT_L10N pins the language, defaulting to zh so the existing
// Chinese-asserting tests hold.
import { create } from 'zustand';
import { invoke } from '@tauri-apps/api/core';
import { EN } from './en.table';

export type Language = 'zh' | 'en';
/// The persisted preference: follow the system, or pin a language.
export type LanguagePreference = 'system' | Language;

export type LanguageState = {
  language: Language;
  preference: LanguagePreference;
  /// False until the shell answer (or the node fallback) settled. Tests
  /// and the settings page use this to render the truth instead of a guess.
  resolved: boolean;
};

const inShell = typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;

function initialState(): LanguageState {
  if (!inShell) {
    const pinned = typeof process !== 'undefined' ? process.env?.RUAGENT_L10N : undefined;
    return { language: pinned === 'en' ? 'en' : 'zh', preference: 'system', resolved: true };
  }
  // The shell is there but has not answered yet: render zh (the source
  // language) for the first frames; the answer lands before any user
  // interaction and the store swap re-renders everything subscribed.
  return { language: 'zh', preference: 'system', resolved: false };
}

export const useLanguage = create<LanguageState>(() => initialState());

/// Resolves once the persisted language answer is applied (immediately in
/// node tests). main.tsx awaits it before mounting, so the first frame is
/// already in the chosen language instead of flashing zh.
export const languageReady: Promise<void> = inShell
  ? invoke<{ language: Language; preference: LanguagePreference }>('ui_get_language')
      .then(result => {
        useLanguage.setState({ language: result.language, preference: result.preference, resolved: true });
      })
      .catch(error => {
        console.error('ui_get_language failed, staying on Chinese:', error);
        useLanguage.setState({ resolved: true });
      })
  : Promise.resolve();

/// Persists the choice through the shell and applies it live. The shell
/// resolves `system` itself (same code path as startup) so the frontend
/// never re-implements the resolution.
export async function setLanguagePreference(preference: LanguagePreference): Promise<void> {
  const result = await invoke<{ language: Language; preference: LanguagePreference }>(
    'ui_set_language',
    { preference },
  );
  useLanguage.setState({ language: result.language, preference: result.preference, resolved: true });
  if (typeof document !== 'undefined') document.documentElement.lang = result.language === 'zh' ? 'zh-Hans' : 'en';
}

/// One shared translation function for hook-free positions (reducers,
// actions, module-level lazy evaluators). It reads the live store, so it
// answers in the CURRENT language at call time — but nothing re-invokes
// it when the language changes. Anything rendered must therefore go
// through `useT()` in a component.
export function t(key: string, vars?: Record<string, unknown>): string {
  const language = useLanguage.getState().language;
  let text = language === 'en' ? (EN[key] ?? key) : key;
  if (language === 'en' && !EN[key]) {
    // Loud in development, still correct-ish (zh) at runtime.
    console.error(`l10n missing key: ${key}`);
  }
  if (vars) {
    // Single-pass replacement: values are data, never re-scanned — a
    // session title or topic that literally contains "{{v0}}" must not
    // be substituted a second time (i18next's one-regex behavior).
    text = text.replace(/\{\{(v\d+)\}\}/g, (match, name: string) =>
      Object.hasOwn(vars, name) ? String(vars[name]) : match,
    );
  }
  return text;
}

/// The render-path translation function: subscribing to the language store
/// re-renders the caller on every switch. Components that pass translated
/// text DOWN to hook-free children still re-render them (no memoized
// children in this codebase), so one useT() per rendering component is
/// the complete reactivity contract.
export function useT(): typeof t {
  useLanguage(state => state.language);
  return t;
}

/// Reflect the current language into <html lang> for correct font and
// input behavior, once the store settles and on every switch.
if (typeof document !== 'undefined') {
  const apply = (language: Language) => {
    document.documentElement.lang = language === 'zh' ? 'zh-Hans' : 'en';
  };
  apply(useLanguage.getState().language);
  useLanguage.subscribe(state => apply(state.language));
}

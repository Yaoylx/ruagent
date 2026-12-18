// Desktop appearance preference (system / light / dark) — the visual
// peer of the language picker in 设置 → 语言与外观.
//
//   - The shell (ui-prefs.json, ui_get_appearance / ui_set_appearance)
//     owns persistence. `system` resolution stays in the WebView: its
//     own `prefers-color-scheme` media query already tracks the macOS
//     appearance.
//   - This module applies the `dark`/`light` classes on <html>. The
//     store starts at `system` resolved against the media query at
//     module evaluation, so early rendering follows the system. The
//     saved manual choice lands when the asynchronous shell answer
//     arrives, before main.tsx mounts the app. How much of the native
//     startup background or a real-WKWebView repaint precedes that is
//     unverified.
//   - Tokens, the `dark:` variant and the shark canvas all read this
//     same state (the canvas through useEffectiveDark). The media-query
//     branch of tokens.css covers rendering before any JavaScript runs
//     and a pinned light suppresses it.
//
// In plain node (unit tests) there is no shell and no media query: the
// store starts resolved on system/light and tests drive it directly.
import { create } from 'zustand';
import { invoke } from '@tauri-apps/api/core';

export type Appearance = 'light' | 'dark';
/// The persisted preference: follow the system, or pin an appearance.
export type AppearancePreference = 'system' | Appearance;

export type AppearanceState = {
  preference: AppearancePreference;
  /// The live `prefers-color-scheme: dark` truth, tracked from module
  /// load. False where no media query exists (node tests).
  systemDark: boolean;
  /// False until the shell answer (or the node fallback) settled. The
  /// settings page uses this to disable the radios instead of guessing.
  resolved: boolean;
};

const inShell = typeof window !== 'undefined' && '__TAURI_INTERNALS__' in window;
const hasDom = typeof document !== 'undefined';
const hasMedia = typeof window !== 'undefined' && typeof window.matchMedia === 'function';

function initialState(): AppearanceState {
  return {
    preference: 'system',
    systemDark: hasMedia ? window.matchMedia('(prefers-color-scheme: dark)').matches : false,
    resolved: !inShell,
  };
}

export const useAppearance = create<AppearanceState>(() => initialState());

/// The one resolution rule of the whole feature: `system` defers to the
/// media-query truth, the pins override it.
export function resolveAppearance(preference: AppearancePreference, systemDark: boolean): Appearance {
  return preference === 'system' ? (systemDark ? 'dark' : 'light') : preference;
}

/// The root classes carry the effective appearance: one of them is
/// always set once this module has run, so the CSS cascade and the
/// class-driven `dark:` variant read the same truth.
function apply(state: AppearanceState) {
  if (!hasDom) return;
  const effective = resolveAppearance(state.preference, state.systemDark);
  document.documentElement.classList.toggle('dark', effective === 'dark');
  document.documentElement.classList.toggle('light', effective === 'light');
}

// Applied once at module evaluation and on every store change — a
// preference write, the shell answer, or the system flipping.
apply(useAppearance.getState());
useAppearance.subscribe(apply);

// The system truth, event-driven: when the macOS appearance flips the
// media query flips with it, the store follows, and the classes plus
// every useEffectiveDark() consumer update. A pinned choice never
// consults systemDark, so it is immune to the flip.
if (hasMedia) {
  const query = window.matchMedia('(prefers-color-scheme: dark)');
  query.addEventListener('change', () => useAppearance.setState({ systemDark: query.matches }));
}

/// Resolves once the persisted answer is applied (immediately in node
/// tests). main.tsx awaits it together with languageReady before
/// mounting, so the app itself first renders with the saved choice.
/// What the WebView paints before that answer lands — the native
/// startup background — is outside this promise and unverified. A
/// failure stays on `system`, the pre-picker behavior.
export const appearanceReady: Promise<void> = inShell
  ? invoke<{ preference: AppearancePreference }>('ui_get_appearance')
      .then(result => {
        useAppearance.setState({ preference: result.preference, resolved: true });
      })
      .catch(error => {
        console.error('ui_get_appearance failed, following the system:', error);
        useAppearance.setState({ resolved: true });
      })
  : Promise.resolve();

/// Persists the choice through the shell (ui-prefs.json, atomic write)
/// and applies it live. The answer is the shell's persisted truth; the
/// store applies exactly that, never the requested value optimistically.
export async function setAppearancePreference(preference: AppearancePreference): Promise<void> {
  const result = await invoke<{ preference: AppearancePreference }>('ui_set_appearance', { preference });
  useAppearance.setState({ preference: result.preference, resolved: true });
}

/// The effective appearance as a boolean, for the canvas consumers that
/// cannot read the CSS cascade. Zustand-backed, so unlike a bare
/// matchMedia hook it has a server snapshot: SSR renders light, the
/// deterministic default.
export function useEffectiveDark(): boolean {
  const preference = useAppearance(state => state.preference);
  const systemDark = useAppearance(state => state.systemDark);
  return resolveAppearance(preference, systemDark) === 'dark';
}

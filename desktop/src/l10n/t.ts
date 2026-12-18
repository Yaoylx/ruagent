// Convenience re-export: non-hook positions import `t` from here exactly
// like the archive/l10n-v1 layout, components use `useT` from the same
// module. Implementation lives in ./i18n.ts.
export { t, useT, useLanguage, setLanguagePreference, languageReady } from './i18n';
export type { Language, LanguagePreference } from './i18n';

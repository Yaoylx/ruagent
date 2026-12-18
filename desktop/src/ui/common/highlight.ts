// Code-block highlighting for streamdown with Shiki's JavaScript regex
// engine (no WebAssembly, so the CSP needs no `wasm-unsafe-eval`).
import { createHighlighterCore, type HighlighterCore } from 'shiki/core';
import { createJavaScriptRegexEngine } from 'shiki/engine/javascript';
import type { CodeHighlighterPlugin, HighlightResult } from 'streamdown';
import { reportError } from '../../store/connections';
import { t } from '../../l10n/t';

const LANGUAGES = ['typescript', 'tsx', 'javascript', 'json', 'bash', 'shellscript', 'rust', 'python', 'toml', 'yaml', 'markdown', 'diff', 'html', 'css', 'go'] as const;
const ALIASES: Record<string, (typeof LANGUAGES)[number]> = {
  ts: 'typescript',
  js: 'javascript',
  jsx: 'tsx',
  sh: 'shellscript',
  shell: 'shellscript',
  zsh: 'shellscript',
  rs: 'rust',
  py: 'python',
  yml: 'yaml',
  md: 'markdown',
};
const THEMES = ['github-light', 'github-dark'] as const;

const language = (name: string) => {
  const lower = name.trim().toLowerCase();
  const resolved = ALIASES[lower] ?? lower;
  return (LANGUAGES as readonly string[]).includes(resolved) ? resolved : null;
};

let highlighter: HighlighterCore | null = null;
let loading: Promise<HighlighterCore> | null = null;

function load(): Promise<HighlighterCore> {
  loading ??= createHighlighterCore({
    engine: createJavaScriptRegexEngine(),
    themes: [import('shiki/themes/github-light.mjs'), import('shiki/themes/github-dark.mjs')],
    langs: [
      import('shiki/langs/typescript.mjs'),
      import('shiki/langs/tsx.mjs'),
      import('shiki/langs/javascript.mjs'),
      import('shiki/langs/json.mjs'),
      import('shiki/langs/bash.mjs'),
      import('shiki/langs/shellscript.mjs'),
      import('shiki/langs/rust.mjs'),
      import('shiki/langs/python.mjs'),
      import('shiki/langs/toml.mjs'),
      import('shiki/langs/yaml.mjs'),
      import('shiki/langs/markdown.mjs'),
      import('shiki/langs/diff.mjs'),
      import('shiki/langs/html.mjs'),
      import('shiki/langs/css.mjs'),
      import('shiki/langs/go.mjs'),
    ],
  }).then(created => (highlighter = created));
  return loading;
}

const plain = (code: string): HighlightResult => ({
  tokens: code.split('\n').map(line => [{ content: line }]),
});

function tokens(core: HighlighterCore, code: string, lang: string): HighlightResult {
  return core.codeToTokens(code, { lang, themes: { light: THEMES[0], dark: THEMES[1] } }) as HighlightResult;
}

export const codePlugin: CodeHighlighterPlugin = {
  name: 'shiki',
  type: 'code-highlighter',
  getSupportedLanguages: () => [...LANGUAGES],
  getThemes: () => [...THEMES],
  supportsLanguage: name => language(name) !== null,
  highlight: (options, callback) => {
    const lang = language(options.language);
    // A language Shiki is not given here is shown as plain text.
    if (!lang) return plain(options.code);
    if (highlighter) return tokens(highlighter, options.code, lang);
    load()
      .then(core => callback?.(tokens(core, options.code, lang)))
      .catch(error => reportError(t("代码高亮加载失败：{{v0}}", { v0: String(error) })));
    return null;
  },
};

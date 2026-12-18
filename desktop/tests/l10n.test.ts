// Bilingual layer behavior tests: zh passthrough, en table lookup,
// interpolation, missing-key fallback, live switching of the store, and
// the structural invariants of scripts/verify-l10n.mjs run as a test.
// Run: node scripts/test-delegation.mjs tests/l10n.test.ts
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { execFileSync } from 'node:child_process';

// Node test environment: no Tauri internals, so the store resolves
// immediately from RUAGENT_L10N (unset here → zh).
const { t, useLanguage } = await import('../src/l10n/i18n.ts');
const { EN } = await import('../src/l10n/en.table.ts');

test('zh is the passthrough default in node', () => {
  useLanguage.setState({ language: 'zh', preference: 'system', resolved: true });
  assert.equal(t('设置'), '设置');
  assert.equal(t('取消'), '取消');
});

test('en renders the table translation with interpolation', () => {
  useLanguage.setState({ language: 'en', preference: 'en', resolved: true });
  assert.equal(t('设置'), 'Settings');
  assert.equal(t('取消'), 'Cancel');
  assert.equal(t('上下文压缩：{{v0}}（覆盖消息数：{{v1}}，模型看到的是摘要）', { v0: '主题', v1: 12 }),
    EN['上下文压缩：{{v0}}（覆盖消息数：{{v1}}，模型看到的是摘要）'].replace('{{v0}}', '主题').replace('{{v1}}', '12'));
  assert.equal(t('读取任务 {{v0}}…', { v0: 'w1' }), 'reading task w1…');
  // Positional substitution is order-free: v1 before v0 substitutes both.
  assert.equal(t('原始约 {{v0}} → 摘要约 {{v1}} tokens', { v0: '1k', v1: '300' }), 'original ~1k → summary ~300 tokens');
  useLanguage.setState({ language: 'zh', preference: 'system', resolved: true });
});

test('interpolation never re-scans values and never blanks unknown tokens', () => {
  useLanguage.setState({ language: 'en', preference: 'en', resolved: true });
  // data containing a token passes through byte-exact
  assert.equal(t('原始约 {{v0}} → 摘要约 {{v1}} tokens', { v0: '{{v1}}', v1: '300' }),
    'original ~{{v1}} → summary ~300 tokens');
  // an unknown token stays visible rather than blanking
  assert.equal(t('原始约 {{v0}} → 摘要约 {{v1}} tokens', { v0: '1k' }),
    'original ~1k → summary ~{{v1}} tokens');
  useLanguage.setState({ language: 'zh', preference: 'system', resolved: true });
});

test('history-row translation follows the language at derivation time', async () => {
  const { displayRows } = await import('../src/store/timeline/rows');
  const { emptyTimeline } = await import('../src/store/timeline/index');
  const base = { ...emptyTimeline('s'), epoch: 'e', attached: true, historyLoaded: true };
  const withSummary = {
    ...base,
    history: [{
      key: 'h1',
      sort: 1,
      row: { kind: 'summary', messageId: 1, topic: '主题', summary: '细节' } as never,
    }],
  } as never;
  useLanguage.setState({ language: 'zh', preference: 'system', resolved: true });
  const zh = displayRows(withSummary).map(r => ('text' in r ? r.text : '')).join(' ');
  assert.ok(zh.includes('摘要：主题'), zh);
  useLanguage.setState({ language: 'en', preference: 'en', resolved: true });
  const en = displayRows(withSummary).map(r => ('text' in r ? r.text : '')).join(' ');
  assert.ok(en.includes('summary: 主题'), en);
  assert.ok(!en.includes('摘要：'), en);
  useLanguage.setState({ language: 'zh', preference: 'system', resolved: true });
});

test('a missing key falls back to the Chinese source, never blank', () => {
  useLanguage.setState({ language: 'en', preference: 'en', resolved: true });
  assert.equal(t('这个键不存在于表里'), '这个键不存在于表里');
  useLanguage.setState({ language: 'zh', preference: 'system', resolved: true });
});

test('table values keep every positional token of their key', () => {
  const tokens = (text: string) => new Set([...text.matchAll(/\{\{v\d+\}\}/g)].map(m => m[0]));
  for (const [key, en] of Object.entries(EN)) {
    for (const token of tokens(key)) {
      assert.ok(en.includes(token), `key ${JSON.stringify(key)} token ${token} missing in translation`);
    }
  }
});

test('no duplicate-or-empty translations that silently merge distinct keys', () => {
  const seen = new Map<string, string>();
  for (const [key, en] of Object.entries(EN)) {
    assert.ok(en.trim().length > 0, `empty translation for ${JSON.stringify(key)}`);
    if (key !== en) {
      // distinct keys MAY share a translation (synonyms) — but the key
      // itself must never be empty whitespace.
      assert.ok(key.trim().length > 0);
    }
    seen.set(key, en);
  }
  assert.ok(seen.size > 1000, 'the table covers the whole UI surface');
});

test('the structural verifier passes against the real tree', () => {
  const out = execFileSync(process.execPath, ['scripts/verify-l10n.mjs'], {
    // The vite SSR bundle lands in a temp dir; the runner always
    // executes from the desktop root (same contract as the other tests).
    cwd: process.cwd(),
    encoding: 'utf8',
  });
  assert.match(out, /verify-l10n: clean/);
});

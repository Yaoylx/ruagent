// Static checks of the dreaming desktop integration (plan §7.6): no
// system notification may originate from dream-related code — the spec
// is explicit, 做梦不加角标、不弹系统通知 — and the sidebar gains exactly
// one peer button above 设置.
// Run: node scripts/test-delegation.mjs tests/dreaming_static.test.ts
import test from 'node:test';
import assert from 'node:assert/strict';
import { readFileSync, readdirSync, statSync } from 'node:fs';
import { join, resolve } from 'node:path';

// The vite SSR bundle lands in a temp dir, so import.meta.url cannot
// locate the sources; the runner always executes from the desktop root.
const src = resolve(process.cwd(), 'src');

function* sources(dir: string): Generator<string> {
  for (const entry of readdirSync(dir)) {
    const path = join(dir, entry);
    if (statSync(path).isDirectory()) yield* sources(path);
    else if (entry.endsWith('.ts') || entry.endsWith('.tsx')) yield path;
  }
}

test('dream-related production code never calls sendNotification', () => {
  const offenders: string[] = [];
  for (const path of sources(src)) {
    if (!/dream/i.test(path)) continue;
    const text = readFileSync(path, 'utf8');
    if (/sendNotification/.test(text)) offenders.push(path);
  }
  assert.deepEqual(offenders, [], `dream code must never notify: ${offenders.join(', ')}`);
});

test('the dreaming page wires no confirmation dialog into dream/run', () => {
  const page = readFileSync(join(src, 'ui/dreaming/DreamingPage.tsx'), 'utf8');
  assert.doesNotMatch(page, /Dialog/, 'no confirmation dialog in the dreaming page');
  assert.match(page, /runDream\(projectKey\)/, 'the button drives the production runDream action');
});

test('the sidebar gains exactly one 做梦 button, directly above 设置', () => {
  const sidebar = readFileSync(join(src, 'ui/sidebar/Sidebar.tsx'), 'utf8');
  // Labels go through the bilingual layer: the Chinese source string is
  // the t() key, so the structural check matches the key literals.
  assert.equal((sidebar.match(/^\s*\{t\("做梦"\)\}$/gm) ?? []).length, 1, 'exactly one 做梦 entry');
  const dream = sidebar.indexOf('t("做梦")');
  const settings = sidebar.indexOf('t("设置")');
  assert.ok(dream !== -1 && settings !== -1 && dream < settings, '做梦 renders above 设置');
});

test('dream/changed is refresh-only in the kernel client surface', () => {
  const sync = readFileSync(join(src, 'kernel/sync.ts'), 'utf8');
  const handler = sync.match(/dream\/changed[\s\S]{0,200}/);
  assert.ok(handler, 'sync handles dream/changed');
  assert.doesNotMatch(handler![0], /notify|sendNotification/, 'the push never becomes a notification');
});

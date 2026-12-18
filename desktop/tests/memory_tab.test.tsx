// SSR render of the REAL MemoryTab: scratch notes split into an
// expanded 待整理 group and a collapsed 已消化或已作废 group whose invalid
// rows keep their strike-through. SSR cannot click, so the assertions pin
// the DEFAULT rendering: the active note titles visible, the digested and
// invalid titles absent behind the collapsed count. The session-switch
// interaction regression (the fold must not leak across sessions) lives
// in tests/browser/run-browser-tests.mjs — SSR cannot reproduce the
// Inspector's same-instance sessionId-prop update at all.
// Run: node scripts/test-delegation.mjs tests/memory_tab.test.tsx
import test from 'node:test';
import assert from 'node:assert/strict';
import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';

(globalThis as any).window = {
  __TAURI_INTERNALS__: {
    invoke: () => Promise.reject({ code: -32603, message: 'no ipc in ssr tests' }),
    transformCallback: () => 0,
    unregisterCallback: () => {},
  },
};

const { seedStore } = await import('./ssr_seed.ts');
const { MemoryTab } = await import('../src/ui/inspector/MemoryTab.tsx');
const { useSessions } = await import('../src/store/sessions.ts');
const { useInspector } = await import('../src/store/inspector.ts');

const SID = 'memory-tab-session';

function note(ref: string, status: string, title: string) {
  return { ref, kind: 'note', title, status, updated: '2025-01-01T00:00:00Z' };
}

function seed() {
  seedStore(useSessions, {
    timelines: { [SID]: { attached: true, epoch: 'e-1' } },
  } as never);
  seedStore(useInspector, {
    memory: {
      [SID]: {
        loading: false,
        value: {
          entries: [
            note('project:k:n0001', 'active', 'active note one'),
            note('project:k:n0002', 'active', 'active note two'),
            note('project:k:n0003', 'digested', 'digested note title'),
            note('project:k:n0004', 'digested', 'digested note other'),
            note('project:k:n0005', 'invalid', 'invalid note title'),
            { ref: 'project:k:u0001', kind: 'user_rule', title: 'some rule', status: 'active', updated: '2025-01-01T00:00:00Z' },
          ],
        },
      },
    },
    memorySearch: {},
  } as never);
}

test('notes split into an expanded pending group and a collapsed settled group', () => {
  seed();
  const html = renderToStaticMarkup(createElement(MemoryTab, { sessionId: SID }));
  // Both group titles render, each carrying its count.
  assert.match(html, /待整理的随手记\s*2/);
  assert.match(html, /已消化或已作废的随手记\s*3/);
  // The old single 随手记 GROUP HEADER is gone — the per-row kind label
  // legitimately still reads 随手记, so the absence pins the exact
  // header markup, never the row label.
  assert.ok(!html.includes('text-ink-4">随手记</div>'), `no standalone 随手记 group header: ${html}`);
  // Active notes are visible by default.
  assert.match(html, /active note one/);
  assert.match(html, /active note two/);
  // Digested and invalid notes are folded away behind the count.
  assert.ok(!html.includes('digested note title'), 'digested notes collapsed by default');
  assert.ok(!html.includes('digested note other'), 'digested notes collapsed by default');
  assert.ok(!html.includes('invalid note title'), 'invalid notes collapsed by default');
  // The rules group still renders above the notes.
  const rulesAt = html.indexOf('规则与经验');
  const pendingAt = html.indexOf('待整理的随手记');
  assert.ok(rulesAt >= 0 && pendingAt > rulesAt, 'notes follow 规则与经验');
  // The settled group's header is a button — the fold is a toggle, not a wall.
  assert.match(html, /<button[^>]*>[\s\S]*?已消化或已作废的随手记/);
});

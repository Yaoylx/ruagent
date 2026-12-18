// Notification click routing regression — no UI (Codex review coverage).
// Drives the PRODUCTION message handler of sync.ts directly with the
// catalog controlled through the mocked Tauri boundary:
//   1. a tap before the catalog is staged, validated after load, consumed once;
//   2. tap for B while window A carries an older question: reopened never hijacks;
//   3. tap for a deleted session errors honestly, never navigates.
// Run: node scripts/test-delegation.mjs tests/notify_tap.test.ts
import test from 'node:test';
import assert from 'node:assert/strict';

type Handler = (args: any) => any;
const handlers = new Map<string, Handler>();
export const invocations: { cmd: string; args: any }[] = [];
const channels: { onmessage: (message: any) => void }[] = [];

(globalThis as any).window = {
  __TAURI_INTERNALS__: {
    invoke: (cmd: string, args: any) => {
      invocations.push({ cmd, args });
      const handler = handlers.get(cmd);
      if (!handler) return Promise.reject({ code: -32603, message: `no mock for ${cmd}` });
      const result = handler(args);
      if (result && result.__reject) return Promise.reject(result.__reject);
      return Promise.resolve(result);
    },
    transformCallback: (callback: (message: any) => void) => {
      channels.push({ onmessage: callback });
      return channels.length - 1;
    },
    unregisterCallback: () => {},
  },
};
const store = new Map<string, string>();
(globalThis as any).localStorage = {
  getItem: (key: string) => store.get(key) ?? null,
  setItem: (key: string, value: string) => void store.set(key, value),
  removeItem: (key: string) => void store.delete(key),
};

const PROJECTS = [{ key: 'pk-a', displayName: 'A', sessionCount: 1, lastUpdated: 't' }];
const SESSIONS_A = [
  { id: 'sess-old', title: 'old', status: 'idle', owner: { kind: 'thisServer' }, updatedAt: 't', daemonManaged: false },
  { id: 'sess-target', title: 'target', status: 'idle', owner: { kind: 'thisServer' }, updatedAt: 't', daemonManaged: false },
];

let slowCatalog = false;
function reset() {
  handlers.clear();
  invocations.length = 0;
  handlers.set('kernel_request', async ({ method }: any) => {
    if (slowCatalog) await new Promise(r => setTimeout(r, 60));
    if (method === 'project/list') return PROJECTS;
    if (method === 'session/list') return SESSIONS_A;
    if (method === 'kernel/status') return [];
    if (method === 'session/attach') throw { code: -32000, data: { code: 'SESSION_NOT_HOSTED' }, message: 'x' };
    if (method === 'session/history') return { rows: [], hasMoreBefore: false, legacyFormat: false };
    if (method === 'worker/list') return [];
    throw { code: -32603, message: `unexpected ${method}` };
  });
}

const settle = async (rounds = 16) => {
  for (let i = 0; i < rounds; i++) await new Promise(r => setTimeout(r, 5));
};

async function freshStores() {
  const { useSessions } = await import('../src/store/sessions.ts');
  const { useConnection } = await import('../src/store/connections.ts');
  useSessions.setState({
    selection: { kind: 'none' },
    projects: { loading: false },
    sessions: {},
    timelines: {},
  } as any);
  // The initialize handshake completed — the precondition of any
  // catalog RPC ever answering (consumption waits for exactly this).
  useConnection.setState({ errors: [], focused: true, kernel: { state: 'running' }, initialize: { protocolVersion: 8 } } as any);
  return { useSessions, useConnection };
}

test('tap before catalog: staged, validated after load, navigated exactly once', async () => {
  reset();
  slowCatalog = true;
  const { onMessage } = await import('../src/kernel/sync.ts');
  const { useSessions } = await freshStores();
  // Catalog is empty (nothing loaded): the tap must wait, not navigate.
  onMessage({ type: 'notify/tap', userinfo: { sid: 'sess-target', pk: 'pk-a' } } as any);
  await settle(3);
  let sel = useSessions.getState().selection as any;
  assert.ok(sel.kind !== 'session' || sel.sessionId !== 'sess-target',
    `must not navigate before validation: ${JSON.stringify(sel)}`);
  // The tap itself triggered the session list load; it resolves and the
  // staged tap consumes exactly once.
  await settle(20);
  sel = useSessions.getState().selection as any;
  assert.equal(sel.kind, 'session');
  assert.equal(sel.sessionId, 'sess-target');
  assert.equal(sel.projectKey, 'pk-a');
});

test('tap for B is not hijacked by the reopen question-jump of window A', async () => {
  reset();
  slowCatalog = false;
  const { onMessage, loadProjects } = await import('../src/kernel/sync.ts');
  const { useSessions } = await freshStores();
  await loadProjects();
  // Window A (sess-old) carries an older open question.
  useSessions.setState(state => ({
    timelines: {
      ...state.timelines,
      'sess-old': {
        sessionId: 'sess-old',
        workers: [{ taskId: 'w1', pendingQuestions: [{ requestId: 'r1' }] }],
        questionSince: { 'q:w1:r1': 1 },
      } as any,
    },
  }));
  // Cold banner click order: notify/tap then app/reopened — the shell
  // marks the activation as click-caused (it correlates where both
  // events serialize).
  onMessage({ type: 'notify/tap', userinfo: { sid: 'sess-target', pk: 'pk-a' } } as any);
  onMessage({ type: 'app/reopened', notificationClick: true } as any);
  await settle(20);
  const sel = useSessions.getState().selection as any;
  assert.equal(sel.kind, 'session');
  assert.equal(sel.sessionId, 'sess-target', 'reopened must not hijack the click target');
});

async function plantQuestion(sessionId: string, projectKey: string) {
  const { projectOf } = await import('../src/kernel/sync.ts');
  const { useSessions } = await import('../src/store/sessions.ts');
  projectOf.set(sessionId, projectKey);
  const timelines = useSessions.getState().timelines;
  useSessions.setState({
    timelines: {
      ...timelines,
      [sessionId]: {
        ...(timelines[sessionId] ?? { sessionId }),
        workers: [{
          taskId: 'task-q', state: 'waiting for your input', activity: [],
          pendingQuestions: [{ requestId: 'q1', method: '_pi/input', title: 'input?' }],
        }],
        questionSince: { 'q:task-q:q1': 1 },
      } as any,
    },
  });
}

test('reopen without any tap still jumps to the oldest question', async () => {
  reset();
  slowCatalog = false;
  const sync = await import('../src/kernel/sync.ts');
  // Real-world precondition of ANY reopen: the window was deactivated
  // before — the blur event is what separates this activation from the
  // previous one (production emits it on every hide/minimize/focus loss).
  sync.onMessage({ type: 'window/focus', focused: false } as any);
  const { useSessions } = await freshStores();
  await sync.loadProjects();
  await sync.loadSessions('pk-a');
  await plantQuestion('sess-q', 'pk-a');
  await settle(20);
  sync.onMessage({ type: 'app/reopened' } as any);
  await settle(20);
  const sel = useSessions.getState().selection as any;
  assert.equal(sel.kind, 'session');
  assert.equal(sel.sessionId, 'sess-q', 'a notification-free reopen keeps the question jump');
});

test('reopen arriving before the tap message is still suppressed once the tap lands', async () => {
  reset();
  slowCatalog = false;
  const sync = await import('../src/kernel/sync.ts');
  const { useSessions } = await freshStores();
  await sync.loadProjects();
  await sync.loadSessions('pk-a');
  await plantQuestion('sess-q', 'pk-a');
  await settle(20);
  // Worst activation order: the shell emits reopened BEFORE the tap
  // crosses the channel. The deferred decision must see the tap.
  sync.onMessage({ type: 'app/reopened', notificationClick: true } as any);
  sync.onMessage({ type: 'notify/tap', userinfo: { sid: 'sess-target', pk: 'pk-a' } } as any);
  await settle(30);
  const sel = useSessions.getState().selection as any;
  assert.equal(sel.sessionId, 'sess-target', 'the click wins even when reopen was emitted first');
});

test('independent Dock reopen days later still jumps even on the old tap target', async () => {
  reset();
  slowCatalog = false;
  const sync = await import('../src/kernel/sync.ts');
  const { useSessions } = await freshStores();
  await sync.loadProjects();
  await sync.loadSessions('pk-a');
  await plantQuestion('sess-q', 'pk-a');
  // The user IS sitting on the session an old notification click once
  // opened. An independent reopen — no click — must jump normally:
  // the correlation belongs to the activation, not to the selection.
  useSessions.setState({ selection: { kind: 'session', projectKey: 'pk-a', sessionId: 'sess-target' } } as any);
  // The user hid the window (⌘H/菜单 Hide — every path ends in blur)
  // before clicking the Dock independently: activation boundary.
  sync.onMessage({ type: 'window/focus', focused: false } as any);
  sync.onMessage({ type: 'app/reopened', notificationClick: false } as any);
  await settle(20);
  const sel = useSessions.getState().selection as any;
  assert.equal(sel.sessionId, 'sess-q', 'an independent reopen never inherits an old click');
});

test('project list failure ends the click honestly without retry loops', async () => {
  reset();
  slowCatalog = false;
  const sync = await import('../src/kernel/sync.ts');
  const { useSessions } = await freshStores();
  // No project data at all, and the load failed.
  useSessions.setState({
    projects: { loading: false, error: 'connection lost' },
  } as any);
  sync.onMessage({ type: 'notify/tap', userinfo: { sid: 'sess-target', pk: 'pk-a' } } as any);
  await settle(20);
  const { useConnection } = await import('../src/store/connections.ts');
  const errors = useConnection.getState().errors as any[];
  assert.ok(errors.length > 0, 'the failure must surface honestly');
  assert.equal((useSessions.getState().selection as any).kind, 'none', 'never navigates blind');
});

test('refresh-in-flight over an existing list waits once then navigates', async () => {
  reset();
  slowCatalog = true;
  const sync = await import('../src/kernel/sync.ts');
  const { useSessions } = await freshStores();
  await sync.loadProjects();
  // Prime the list once, then start a SLOW refresh before the tap.
  await sync.loadSessions('pk-a');
  void sync.loadSessions('pk-a');
  sync.onMessage({ type: 'notify/tap', userinfo: { sid: 'sess-target', pk: 'pk-a' } } as any);
  await settle(4);
  let sel = useSessions.getState().selection as any;
  assert.ok(sel.kind !== 'session' || sel.sessionId !== 'sess-target', 'must wait for the refresh, not act on mid-update data');
  await settle(30);
  sel = useSessions.getState().selection as any;
  assert.equal(sel.sessionId, 'sess-target', 'navigates exactly once after the refresh lands');
});

test('tap for a deleted session errors honestly and never navigates', async () => {
  reset();
  slowCatalog = false;
  const { onMessage, loadProjects } = await import('../src/kernel/sync.ts');
  const { useSessions, useConnection } = await freshStores();
  await loadProjects();
  onMessage({ type: 'notify/tap', userinfo: { sid: 'sess-deleted', pk: 'pk-a' } } as any);
  await settle(20);
  const sel = useSessions.getState().selection as any;
  assert.equal(sel.kind, 'none', `must never fall back to another session: ${JSON.stringify(sel)}`);
  const errors: { text: string }[] = (useConnection.getState() as any).errors ?? [];
  assert.ok(errors.some(e => e.text.includes('已不存在')),
    `expected honest deleted-target error, got ${JSON.stringify(errors)}`);
});

test('tap for a revoked project errors honestly and never navigates', async () => {
  reset();
  slowCatalog = false;
  const { onMessage, loadProjects } = await import('../src/kernel/sync.ts');
  const { useSessions, useConnection } = await freshStores();
  await loadProjects();
  onMessage({ type: 'notify/tap', userinfo: { sid: 'sess-target', pk: 'pk-revoked' } } as any);
  await settle(20);
  const sel = useSessions.getState().selection as any;
  assert.equal(sel.kind, 'none');
  const errors: { text: string }[] = (useConnection.getState() as any).errors ?? [];
  assert.ok(errors.some(e => e.text.includes('授权可能已撤销')),
    `expected honest revoked-project error, got ${JSON.stringify(errors)}`);
});

// --- acceptance coverage for the activation-ownership semantics (final) ---

test('slow reply across activations: late tap proof navigates, then independent reopen jumps', async () => {
  reset();
  slowCatalog = true;
  const sync = await import('../src/kernel/sync.ts');
  const { useSessions } = await freshStores();
  await sync.loadProjects();
  await plantQuestion('sess-q', 'pk-a');
  // The click arrives while the catalog proof is slow; before the proof
  // lands the user hides the window (activation boundary).
  sync.onMessage({ type: 'notify/tap', userinfo: { sid: 'sess-target', pk: 'pk-a' } } as any);
  sync.onMessage({ type: 'window/focus', focused: false } as any);
  // The slow proof now lands in the NEXT activation: the click still
  // navigates — the user asked for exactly this session, and nothing
  // has claimed the selection in between.
  await settle(30);
  let sel = useSessions.getState().selection as any;
  assert.equal(sel.sessionId, 'sess-target',
    'a late cross-activation proof still navigates to the click target');
  // After it, an independent reopen (new activation, no click) must
  // jump to the pending question — the old click owns nothing anymore.
  sync.onMessage({ type: 'window/focus', focused: false } as any);
  sync.onMessage({ type: 'app/reopened', notificationClick: false } as any);
  await settle(20);
  sel = useSessions.getState().selection as any;
  assert.equal(sel.sessionId, 'sess-q',
    'the independent reopen after the cross-activation click jumps to the question');
});

test('expired target, reopen-first order: error reported, no jump to other questions', async () => {
  reset();
  slowCatalog = false;
  const sync = await import('../src/kernel/sync.ts');
  const { useSessions, useConnection } = await freshStores();
  await sync.loadProjects();
  await sync.loadSessions('pk-a');
  await plantQuestion('sess-q', 'pk-a');
  useSessions.setState({ selection: { kind: 'none' } } as any);
  // reopen(false) first, then a click whose target does not exist:
  // the click owns this activation — the fallback jump must NOT run,
  // and the honest error surfaces instead of any navigation.
  sync.onMessage({ type: 'app/reopened', notificationClick: false } as any);
  sync.onMessage({ type: 'notify/tap', userinfo: { sid: 'sess-missing', pk: 'pk-a' } } as any);
  await settle(20);
  const errors = (useConnection.getState().errors as any[]).map(e => e.text);
  assert.ok(errors.some(t => t.includes('不存在')), `honest error expected: ${errors}`);
  const sel = useSessions.getState().selection as any;
  assert.ok(sel.kind !== 'session' || (sel.sessionId !== 'sess-q' && sel.sessionId !== 'sess-missing'),
    `an expired click must never let the activation select another question: ${JSON.stringify(sel)}`);
});

test('expired target, tap-first order: error reported, no jump to other questions', async () => {
  reset();
  slowCatalog = false;
  const sync = await import('../src/kernel/sync.ts');
  const { useSessions, useConnection } = await freshStores();
  await sync.loadProjects();
  await sync.loadSessions('pk-a');
  await plantQuestion('sess-q', 'pk-a');
  useSessions.setState({ selection: { kind: 'none' } } as any);
  sync.onMessage({ type: 'notify/tap', userinfo: { sid: 'sess-missing', pk: 'pk-a' } } as any);
  sync.onMessage({ type: 'app/reopened', notificationClick: true } as any);
  await settle(20);
  const errors = (useConnection.getState().errors as any[]).map(e => e.text);
  assert.ok(errors.some(t => t.includes('不存在')), `honest error expected: ${errors}`);
  const sel = useSessions.getState().selection as any;
  assert.ok(sel.kind !== 'session' || sel.sessionId !== 'sess-q',
    `tap-first expired click must not end on the question either: ${JSON.stringify(sel)}`);
});

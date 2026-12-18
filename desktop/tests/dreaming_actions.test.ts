// Dreaming desktop actions (plan §7.6) — drives the PRODUCTION kernel/
// modules against the mocked Tauri IPC boundary. The assertions are the
// wire calls and the store facts around the ONE subscription invariant:
// a daemon-managed dream session is subscribed exactly while it is
// shown — covering catalog pushes, lagged resyncs, reconnects, window
// reloads, late replies and navigation, plus the page actions.
//
// Synchronization: deferred-reply gates model late wire answers; where
// the production code itself is the only clock, `drain()` flushes the
// microtask/setImmediate chain a fixed number of rounds — there is no
// sleeping and no polling for a condition.
// Run: node scripts/test-delegation.mjs tests/dreaming_actions.test.ts
import test from 'node:test';
import assert from 'node:assert/strict';

type Handler = (args: any) => any;
const handlers = new Map<string, Handler>();
const invocations: { cmd: string; args: any }[] = [];
const channels: { onmessage: (message: any) => void }[] = [];
const channelIndex = new WeakMap<object, number>();
function pushMessage(message: any, channel?: { onmessage: (m: any) => void }) {
  const target = channel ?? channels.at(-1)!;
  const index = channelIndex.get(target) ?? 0;
  channelIndex.set(target, index + 1);
  target.onmessage({ index, message });
}

const gates = new Map<string, { resolve: (value: any) => void }[]>();
function hold(method: string) {
  const list = gates.get(method) ?? [];
  gates.set(method, list);
  return {
    release(value: any) {
      const gate = list.shift();
      if (!gate) throw new Error(`no held ${method} to release`);
      gate.resolve(value);
    },
    pending: () => list.length,
  };
}

(globalThis as any).window = {
  __TAURI_INTERNALS__: {
    invoke: (cmd: string, args: any) => {
      invocations.push({ cmd, args });
      if (cmd === 'kernel_request' && gates.has(args.method)) {
        return new Promise(resolve => gates.get(args.method)!.push({ resolve }));
      }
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
// Node has no localStorage; the legacy notification-pref migration reads
// it on the first v7 connection (same shim as notify_tap.test.ts).
const store = new Map<string, string>();
(globalThis as any).localStorage = {
  getItem: (key: string) => store.get(key) ?? null,
  setItem: (key: string, value: string) => void store.set(key, value),
  removeItem: (key: string) => void store.delete(key),
};

/// Tests that push channel messages without going through `start()` need
/// a registered channel; a failing subscribe creates exactly one.
async function ensureChannel() {
  if (channels.length > 0) return;
  handlers.set('kernel_subscribe', () => ({ __reject: { code: -32000, message: 'unused in this scenario' } }));
  await sync.start();
}

const RUNNING = { state: 'running', pid: 1, program: 'x', logPath: '' };
const INIT = { protocolVersion: 7, kernelVersion: 'x', auth: { scope: { kind: 'local' } } };

const calls = (method: string) => invocations.filter(i => i.cmd === 'kernel_request' && i.args.method === method);

/// Fixed microtask/setImmediate drain — the production promises are the
/// only clock being awaited; nothing here polls or sleeps.
const drain = async (rounds = 30) => {
  for (let i = 0; i < rounds; i++) await new Promise(r => setImmediate(r));
};

function snapshotOf(projectKey: string, sessionId: string, over: Record<string, unknown> = {}) {
  return {
    session: { id: sessionId, title: `做梦：${projectKey}`, status: 'active', projectKey },
    status: { state: 'running' },
    model: { providerId: 'p', modelId: 'm' },
    workers: [],
    workingState: { revision: 1, todos: [] },
    epoch: 'e1',
    seq: 0,
    ...over,
  };
}
function summaryOf(id: string, owner: object) {
  return { id, title: `做梦：测试 ${id}`, status: 'active', updatedAt: '2026-01-01T00:00:00Z', model: 'm', tags: [], owner };
}
function kernelConfig(root: string, key: string) {
  return {
    home: '/home', globalConfigPath: '/g', projectConfigPath: '/p',
    projectKey: key, projectRoot: root, projectDisplayName: 'dreaming',
  };
}
const SOURCE = { key: 'src-p1', root: '/src/p1', displayName: 'P1', isGit: true, sessionCount: 1, lastUpdated: 'x' };
const DREAMING = { key: 'dreaming-key', root: '/dreaming', displayName: '做梦工作区', isGit: true };
function dreamStatus(over: Record<string, unknown> = {}) {
  return {
    projectKey: 'src-p1', configured: true, strategy: 'off', recommended: 'notes',
    run: { running: false, pendingManual: false, pendingAuto: false },
    undigestedNotes: 0, dreamingProject: DREAMING,
    ...over,
  };
}
const notHosted = () => ({ __reject: { code: -32000, message: 'not hosted', data: { code: 'SESSION_NOT_HOSTED' } } });

const sync = await import('../src/kernel/sync.ts');
const actions = await import('../src/kernel/actions.ts');
const dreaming = await import('../src/kernel/dreaming.ts');
const effects = await import('../src/kernel/effects.ts');
const { useSessions } = await import('../src/store/sessions.ts');
const { useConnection } = await import('../src/store/connections.ts');

async function resetStores() {
  // Isolation, not inter-test waiting: leftover deferred-reply gates of
  // the PREVIOUS scenario are answered with a benign empty result so the
  // in-flight production flow they hold settles inside the reset instead
  // of blocking the next scenario's chain behind an unresolved promise.
  for (const [method, list] of gates) {
    while (list.length > 0) list.shift()!.resolve({});
    gates.delete(method);
  }
  // Isolation, not inter-test waiting: the PREVIOUS scenario's in-flight
  // chain tasks are production-correct async work that settles on its
  // own — the reset clears the coordinator first (no new reconciles),
  // restores the stores, then drains so leftover tasks finish inside the
  // reset instead of polluting the next scenario's wire record.
  sync.resetManagedCoordinator();
  useSessions.setState({
    projects: { loading: false },
    drafts: [],
    sessions: {},
    selection: { kind: 'none' },
    view: 'main',
    timelines: {},
    loadErrors: {},
    createError: null,
    hostingIds: {},
    configs: {},
    scrollTo: null,
    deleteNotices: {},
    dreamStatuses: {},
    dreamSourceProjectKey: undefined,
    dreamTargetKey: undefined,
    dreamingProject: undefined,
  });
  useConnection.setState({
    kernel: RUNNING as never, initialize: INIT as never, subscribeError: null, errors: [], quit: { phase: 'idle' },
    closing: {}, focused: true, restoring: false, restoreError: null,
  });
  await drain(6);
}

/// The standard wire for one managed dream session of the dreaming project.
function wireDreamSession(managed: string, owner: object, extra: Record<string, Handler> = {}) {
  const summary = summaryOf(managed, owner);
  handlers.set('kernel_request', ({ method, params }: any) => {
    if (method === 'session/list') return [summary];
    if (method === 'session/open') return { sessionId: managed };
    if (method === 'session/attach') return snapshotOf('dreaming-key', managed);
    if (method === 'session/detach') return { sessionId: managed };
    if (method === 'session/history') return { rows: [], hasMoreBefore: false, legacyFormat: false };
    if (method === 'kernel/config') return kernelConfig('/dreaming', 'dreaming-key');
    if (method === 'worker/list') return [];
    if (method === 'kernel/status') {
      return [{ sessionId: managed, projectKey: 'dreaming-key', daemonManaged: true, turnRunning: false, activeWorkers: [], pendingQuestions: 0 }];
    }
    if (extra[method]) return extra[method](params);
    throw { code: -32603, message: `unexpected ${method}` };
  });
}

test('startup: kernel/status never auto-attaches a daemonManaged session, a plain hosted one attaches', async () => {
  await resetStores();
  invocations.length = 0;
  handlers.clear();
  const plain = 'plain-s1';
  const managed = 'dream-s1';
  handlers.set('kernel_subscribe', () => ({ kernel: RUNNING, initialize: INIT }));
  handlers.set('kernel_request', ({ method }: any) => {
    if (method === 'project/list') return [SOURCE];
    if (method === 'session/list') return [];
    if (method === 'kernel/status') {
      return [
        { sessionId: plain, projectKey: 'src-p1', daemonManaged: false, turnRunning: false, activeWorkers: [], pendingQuestions: 0 },
        { sessionId: managed, projectKey: 'dreaming-key', daemonManaged: true, turnRunning: false, activeWorkers: [], pendingQuestions: 0 },
      ];
    }
    if (method === 'session/attach') return snapshotOf('src-p1', plain);
    if (method === 'session/detach') {
      return { __reject: { code: -32000, message: 'not attached', data: { code: 'SESSION_NOT_ATTACHED' } } };
    }
    throw { code: -32603, message: `unexpected ${method}` };
  });
  useConnection.setState({ kernel: null, initialize: null, subscribeError: null });
  await sync.start();
  await drain();
  assert.equal(useSessions.getState().timelines[managed]?.attached ?? false, false, 'daemonManaged not attached');
  assert.equal(useSessions.getState().timelines[plain]?.attached, true, 'plain hosted session attached (control)');
  assert.equal(calls('session/attach').filter(c => c.args.params.sessionId === managed).length, 0);
});

test('cold start probe-detaches hosted dream sessions: a reload leak on the live connection ends', async () => {
  await resetStores();
  invocations.length = 0;
  handlers.clear();
  const managed = 'dream-s2';
  wireDreamSession(managed, { kind: 'thisServer' });
  handlers.set('kernel_subscribe', () => ({ kernel: RUNNING, initialize: INIT }));
  handlers.set('kernel_request', ((orig: any) => (args: any) => {
    if (args.method === 'project/list') return [SOURCE];
    if (args.method === 'session/list' && args.params.projectKey !== 'dreaming-key') return [];
    return orig(args);
  })(handlers.get('kernel_request')));
  useConnection.setState({ kernel: null, initialize: null, subscribeError: null });
  await sync.start();
  await drain();
  // The store cannot know whether a previous window of this same
  // connection subscribed — the coordinator sends the probe detach.
  // With the mock answering SESSION_NOT_ATTACHED-less success this is
  // the leak repair; a genuine cold start answers NOT_ATTACHED, which
  // the production code treats as the silent expected case.
  assert.equal(calls('session/detach').filter(c => c.args.params.sessionId === managed).length, 1, 'anti-leak probe detach');
  assert.equal(calls('session/attach').filter(c => c.args.params.sessionId === managed).length, 0);
});

test('catalog/changed with a daemonManaged session does not attach it either', async () => {
  await resetStores();
  invocations.length = 0;
  useSessions.setState({
    projects: { value: [SOURCE], loading: false },
    dreamingProject: DREAMING,
    view: 'main',
    selection: { kind: 'none' },
  });
  const managed = 'dream-s3';
  handlers.set('kernel_request', ({ method }: any) => {
    if (method === 'project/list') return [SOURCE];
    if (method === 'session/list') return [];
    if (method === 'session/detach') {
      return { __reject: { code: -32000, message: 'x', data: { code: 'SESSION_NOT_ATTACHED' } } };
    }
    throw { code: -32603, message: `unexpected ${method}` };
  });
  sync.onCatalogChanged({
    projectKeys: ['src-p1'],
    sessions: [{ sessionId: managed, projectKey: 'dreaming-key', daemonManaged: true, running: false }],
  });
  await drain();
  assert.equal(useSessions.getState().timelines[managed]?.attached ?? false, false);
  assert.equal(calls('session/attach').filter(c => c.args.params.sessionId === managed).length, 0);
});

test('dream/run: one click sends exactly one request', async () => {
  await resetStores();
  invocations.length = 0;
  handlers.set('kernel_request', ({ method }: any) => {
    if (method === 'dream/run') return { result: 'started' };
    if (method === 'dream/status') return dreamStatus();
    throw { code: -32603, message: `unexpected ${method}` };
  });
  const admission = await dreaming.runDream('src-p1');
  assert.equal(admission, 'started');
  assert.equal(calls('dream/run').length, 1, 'exactly one dream/run on the wire');
  assert.deepEqual(calls('dream/run')[0]!.args.params, { projectKey: 'src-p1' });
  await drain();
  assert.equal(useSessions.getState().dreamingProject?.key, 'dreaming-key', 'status refresh stores the dreaming project');
});

test('opening the dream session loads summary and config; send reaches turn/start; stop reaches turn/stop', async () => {
  await ensureChannel();
  await resetStores();
  invocations.length = 0;
  const managed = 'dream-s5';
  let turnStarted = false;
  handlers.set('kernel_request', ({ method, params }: any) => {
    if (method === 'session/list') return [summaryOf(managed, { kind: 'thisServer' })];
    if (method === 'session/attach') {
      return snapshotOf('dreaming-key', managed, turnStarted
        ? { activeTurn: { turnId: 'run:t1', text: 'x', startedAtMs: 1, stopRequested: false, partialMessages: [], origin: 'user_input' }, seq: 1 }
        : {});
    }
    if (method === 'session/detach') return { sessionId: managed };
    if (method === 'session/history') return { rows: [], hasMoreBefore: false, legacyFormat: false };
    if (method === 'kernel/config') return kernelConfig('/dreaming', 'dreaming-key');
    if (method === 'worker/list') return [];
    if (method === 'turn/start') {
      turnStarted = true;
      return { turnId: 'run:t1' };
    }
    if (method === 'turn/stop') return { workerCancels: [] };
    if (method === 'kernel/status') {
      return [{ sessionId: managed, projectKey: 'dreaming-key', daemonManaged: true, turnRunning: true, activeWorkers: [], pendingQuestions: 0 }];
    }
    throw { code: -32603, message: `unexpected ${method}` };
  });
  useSessions.setState({ dreamingProject: DREAMING, projects: { value: [SOURCE], loading: false } });
  await actions.viewDreamSession('src-p1', 'dreaming-key', managed);
  await drain();
  assert.equal(useSessions.getState().dreamSourceProjectKey, 'src-p1', 'source project recorded for the return');
  assert.deepEqual(useSessions.getState().selection, { kind: 'session', projectKey: 'dreaming-key', sessionId: managed });
  assert.equal(useSessions.getState().timelines[managed]?.attached, true, 'attached while being viewed');
  assert.equal(useSessions.getState().sessions['dreaming-key']?.value?.[0]?.title, summaryOf(managed, {}).title);
  assert.ok(
    invocations.some(i => i.cmd === 'kernel_request' && i.args.method === 'kernel/config' && i.args.params.cwd === '/dreaming'),
    'config loaded from the dreaming workspace root',
  );
  await actions.send('继续整理 wiki');
  assert.equal(calls('turn/start').length, 1);
  // The turn arrives the way it does in production: a durable
  // turn/started event on the session channel.
  pushMessage({
    type: 'notification',
    method: 'session/event',
    params: {
      sessionId: managed,
      epoch: 'e1',
      seq: 1,
      kind: 'turn/started',
      payload: { turnId: 'run:t1', text: '继续整理 wiki', startedAtMs: 1, origin: 'user_input' },
    },
  });
  await drain();
  assert.equal(useSessions.getState().timelines[managed]?.activeTurn?.turnId, 'run:t1');
  await actions.stop(managed);
  assert.equal(calls('turn/stop').length, 1);
  assert.deepEqual(calls('turn/stop')[0]!.args.params.target, { turnId: 'run:t1' });
});

test('idle dream session (owner none) goes through session/open before attaching', async () => {
  await resetStores();
  invocations.length = 0;
  const managed = 'dream-s6';
  let attachCount = 0;
  handlers.set('kernel_request', ({ method }: any) => {
    if (method === 'session/list') return [summaryOf(managed, { kind: 'none' })];
    if (method === 'session/open') return { sessionId: managed };
    if (method === 'session/attach') {
      attachCount += 1;
      // The daemon answers SESSION_NOT_HOSTED until session/open hosts
      // it — the coordinator's fallback ordering under test.
      if (attachCount === 1) return notHosted();
      return snapshotOf('dreaming-key', managed);
    }
    if (method === 'session/detach') return { sessionId: managed };
    if (method === 'session/history') return { rows: [], hasMoreBefore: false, legacyFormat: false };
    if (method === 'kernel/config') return kernelConfig('/dreaming', 'dreaming-key');
    if (method === 'worker/list') return [];
    if (method === 'kernel/status') {
      return [{ sessionId: managed, projectKey: 'dreaming-key', daemonManaged: true, turnRunning: false, activeWorkers: [], pendingQuestions: 0 }];
    }
    throw { code: -32603, message: `unexpected ${method}` };
  });
  useSessions.setState({ dreamingProject: DREAMING, projects: { value: [SOURCE], loading: false } });
  await actions.viewDreamSession('src-p1', 'dreaming-key', managed);
  await drain();
  // The coordinator's real order: attach → SESSION_NOT_HOSTED →
  // session/open → attach. open is hosting, never a subscription.
  const wireOrder = invocations
    .filter(i => i.cmd === 'kernel_request' && ['session/attach', 'session/open'].includes(i.args.method))
    .map(i => i.args.method);
  assert.deepEqual(wireOrder, ['session/attach', 'session/open', 'session/attach']);
  assert.equal(useSessions.getState().timelines[managed]?.attached, true);
});

test('leaving the dream session detaches it; returning to the dreaming page restores the source project', async () => {
  await resetStores();
  invocations.length = 0;
  const managed = 'dream-s7';
  wireDreamSession(managed, { kind: 'thisServer' });
  useSessions.setState({ dreamingProject: DREAMING, projects: { value: [SOURCE], loading: false } });
  await actions.viewDreamSession('src-p1', 'dreaming-key', managed);
  await drain();
  assert.equal(useSessions.getState().timelines[managed]?.attached, true);
  assert.equal(calls('session/detach').length, 0, 'attached while viewed — no premature detach');
  useSessions.setState({ view: 'settings' });
  await drain();
  assert.equal(calls('session/detach').length, 1, 'leaving sent session/detach');
  assert.deepEqual(calls('session/detach')[0]!.args.params, { sessionId: managed });
  assert.equal(useSessions.getState().timelines[managed]?.attached ?? false, false, 'local attached cleared');
  useSessions.setState({ view: 'dreaming' });
  const state = useSessions.getState();
  const target = dreaming.resolveDreamTarget({
    selection: { kind: 'none' },
    registeredKeys: (state.projects.value ?? []).map(p => p.key),
    dreamingKey: state.dreamingProject?.key,
    dreamSourceKey: state.dreamSourceProjectKey,
    manualKey: state.dreamTargetKey,
  });
  assert.deepEqual(target, { kind: 'project', projectKey: 'src-p1' }, 'returning lands on dreamSourceProjectKey');
});

test('returning to the still-selected dream session re-attaches through the coordinator', async () => {
  await resetStores();
  invocations.length = 0;
  const managed = 'dream-s8';
  wireDreamSession(managed, { kind: 'thisServer' });
  useSessions.setState({ dreamingProject: DREAMING, projects: { value: [SOURCE], loading: false } });
  await actions.viewDreamSession('src-p1', 'dreaming-key', managed);
  await drain();
  assert.equal(useSessions.getState().timelines[managed]?.attached, true);
  useSessions.setState({ view: 'settings' });
  await drain();
  assert.equal(useSessions.getState().timelines[managed]?.attached ?? false, false);
  const attachBefore = calls('session/attach').length;
  // The selection still names the dream session; flipping the view back
  // to main is what makes it visible again — no further user action.
  useSessions.setState({ view: 'main' });
  await drain();
  assert.equal(useSessions.getState().timelines[managed]?.attached, true, 're-attached on return');
  assert.ok(calls('session/attach').length > attachBefore, 'a fresh attach went out');
  assert.equal(calls('session/detach').length, 1, 'exactly one detach in between — no churn');
});

test('re-entering while the detach is in flight still ends subscribed', async () => {
  await resetStores();
  invocations.length = 0;
  const managed = 'dream-s9';
  wireDreamSession(managed, { kind: 'thisServer' });
  useSessions.setState({ dreamingProject: DREAMING, projects: { value: [SOURCE], loading: false } });
  await actions.viewDreamSession('src-p1', 'dreaming-key', managed);
  await drain();
  const gate = hold('session/detach');
  useSessions.setState({ view: 'settings' });
  await drain(3);
  assert.equal(gate.pending(), 1, 'detach in flight');
  // The user comes back before the answer lands: the chain orders the
  // re-attach strictly after this detach.
  await actions.viewDreamSession('src-p1', 'dreaming-key', managed);
  gate.release({ sessionId: managed });
  await drain();
  assert.equal(useSessions.getState().timelines[managed]?.attached, true, 'subscribed at the end');
  const attaches = calls('session/attach').filter(c => c.args.params.sessionId === managed).length;
  const detaches = calls('session/detach').filter(c => c.args.params.sessionId === managed).length;
  assert.equal(detaches, 1);
  assert.ok(attaches >= 2, 'one re-attach after the in-flight detach');
});

test('a late session/open-adjacent reply after switching away leaves no subscription', async () => {
  await resetStores();
  invocations.length = 0;
  const managed = 'dream-s10';
  wireDreamSession(managed, { kind: 'none' });
  const gate = hold('session/list');
  useSessions.setState({ dreamingProject: DREAMING, projects: { value: [SOURCE], loading: false } });
  const opened = actions.viewDreamSession('src-p1', 'dreaming-key', managed);
  await drain(3);
  assert.equal(gate.pending(), 1, 'session/list in flight');
  useSessions.setState({ view: 'settings' });
  gate.release([]);
  await opened.catch(() => {});
  await drain();
  assert.equal(calls('session/attach').filter(c => c.args.params.sessionId === managed).length, 0, 'never attached after switching away');
  assert.equal(useSessions.getState().timelines[managed]?.attached ?? false, false);
});

test('an attach that completes after navigation is corrected by exactly one detach and drops held events', async () => {
  await ensureChannel();
  await resetStores();
  invocations.length = 0;
  const managed = 'dream-s11';
  wireDreamSession(managed, { kind: 'thisServer' });
  const gate = hold('session/attach');
  useSessions.setState({ dreamingProject: DREAMING, projects: { value: [SOURCE], loading: false } });
  const opened = actions.viewDreamSession('src-p1', 'dreaming-key', managed);
  await drain(3);
  assert.equal(gate.pending(), 1, 'session/attach in flight');
  // Navigation mid-flight, then a worker question arrives still held for
  // the reply window — nobody is looking, so it must never notify.
  useSessions.setState({ selection: { kind: 'none' }, view: 'main' });
  useConnection.setState({ focused: false });
  gate.release(snapshotOf('dreaming-key', managed));
  await opened.catch(() => {});
  pushMessage({
    type: 'notification',
    method: 'session/event',
    params: {
      sessionId: managed,
      epoch: 'e1',
      seq: 1,
      kind: 'worker/inputRequested',
      payload: { address: { taskId: 'w1', generation: 'g' }, question: { title: 'audit question', requestId: 'q1', method: 'x', details: {} } },
    },
  });
  await drain();
  const attaches = calls('session/attach').filter(c => c.args.params.sessionId === managed).length;
  const detaches = calls('session/detach').filter(c => c.args.params.sessionId === managed).length;
  assert.equal(attaches, 1, 'the in-flight attach completed');
  assert.equal(detaches, 1, 'exactly one correcting detach followed it');
  assert.equal(useSessions.getState().timelines[managed]?.attached ?? false, false, 'no residual subscription');
});

test('a late session/lagged while not viewing never re-subscribes', async () => {
  await resetStores();
  invocations.length = 0;
  const managed = 'dream-s12';
  handlers.set('kernel_request', ({ method }: any) => {
    if (method === 'session/attach') return snapshotOf('dreaming-key', managed);
    if (method === 'session/detach') return { sessionId: managed };
    if (method === 'session/history') return { rows: [], hasMoreBefore: false, legacyFormat: false };
    throw { code: -32603, message: `unexpected ${method}` };
  });
  useSessions.setState({ dreamingProject: DREAMING, projects: { value: [SOURCE], loading: false }, view: 'settings' });
  sync.managedIds.add(managed);
  sync.projectOf.set(managed, 'dreaming-key');
  await sync.resync(managed);
  await drain();
  assert.equal(calls('session/attach').filter(c => c.args.params.sessionId === managed).length, 0, 'resync abandoned, no subscription');
});

test('a stale catalog never clears a managed subscription that is newer than it', async () => {
  await resetStores();
  invocations.length = 0;
  const managed = 'dream-s13';
  wireDreamSession(managed, { kind: 'thisServer' });
  useSessions.setState({ dreamingProject: DREAMING, projects: { value: [SOURCE], loading: false } });
  await actions.viewDreamSession('src-p1', 'dreaming-key', managed);
  await drain();
  assert.equal(useSessions.getState().timelines[managed]?.attached, true);
  // A catalog whose emission predates our attach: it does not list the
  // dream session at all. The client-side sweep must not touch managed
  // sessions — the coordinator owns their subscription state.
  sync.onCatalogChanged({ projectKeys: ['src-p1'], sessions: [] });
  await drain();
  assert.equal(useSessions.getState().timelines[managed]?.attached, true, 'still attached while viewed');
  assert.equal(calls('session/detach').length, 0);
  // And navigating away afterwards still detaches — the coordinator's
  // belief was never corrupted by the stale listing.
  useSessions.setState({ view: 'settings' });
  await drain();
  assert.equal(calls('session/detach').filter(c => c.args.params.sessionId === managed).length, 1);
});

test('dream/changed only refreshes the status — no notification, no other traffic', async () => {
  await ensureChannel();
  await resetStores();
  invocations.length = 0;
  handlers.set('kernel_request', ({ method }: any) => {
    if (method === 'dream/status') return dreamStatus({ undigestedNotes: 0 });
    throw { code: -32603, message: `unexpected ${method}` };
  });
  pushMessage({ type: 'notification', method: 'dream/changed', params: { projectKey: 'src-p1' } });
  await drain();
  assert.equal(calls('dream/status').length, 0, 'never opened: no refresh');
  await dreaming.loadDreamStatus('src-p1');
  assert.equal(calls('dream/status').length, 1);
  invocations.length = 0;
  pushMessage({ type: 'notification', method: 'dream/changed', params: { projectKey: 'src-p1' } });
  await drain();
  assert.equal(calls('dream/status').length, 1, 'exactly one refresh pull');
  const others = invocations.filter(i => !(i.cmd === 'kernel_request' && i.args.method === 'dream/status'));
  assert.equal(others.length, 0, 'no other wire traffic, no notification invoke');
});

test('a stale dream/status reply never reverts a newer one', async () => {
  await resetStores();
  invocations.length = 0;
  const gate = hold('dream/status');
  handlers.set('kernel_request', ({ method }: any) => {
    if (method === 'dream/status') return dreamStatus();
    if (method === 'dream/configure') return { projectKey: 'src-p1' };
    throw { code: -32603, message: `unexpected ${method}` };
  });
  const first = dreaming.loadDreamStatus('src-p1');
  await drain(2);
  // Configure while the initial pull is in flight: its refresh is newer
  // and must win regardless of reply order. The first pull is stale by
  // sequence already, so its late answer must not even be written.
  const configured = dreaming.configureDream('src-p1', 'notes_and_branch', 'refs/heads/main');
  await drain(2);
  assert.equal(gate.pending(), 2, 'both the initial pull and the configure-refresh are in flight');
  // Inversion: the OLDER pull's answer (off) completes first, the
  // refresh's newer answer second. Gate order is request order — the
  // first release answers the initial pull.
  gate.release(dreamStatus());
  gate.release(dreamStatus({ strategy: 'notes_and_branch', branch: 'refs/heads/main', configured: true }));
  await configured;
  await first;
  await drain();
  assert.equal(
    useSessions.getState().dreamStatuses['src-p1']?.value?.strategy,
    'notes_and_branch',
    'the older off-reply lands last but never overwrites',
  );
});

test('quitting: a cold-started daemonManaged session is not busy and never closed', async () => {
  await resetStores();
  invocations.length = 0;
  const managed = 'dream-s15';
  useConnection.setState({ kernel: RUNNING as never, initialize: INIT as never, quit: { phase: 'idle' } });
  let quitInvoked = false;
  handlers.set('quit_confirmed', () => {
    quitInvoked = true;
    return null;
  });
  handlers.set('kernel_request', ({ method }: any) => {
    if (method === 'kernel/status') {
      return [
        { sessionId: managed, projectKey: 'dreaming-key', daemonManaged: true, turnRunning: true, activeWorkers: ['w1'], pendingQuestions: 1 },
      ];
    }
    throw { code: -32603, message: `unexpected ${method}` };
  });
  await effects.requestQuit();
  await drain();
  assert.equal(quitInvoked, true, 'nothing user-owned blocks quitting — quit proceeds');
  assert.equal(calls('session/close').length, 0, 'the dream session is never closed by 全部关闭/退出');
});

test('a failed detach keeps the belief unknown and the next external trigger compensates — no loop', async () => {
  await resetStores();
  invocations.length = 0;
  const managed = 'dream-s17';
  wireDreamSession(managed, { kind: 'thisServer' });
  useSessions.setState({ dreamingProject: DREAMING, projects: { value: [SOURCE], loading: false } });
  await actions.viewDreamSession('src-p1', 'dreaming-key', managed);
  await drain();
  assert.equal(useSessions.getState().timelines[managed]?.attached, true);
  // The first detach is rejected before the request could have been
  // written: the subscription state is UNKNOWN, not false — the local
  // timeline must not claim detachment that never happened, and no busy
  // loop may retry it on its own.
  let detachAttempts = 0;
  const inner = handlers.get('kernel_request')!;
  handlers.set('kernel_request', (args: any) => {
    if (args.method === 'session/detach') {
      detachAttempts += 1;
      if (detachAttempts === 1) return { __reject: { code: -32000, message: 'injected', data: { code: 'KERNEL_ERROR' } } };
    }
    return inner(args);
  });
  useSessions.setState({ view: 'settings' });
  await drain();
  assert.equal(detachAttempts, 1, 'exactly one failed attempt — no busy loop');
  assert.equal(useSessions.getState().timelines[managed]?.attached, true, 'local state stays honest: still subscribed');
  await drain();
  assert.equal(detachAttempts, 1, 'still no retry without an external trigger');
  // The next external trigger compensates: coming back re-subscribes
  // (the belief is unknown), and leaving again detaches for real — the
  // injection only hit the first attempt.
  useSessions.setState({ view: 'main' });
  await drain();
  useSessions.setState({ view: 'settings' });
  await drain();
  assert.equal(detachAttempts, 2, 'the compensation detach lands on the next trigger');
  assert.equal(useSessions.getState().timelines[managed]?.attached ?? false, false, 'now really detached');
});

test('close→rehost while viewing re-attaches: the catalog absence kills the dead subscription belief', async () => {
  await resetStores();
  invocations.length = 0;
  const managed = 'dream-s18';
  wireDreamSession(managed, { kind: 'thisServer' });
  useSessions.setState({ dreamingProject: DREAMING, projects: { value: [SOURCE], loading: false } });
  await actions.viewDreamSession('src-p1', 'dreaming-key', managed);
  await drain();
  assert.equal(useSessions.getState().timelines[managed]?.attached, true);
  const attachesBefore = calls('session/attach').filter(c => c.args.params.sessionId === managed).length;
  // The server closes the session (detach_all kills the forwarder), so
  // the close catalog does not list it — even coalesced away afterwards,
  // this notification alone proves the subscription dead. Then the
  // rehost catalog lists it again.
  sync.onCatalogChanged({ projectKeys: ['src-p1'], sessions: [] });
  await drain(3);
  sync.onCatalogChanged({
    projectKeys: ['src-p1'],
    sessions: [{ sessionId: managed, projectKey: 'dreaming-key', daemonManaged: true, running: true }],
  });
  await drain();
  const attaches = calls('session/attach').filter(c => c.args.params.sessionId === managed).length;
  assert.ok(attaches > attachesBefore, 're-attached after the real close→rehost while still viewing');
  assert.equal(useSessions.getState().timelines[managed]?.attached, true);
  assert.equal(calls('session/detach').length, 0, 'no detach — the user never left');
});

test('a late session/list after an in-page re-pick never drags the user into the old project\'s dream session', async () => {
  await resetStores();
  invocations.length = 0;
  const managed = 'dream-s19';
  wireDreamSession(managed, { kind: 'thisServer' });
  const OTHER = { key: 'src-p2', root: '/src/p2', displayName: 'P2', isGit: true, sessionCount: 1, lastUpdated: 'x' };
  useSessions.setState({
    dreamingProject: DREAMING,
    projects: { value: [SOURCE, OTHER], loading: false },
    view: 'dreaming',
    selection: { kind: 'none' },
    dreamTargetKey: 'src-p1',
  });
  const gate = hold('session/list');
  const opened = actions.viewDreamSession('src-p1', 'dreaming-key', managed);
  await drain(3);
  assert.equal(gate.pending(), 1, 'session/list in flight');
  // In-page re-pick while the list is on its way: view and selection
  // are unchanged, only the TARGET moved — the open must be abandoned.
  useSessions.setState({ dreamTargetKey: 'src-p2' });
  gate.release([]);
  await opened.catch(() => {});
  await drain();
  assert.deepEqual(useSessions.getState().selection, { kind: 'none' }, 'never selected the stale target\'s session');
  assert.equal(calls('session/attach').filter(c => c.args.params.sessionId === managed).length, 0);
});

test('the in-page pick dies with the visit: a later entry follows the selected session again', async () => {
  await resetStores();
  invocations.length = 0;
  const OTHER = { key: 'src-p2', root: '/src/p2', displayName: 'P2', isGit: true, sessionCount: 1, lastUpdated: 'x' };
  useSessions.setState({
    projects: { value: [SOURCE, OTHER], loading: false },
    view: 'dreaming',
    selection: { kind: 'none' },
  });
  useSessions.setState({ dreamTargetKey: 'src-p1' });
  assert.equal(useSessions.getState().dreamTargetKey, 'src-p1', 'the pick holds while the page is open');
  // Leaving for an explicitly opened ordinary session ends the visit's
  // pick: the next entry targets the session's project, not the stale one.
  useSessions.setState({ selection: { kind: 'session', projectKey: 'src-p2', sessionId: 'ord-1' }, view: 'main' });
  await drain(2);
  assert.equal(useSessions.getState().dreamTargetKey, undefined, 'the pick is cleared with the visit');
  const state = useSessions.getState();
  const target = dreaming.resolveDreamTarget({
    selection: { kind: 'session', projectKey: 'src-p2' },
    registeredKeys: ['src-p1', 'src-p2'],
    dreamingKey: state.dreamingProject?.key,
    dreamSourceKey: state.dreamSourceProjectKey,
    manualKey: state.dreamTargetKey,
  });
  assert.deepEqual(target, { kind: 'project', projectKey: 'src-p2' }, 're-entry follows the selected session');
});

test('ABA: leaving and re-entering the same project invalidates the older open intent', async () => {
  await resetStores();
  invocations.length = 0;
  const managed = 'dream-s20';
  wireDreamSession(managed, { kind: 'thisServer' });
  const OTHER = { key: 'src-p2', root: '/src/p2', displayName: 'P2', isGit: true, sessionCount: 1, lastUpdated: 'x' };
  useSessions.setState({
    dreamingProject: DREAMING,
    projects: { value: [SOURCE, OTHER], loading: false },
    view: 'dreaming',
    selection: { kind: 'none' },
    dreamTargetKey: 'src-p1',
  });
  const gate = hold('session/list');
  const opened = actions.viewDreamSession('src-p1', 'dreaming-key', managed);
  await drain(3);
  assert.equal(gate.pending(), 1, 'session/list in flight');
  // Leave for settings, come back, re-pick the SAME project: view,
  // selection and pick are all identical to the click moment — only the
  // navigation epoch can tell this round trip happened.
  useSessions.setState({ view: 'settings' });
  await drain(2);
  useSessions.setState({ view: 'dreaming' });
  await drain(2);
  useSessions.setState({ dreamTargetKey: 'src-p1' });
  gate.release([]);
  await opened.catch(() => {});
  await drain();
  assert.deepEqual(useSessions.getState().selection, { kind: 'none' }, 'the stale intent must not steal the fresh page back');
  assert.equal(calls('session/attach').filter(c => c.args.params.sessionId === managed).length, 0);
});

test('a newer open supersedes the older in-flight one of the same kind', async () => {
  await resetStores();
  invocations.length = 0;
  const managed = 'dream-s21';
  wireDreamSession(managed, { kind: 'thisServer' });
  useSessions.setState({
    dreamingProject: DREAMING,
    projects: { value: [SOURCE], loading: false },
    view: 'dreaming',
    selection: { kind: 'none' },
    dreamTargetKey: 'src-p1',
  });
  const gate = hold('session/list');
  const first = actions.viewDreamSession('src-p1', 'dreaming-key', managed);
  await drain(3);
  const second = actions.viewDreamSession('src-p1', 'dreaming-key', managed);
  await drain(3);
  assert.equal(gate.pending(), 2, 'both lists in flight');
  gate.release([summaryOf(managed, { kind: 'thisServer' })]);
  await first.catch(() => {});
  gate.release([summaryOf(managed, { kind: 'thisServer' })]);
  await second.catch(() => {});
  await drain();
  // Exactly one selection wins — the newer intent; the older one's late
  // reply is dead even though its parameters are identical.
  assert.deepEqual(useSessions.getState().selection, { kind: 'session', projectKey: 'dreaming-key', sessionId: managed });
  assert.equal(useSessions.getState().timelines[managed]?.attached, true);
});

test('a cancelled open leaves no foreign dreamSourceProjectKey behind', async () => {
  await resetStores();
  invocations.length = 0;
  const managed = 'dream-s22';
  wireDreamSession(managed, { kind: 'thisServer' });
  const OTHER = { key: 'src-p2', root: '/src/p2', displayName: 'P2', isGit: true, sessionCount: 1, lastUpdated: 'x' };
  useSessions.setState({
    dreamingProject: DREAMING,
    projects: { value: [SOURCE, OTHER], loading: false },
    view: 'dreaming',
    selection: { kind: 'none' },
    dreamTargetKey: 'src-p1',
  });
  // First a REAL open of src-p1's dream session: the source is recorded
  // with the selection.
  await actions.viewDreamSession('src-p1', 'dreaming-key', managed);
  await drain();
  assert.equal(useSessions.getState().dreamSourceProjectKey, 'src-p1');
  assert.deepEqual(useSessions.getState().selection, { kind: 'session', projectKey: 'dreaming-key', sessionId: managed });
  // Now a CANCELLED open of src-p2's: the user re-picks and clicks,
  // but navigates back before the list lands.
  useSessions.setState({ view: 'dreaming', dreamTargetKey: 'src-p2' });
  await drain(2);
  const gate = hold('session/list');
  const cancelled = actions.viewDreamSession('src-p2', 'dreaming-key', managed);
  await drain(3);
  // Nothing about the source may change while the intent is in flight —
  // up-front writes are exactly what poisoned ⌘N and the page return.
  assert.equal(useSessions.getState().dreamSourceProjectKey, 'src-p1', 'unchanged — nothing new written yet');
  useSessions.setState({ view: 'main' });
  gate.release([]);
  await cancelled.catch(() => {});
  await drain();
  assert.equal(useSessions.getState().dreamSourceProjectKey, 'src-p1', 'a cancelled open changes nothing');
  assert.deepEqual(useSessions.getState().selection, { kind: 'session', projectKey: 'dreaming-key', sessionId: managed }, 'the user is still on the first dream session');
});

test('a stale attach reply of the dead host is discarded — never written into belief or timeline', async () => {
  await ensureChannel();
  await resetStores();
  invocations.length = 0;
  const managed = 'dream-s23';
  wireDreamSession(managed, { kind: 'thisServer' });
  useSessions.setState({ dreamingProject: DREAMING, projects: { value: [SOURCE], loading: false } });
  const gate = hold('session/attach');
  const opened = actions.viewDreamSession('src-p1', 'dreaming-key', managed);
  await drain(4);
  assert.equal(gate.pending(), 1, 'the first attach is in flight');
  // The host dies while the attach reply is on its way: the close
  // catalog does not list the session, the rehost catalog does. Only
  // then the old reply is released — it must be discarded, and the
  // subscription re-established against the NEW host.
  sync.onCatalogChanged({ projectKeys: ['src-p1'], sessions: [] });
  await drain(3);
  sync.onCatalogChanged({
    projectKeys: ['src-p1'],
    sessions: [{ sessionId: managed, projectKey: 'dreaming-key', daemonManaged: true, running: true }],
  });
  await drain(3);
  gate.release(snapshotOf('dreaming-key', managed));
  await drain(4);
  // The re-attach of the fresh host is released too: the gate list
  // holds one entry per in-flight request, in wire order.
  gate.release(snapshotOf('dreaming-key', managed, { epoch: 'e2' }));
  await opened.catch(() => {});
  await drain();
  const attaches = calls('session/attach').filter(c => c.args.params.sessionId === managed).length;
  assert.ok(attaches >= 2, 'a fresh attach against the new host followed the discarded one');
  assert.equal(useSessions.getState().timelines[managed]?.attached, true, 'subscribed against the live host in the end');
  assert.equal(useSessions.getState().timelines[managed]?.epoch, 'e2', 'the visible timeline is the fresh snapshot, not the dead host\'s');
});

test('re-opening the same session while its attach reply is in flight: one attach, converges, leaving detaches', async () => {
  await resetStores();
  invocations.length = 0;
  const managed = 'dream-s24';
  wireDreamSession(managed, { kind: 'thisServer' });
  useSessions.setState({ dreamingProject: DREAMING, projects: { value: [SOURCE], loading: false } });
  // The full audit sequence: open, leave, come back — that attach is
  // held — and re-open the SAME session before the reply lands.
  await actions.viewDreamSession('src-p1', 'dreaming-key', managed);
  await drain();
  useSessions.setState({ view: 'settings' });
  await drain();
  assert.equal(useSessions.getState().timelines[managed]?.attached ?? false, false, 'detached in settings');
  const attachesBefore = calls('session/attach').filter(c => c.args.params.sessionId === managed).length;
  const gate = hold('session/attach');
  useSessions.setState({ view: 'main' });
  await drain(4);
  assert.ok(gate.pending() >= 1, 'the return attach is in flight');
  // The re-open while the reply is still out: it must neither invalidate
  // the in-flight work item nor start a competing one. Like the real UI
  // click it is not awaited up front — it legitimately waits out the
  // in-flight chain, which the release below unblocks.
  const reopened = actions.viewDreamSession('src-p1', 'dreaming-key', managed);
  await drain(2);
  gate.release(snapshotOf('dreaming-key', managed));
  await reopened.catch(() => {});
  await drain();
  const attaches = calls('session/attach').filter(c => c.args.params.sessionId === managed).length;
  assert.equal(attaches - attachesBefore, 1, 'exactly one attach — no loop, no duplicate');
  await drain();
  assert.equal(calls('session/attach').filter(c => c.args.params.sessionId === managed).length - attachesBefore, 1, 'still one after settling');
  assert.equal(useSessions.getState().timelines[managed]?.attached, true, 'subscribed and usable');
  assert.equal(useSessions.getState().timelines[managed]?.activeTurn, null);
  // Leaving afterwards detaches for real — no residual subscription.
  useSessions.setState({ view: 'settings' });
  await drain();
  assert.equal(calls('session/detach').filter(c => c.args.params.sessionId === managed).length, 2);
  assert.equal(useSessions.getState().timelines[managed]?.attached ?? false, false);
});

test('latest-started-wins: a directory pick kills an in-flight dream open at once, in both reply orders', async () => {
  for (const order of ['older-reply-first', 'newer-reply-first'] as const) {
    await resetStores();
    invocations.length = 0;
    const managed = 'dream-s25';
    wireDreamSession(managed, { kind: 'thisServer' });
    useSessions.setState({
      dreamingProject: DREAMING,
      projects: { value: [SOURCE], loading: false },
      view: 'dreaming',
      selection: { kind: 'none' },
      dreamTargetKey: 'src-p1',
    });
    const listGate = hold('session/list');
    const opened = actions.viewDreamSession('src-p1', 'dreaming-key', managed);
    await drain(3);
    assert.equal(listGate.pending(), 1, 'dream session list in flight');
    // The user then picks a directory: the dialog resolves at once, the
    // config is held. Both operations are in flight — the directory
    // pick STARTED later, so the open's reply is dead on arrival.
    const inner = handlers.get('kernel_request')!;
    handlers.set('kernel_request', (args: any) => {
      if (args.method === 'kernel/config' && args.params.cwd === '/picked/dir') {
        return kernelConfig('/picked/dir', 'draft-key');
      }
      return inner(args);
    });
    handlers.set('plugin:dialog|open', () => '/picked/dir');
    const configGate = hold('kernel/config');
    const picking = actions.pickProject();
    await drain(3);
    assert.equal(configGate.pending(), 1, 'directory config in flight');
    if (order === 'older-reply-first') {
      // The killer interleaving: the OLDER reply lands while the newer
      // navigation is STILL HELD. Nothing about the dream session may
      // happen — no selection, no attach, no open.
      listGate.release([]);
      await opened.catch(() => {});
      await drain();
      assert.deepEqual(useSessions.getState().selection, { kind: 'none' }, 'the stale open must not select while the newer navigation is pending');
      assert.equal(useSessions.getState().view, 'dreaming', 'the page is not yanked away');
      assert.equal(calls('session/attach').filter(c => c.args.params.sessionId === managed).length, 0, 'no subscription of the dead intent');
      assert.equal(calls('session/open').length, 0, 'no hosting of the dead intent either');
      configGate.release(kernelConfig('/picked/dir', 'draft-key'));
    } else {
      configGate.release(kernelConfig('/picked/dir', 'draft-key'));
      await picking;
      listGate.release([]);
      await opened.catch(() => {});
    }
    await picking;
    await drain();
    assert.deepEqual(
      useSessions.getState().selection,
      { kind: 'new', projectKey: 'draft-key', root: '/picked/dir' },
      'the confirmed directory draft wins in both reply orders',
    );
    assert.equal(useSessions.getState().view, 'main');
    assert.equal(calls('session/attach').filter(c => c.args.params.sessionId === managed).length, 0, 'the superseded session is never subscribed');
  }
});

test('cancelling the newer dialog does not resurrect the older open', async () => {
  await resetStores();
  invocations.length = 0;
  const managed = 'dream-s26';
  wireDreamSession(managed, { kind: 'thisServer' });
  useSessions.setState({
    dreamingProject: DREAMING,
    projects: { value: [SOURCE], loading: false },
    view: 'dreaming',
    selection: { kind: 'none' },
    dreamTargetKey: 'src-p1',
  });
  const listGate = hold('session/list');
  const opened = actions.viewDreamSession('src-p1', 'dreaming-key', managed);
  await drain(3);
  // The user opens the directory picker and cancels it: the intent was
  // consumed at beginIntent — cancel or not, the older open stays dead.
  handlers.set('plugin:dialog|open', () => null);
  const picking = actions.pickProject();
  await picking;
  listGate.release([]);
  await opened.catch(() => {});
  await drain();
  assert.deepEqual(useSessions.getState().selection, { kind: 'none' }, 'a cancelled dialog must not revive the stale open');
  assert.equal(calls('session/attach').filter(c => c.args.params.sessionId === managed).length, 0);
});

test('the reverse click order is symmetric: a newer open kills an older directory pick at once', async () => {
  await resetStores();
  invocations.length = 0;
  const managed = 'dream-s27';
  wireDreamSession(managed, { kind: 'thisServer' });
  useSessions.setState({
    dreamingProject: DREAMING,
    projects: { value: [SOURCE], loading: false },
    view: 'dreaming',
    selection: { kind: 'none' },
    dreamTargetKey: 'src-p1',
  });
  // Directory first, then the dream open: the config reply may land
  // first, but it must not select the draft while the open is pending.
  const inner = handlers.get('kernel_request')!;
  handlers.set('kernel_request', (args: any) => {
    if (args.method === 'kernel/config' && args.params.cwd === '/picked/dir') {
      return kernelConfig('/picked/dir', 'draft-key');
    }
    return inner(args);
  });
  handlers.set('plugin:dialog|open', () => '/picked/dir');
  const configGate = hold('kernel/config');
  const picking = actions.pickProject();
  await drain(3);
  assert.equal(configGate.pending(), 1, 'directory config still in flight when the open starts');
  const listGate = hold('session/list');
  const opened = actions.viewDreamSession('src-p1', 'dreaming-key', managed);
  await drain(3);
  // The OLDER config reply lands first — while the newer open is held.
  configGate.release(kernelConfig('/picked/dir', 'draft-key'));
  await picking;
  await drain();
  assert.deepEqual(useSessions.getState().selection, { kind: 'none' }, 'the older config must not select its draft once the open started');
  assert.equal(useSessions.getState().view, 'dreaming');
  // The newer open then completes normally.
  listGate.release([summaryOf(managed, { kind: 'thisServer' })]);
  await opened.catch(() => {});
  await drain();
  assert.deepEqual(useSessions.getState().selection, { kind: 'session', projectKey: 'dreaming-key', sessionId: managed }, 'the newer open wins');
  assert.equal(useSessions.getState().timelines[managed]?.attached, true);
});

test('⌘N while viewing the dream session drafts the source project, never the hidden workspace', async () => {
  await resetStores();
  invocations.length = 0;
  const managed = 'dream-s16';
  wireDreamSession(managed, { kind: 'thisServer' });
  useSessions.setState({ dreamingProject: DREAMING, projects: { value: [SOURCE], loading: false } });
  await actions.viewDreamSession('src-p1', 'dreaming-key', managed);
  await drain();
  effects.newSession();
  const selection = useSessions.getState().selection;
  assert.deepEqual(selection, { kind: 'new', projectKey: 'src-p1', root: '/src/p1' }, 'draft targets the source project');
});

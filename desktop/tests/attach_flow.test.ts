// Attach-flow orchestration (M4 §5.3): the four sequences the kernel
// split must preserve —
//   1. events held for the attach reply window replay through `release`;
//   2. `resync` re-attaches and re-reads the newest history;
//   3. after a reconnect the coordinator reconciles a managed session
//      back into exactly one subscription;
//   4. without `configureManaged` the coordinator's `onAttached` hook
//      throws `managed coordinator not configured` — no fallback.
// Case 4 needs a module graph in which sync.ts NEVER ran (importing it
// is what configures the coordinator), so it re-executes this very
// bundle in a child process with ATTACH_FLOW_PROBE=unconfigured; the
// child imports only kernel/managed.ts plus its leaves.
//
// Synchronization: every wait is an explicit promise — the attach
// completion (`await attach`), the wire entry of a gated request, or
// the completion of the coordinator chain (`await attach` waits it
// out). No fixed-duration waiting, no setTimeout anywhere in this file.
// Run: node scripts/test-delegation.mjs tests/attach_flow.test.ts
import test from 'node:test';
import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';

type Handler = (args: any) => any;
const handlers = new Map<string, Handler>();
const invocations: { cmd: string; args: any }[] = [];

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
    transformCallback: () => 0,
    unregisterCallback: () => {},
  },
};
// Node has no localStorage; the legacy notification-pref migration reads
// it on the first connection (same shim as event_acceptance.test.ts).
const store = new Map<string, string>();
(globalThis as any).localStorage = {
  getItem: (key: string) => store.get(key) ?? null,
  setItem: (key: string, value: string) => void store.set(key, value),
  removeItem: (key: string) => void store.delete(key),
};

function snapshotOf(sessionId: string, seq: number, epoch = 'epoch-1') {
  return {
    session: { id: sessionId, title: 'demo', status: 'active', projectKey: 'k-1' },
    host: { pid: 1, runId: 'r-1', traceFile: '/tmp/t' },
    status: { state: 'running' },
    model: { providerId: 'p', modelId: 'm' },
    workingState: { revision: 0, todos: [] },
    workers: [],
    epoch,
    seq,
  };
}

// ---------------------------------------------------------------------------
// Child-process probe (case 4): sync.ts is never imported here, so the
// coordinator keeps its unconfigured default hooks.
// ---------------------------------------------------------------------------
if (process.env.ATTACH_FLOW_PROBE === 'unconfigured') {
  const managed = await import('../src/kernel/managed.ts');
  const attachModule = await import('../src/kernel/attach.ts');
  // The bare-attach prerequisites are satisfied honestly — the probe is
  // about the MANAGED hook, not about attach's own flush/release: those
  // are configured so the attach can complete at all.
  attachModule.configureAttach({ release: () => {}, flushPending: () => {} });
  handlers.set('kernel_request', ({ method }: any) => {
    if (method === 'session/attach') return snapshotOf('s-probe', 5);
    throw { code: -32603, message: `unexpected ${method}` };
  });
  let observed: string | null = null;
  try {
    await managed.attach('s-probe');
  } catch (error) {
    observed = error instanceof Error ? error.message : String(error);
  }
  if (observed === 'managed coordinator not configured') {
    console.log('PROBE-OK');
    process.exit(0);
  }
  console.error(`PROBE-FAIL: expected the unconfigured throw, got: ${observed ?? 'no error at all'}`);
  process.exit(1);
}

// ---------------------------------------------------------------------------
// Parent process: the production orchestration (sync.ts imported, hooks
// configured by its module initialization — exactly like the app).
// ---------------------------------------------------------------------------
const sync = await import('../src/kernel/sync.ts');
const { useSessions } = await import('../src/store/sessions.ts');
const { useConnection } = await import('../src/store/connections.ts');

const RUNNING = { state: 'running', pid: 1, program: 'x', logPath: '' };
const INIT = { protocolVersion: 8, kernelVersion: 'x', auth: { scope: { kind: 'local' } } };

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

function resetStores() {
  handlers.clear();
  invocations.length = 0;
  handlers.set('kernel_request', ({ method }: any) => {
    throw { code: -32603, message: `unexpected ${method}` };
  });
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
  });
  useConnection.setState({
    kernel: RUNNING as never,
    initialize: INIT as never,
    subscribeError: null,
    errors: [],
    quit: { phase: 'idle' },
    closing: {},
    focused: true,
  });
}

const calls = (method: string) => invocations.filter(i => i.cmd === 'kernel_request' && i.args.method === method);

test('events held for the reply window replay through release on attach', async () => {
  resetStores();
  const id = 's-held';
  handlers.set('kernel_request', ({ method }: any) => {
    if (method === 'session/attach') {
      // Two durable events arrive while the snapshot is on the wire:
      // routing holds them because the session is still attaching.
      sync.onMessage({
        type: 'notification',
        method: 'session/event',
        params: {
          sessionId: id,
          epoch: 'epoch-1',
          seq: 6,
          kind: 'turn/started',
          payload: { turnId: 't-held', text: 'held input', startedAtMs: 1, origin: 'user_input' },
        },
      });
      sync.onMessage({
        type: 'notification',
        method: 'session/event',
        params: { sessionId: id, epoch: 'epoch-1', seq: 7, kind: 'host/notice', payload: { text: 'held notice' } },
      });
      return snapshotOf(id, 5);
    }
    if (method === 'session/history') return { rows: [], firstMessageId: undefined, hasMoreBefore: false, legacyFormat: false };
    throw { code: -32603, message: `unexpected ${method}` };
  });
  await sync.attach(id);
  // `attach` completing means the release path ran to completion inside
  // it: both held events were dispatched in order — a dropped or
  // reordered first event would gap the second and force a resync.
  const state = useSessions.getState().timelines[id];
  assert.equal(state?.activeTurn?.turnId, 't-held', 'the held turn/started replayed after the snapshot');
  assert.equal(state?.seq, 7, 'both held events applied in order');
  assert.equal(state?.needsResync ?? false, false, 'no gap — the replay was complete and ordered');
  assert.equal(calls('session/history').length, 0, 'nothing reloaded: a turn/started has no history effect');
});

test('resync re-attaches and re-reads the newest history', async () => {
  resetStores();
  const id = 's-resync';
  handlers.set('kernel_request', ({ method }: any) => {
    if (method === 'session/attach') return snapshotOf(id, 5);
    if (method === 'session/history') return { rows: [], firstMessageId: undefined, hasMoreBefore: false, legacyFormat: false };
    throw { code: -32603, message: `unexpected ${method}` };
  });
  await sync.attach(id);
  assert.equal(calls('session/attach').length, 1, 'fixture sane: one initial attach');
  assert.equal(calls('session/history').length, 0);
  // A seq gap / epoch change / session/lagged all funnel into resync:
  // attach again, then read the visible history again. Awaiting the
  // exported promise is the explicit completion signal.
  await sync.resync(id);
  assert.equal(calls('session/attach').length, 2, 'the resync re-attached exactly once');
  assert.equal(calls('session/history').length, 1, 'the newest page was re-read');
  const wireOrder = invocations
    .filter(i => i.cmd === 'kernel_request' && ['session/attach', 'session/history'].includes(i.args.method))
    .map(i => i.args.method);
  assert.deepEqual(wireOrder, ['session/attach', 'session/attach', 'session/history'], 'the history read follows the re-attach');
});

test('a reconnect reconciles the managed session back into one subscription', async () => {
  resetStores();
  const id = 's-reconnect';
  const attachEntered = deferred<void>();
  let attachCount = 0;
  handlers.set('kernel_request', ({ method }: any) => {
    if (method === 'session/attach') {
      attachCount += 1;
      if (attachCount === 2) attachEntered.resolve();
      return snapshotOf(id, 5);
    }
    if (method === 'session/detach') return { sessionId: id };
    if (method === 'session/history') return { rows: [], firstMessageId: undefined, hasMoreBefore: false, legacyFormat: false };
    if (method === 'project/list') return [{ key: 'k-1', root: '/p', displayName: 'P', isGit: false, sessionCount: 1, lastUpdated: 'x' }];
    if (method === 'session/list') return [];
    if (method === 'kernel/status') {
      return [{ sessionId: id, projectKey: 'k-1', daemonManaged: true, turnRunning: false, activeWorkers: [], pendingQuestions: 0 }];
    }
    throw { code: -32603, message: `unexpected ${method}` };
  });
  // The managed session is being viewed: the coordinator subscribes.
  sync.managedIds.add(id);
  useSessions.setState({ view: 'main', selection: { kind: 'session', projectKey: 'k-1', sessionId: id } });
  await sync.attach(id);
  assert.equal(attachCount, 1, 'fixture sane: subscribed once');
  assert.equal(useSessions.getState().timelines[id]?.attached, true);
  // The kernel dies: EOF detaches every subscription server-side, the
  // belief becomes known-false and the generations bump.
  sync.onMessage({ type: 'kernel/exited', code: 1, signal: null, stderrTail: '' } as any);
  assert.equal(useSessions.getState().timelines[id]?.attached ?? false, false, 'the teardown detaches locally');
  // The reconnect push: kernel/status with a completed handshake. The
  // restore re-evaluates the managed session through the SAME
  // coordinator — the wire entry of its second attach is the explicit
  // signal that the reconcile round reached the subscribe flow.
  sync.onMessage({ type: 'kernel/status', status: { kernel: RUNNING, initialize: INIT } } as any);
  await attachEntered.promise;
  // Waiting out the coordinator chain covers the remainder of that
  // round: whatever the reconcile queued has run when this returns.
  await sync.attach(id);
  assert.equal(useSessions.getState().timelines[id]?.attached, true, 'subscribed again after the reconnect');
  assert.equal(attachCount, 2, 'exactly one re-attach — the coordinator coalesces the restore triggers');
  assert.equal(calls('session/detach').length, 0, 'no probe detach: EOF made the belief known-false, not unknown');
});

test('without configureManaged the onAttached hook throws instead of falling back', () => {
  // Isolation requires a module graph sync.ts never initialized: this
  // very bundle re-executes in a child process (see the probe branch at
  // the top of this file). The child prints PROBE-OK and exits 0 only
  // when the exact error surfaced.
  const probe = spawnSync(process.execPath, [fileURLToPath(import.meta.url)], {
    env: { ...process.env, ATTACH_FLOW_PROBE: 'unconfigured' },
    encoding: 'utf8',
  });
  assert.equal(probe.status, 0, `probe failed:\nstdout: ${probe.stdout}\nstderr: ${probe.stderr}`);
  assert.match(probe.stdout, /PROBE-OK/);
});

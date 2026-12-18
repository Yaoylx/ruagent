// Event acceptance (M2 D2/D4 + close-event regression): side effects
// follow only ACCEPTED events — a duplicate `turn/undone` the snapshot
// already contains must never fire `session/history`; a snapshot
// replaces the authoritative worker fields wholesale; a host-close
// event drives the managed rehost ONLY when the reducer accepted it,
// and a replayed close of a dead epoch held for the re-attach window
// must never read as a rollover of the new epoch.
//
// Synchronization: every wait is an explicit promise — the attach
// completion (`await attach`), the wire entry of a gated request, the
// scripted reply's deferred, or the completion of the coordinator
// chain (`await attach` waits it out). No fixed-duration waiting, no
// setTimeout anywhere in this file.
// Run: node scripts/test-delegation.mjs tests/event_acceptance.test.ts
import test from 'node:test';
import assert from 'node:assert/strict';

type Handler = (args: any) => any;
const handlers = new Map<string, Handler>();
export const invocations: { cmd: string; args: any }[] = [];
const channels: { onmessage: (message: any) => void }[] = [];
const channelIndex = new WeakMap<object, number>();
function pushMessage(message: any, channel?: { onmessage: (m: any) => void }) {
  const target = channel ?? channels.at(-1)!;
  const index = channelIndex.get(target) ?? 0;
  channelIndex.set(target, index + 1);
  target.onmessage({ index, message });
}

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
// Node has no localStorage; the legacy notification-pref migration reads
// it on the first v7 connection (same shim as notify_tap.test.ts).
const store = new Map<string, string>();
(globalThis as any).localStorage = {
  getItem: (key: string) => store.get(key) ?? null,
  setItem: (key: string, value: string) => void store.set(key, value),
  removeItem: (key: string) => void store.delete(key),
};

const sync = await import('../src/kernel/sync.ts');
const { useSessions } = await import('../src/store/sessions.ts');
const { useConnection } = await import('../src/store/connections.ts');

const RUNNING = { state: 'running', pid: 1, program: 'x', logPath: '' };
const INIT = { protocolVersion: 7, kernelVersion: 'x', auth: { scope: { kind: 'local' } } };

function deferred<T>() {
  let resolve!: (value: T) => void;
  let reject!: (error: unknown) => void;
  const promise = new Promise<T>((res, rej) => {
    resolve = res;
    reject = rej;
  });
  return { promise, resolve, reject };
}

/// Per-test isolation: the coordinator's module state and both stores
/// reset synchronously; every scenario uses its own session id, so no
/// leftover chain slot of a previous scenario can interleave — and the
/// scenarios themselves await the chain explicitly, so nothing is in
/// flight by the time they end.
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

function snapshot(seq: number, epoch = 'epoch-1') {
  return {
    session: { id: 's-1', title: 'demo', status: 'active', projectKey: 'k-1' },
    host: { pid: 1, runId: 'r-1', traceFile: '/tmp/t' },
    status: { state: 'running' },
    model: { providerId: 'p', modelId: 'm' },
    workingState: { revision: 0, todos: [] },
    workers: [],
    epoch,
    seq,
  };
}

function closeEvent(sessionId: string, epoch: string, seq: number) {
  return {
    type: 'notification',
    method: 'session/event',
    params: {
      sessionId,
      epoch,
      seq,
      kind: 'host/status',
      payload: { status: { state: 'closed' } },
    },
  } as any;
}

/// The standard wire of one managed session: attach answers from the
/// scripted sequence, session/list always empty. `attachReplies` are
/// consumed in order; once exhausted the LAST reply repeats (a gate
/// promise already resolved simply resolves again).
function wireManaged(sessionId: string, attachReplies: (object | Promise<any>)[]) {
  let count = 0;
  handlers.set('kernel_request', ({ method }: any) => {
    if (method === 'session/attach') {
      const reply = attachReplies[Math.min(count, attachReplies.length - 1)];
      count += 1;
      return reply;
    }
    if (method === 'session/list') return [];
    if (method === 'session/detach') return { sessionId };
    if (method === 'session/history') return { rows: [], firstMessageId: undefined, hasMoreBefore: false, legacyFormat: false };
    throw { code: -32603, message: `unexpected ${method}` };
  });
}

/// Puts the store into the viewing state the coordinator requires and
/// registers the session as daemon-managed.
function viewManaged(sessionId: string) {
  sync.managedIds.add(sessionId);
  useSessions.setState({
    view: 'main',
    selection: { kind: 'session', projectKey: 'k-1', sessionId },
  });
}

test('reduceEvents reports only accepted events and a gap resyncs', async () => {
  resetStores();
  const { emptyTimeline, reduce, reduceEvents } = await import('../src/store/timeline/index.ts');
  const now = Date.now();
  const attached = reduce(emptyTimeline('s-1'), { type: 'attached', snapshot: snapshot(5) as any, now });
  assert.equal(attached.seq, 5);
  const events = [
    { sessionId: 's-1', epoch: 'epoch-1', seq: 4, kind: 'turn/undone', payload: { turnId: 't-1', text: 'old input' } },
    {
      sessionId: 's-1',
      epoch: 'epoch-1',
      seq: 6,
      kind: 'worker/finished',
      payload: {
        taskId: 'alpha',
        result: { taskId: 'alpha', status: 'completed', summary: 'done', sessionId: 'w-1', remainingIssues: [] },
      },
    },
    { sessionId: 's-1', epoch: 'epoch-1', seq: 8, kind: 'host/notice', payload: { text: 'gap' } },
    { sessionId: 's-1', epoch: 'epoch-1', seq: 9, kind: 'host/notice', payload: { text: 'after gap' } },
  ] as any;
  const { state, accepted } = reduceEvents(attached, events, now);
  assert.deepEqual(
    accepted.map((event: any) => event.seq),
    [6],
    'only the gapless new event is accepted — the duplicate, the gap and what follows it are not',
  );
  assert.equal(state.needsResync, true, 'the gap proves events were lost');
  assert.equal(state.seq, 6, 'the accepted event advanced the seq');
});

test('a snapshot replaces the authoritative worker fields wholesale', async () => {
  resetStores();
  const { emptyTimeline, reduce } = await import('../src/store/timeline/index.ts');
  const { activeWorkers } = await import('../src/store/timeline/workers.ts');
  const now = 1000;
  // First snapshot: the worker HAS an address and two open questions.
  const first = snapshot(5) as any;
  first.workers = [{
    taskId: 'alpha',
    state: 'waiting for your input',
    activity: [],
    address: { taskId: 'alpha', generation: '00000000-0000-0000-0000-000000000001' },
    pendingQuestions: [
      { requestId: 'q-open', method: 'session/request_permission', title: 'allow?', details: {} },
      { requestId: 'q-resolved', method: 'session/request_permission', title: 'old?', details: {} },
    ],
  }];
  const before = reduce(emptyTimeline('s-1'), { type: 'attached', snapshot: first, now });
  // Seed an event-accumulated field the snapshot must keep.
  const accumulated = reduce(before, {
    type: 'event',
    now,
    event: {
      sessionId: 's-1', epoch: 'epoch-1', seq: 6, kind: 'worker/controlResult',
      payload: { taskId: 'alpha', text: 'cancel sent' },
    } as any,
  });
  assert.equal(accumulated.workers[0]?.controlResults.length, 1, 'fixture sane');
  // Second snapshot of the SAME task: no address (the old generation is
  // dead) and only q-open still waiting — q-resolved is gone.
  const second = snapshot(7) as any;
  second.workers = [{
    taskId: 'alpha',
    state: 'working',
    activity: [],
    pendingQuestions: [
      { requestId: 'q-open', method: 'session/request_permission', title: 'allow?', details: {} },
    ],
  }];
  const after = reduce(accumulated, { type: 'attached', snapshot: second, now: 2000 });
  const worker = after.workers[0];
  assert.ok(worker, 'the worker survives the snapshot');
  assert.equal(
    worker.address, undefined,
    'a snapshot without an address must not resurrect the old generation',
  );
  assert.deepEqual(
    activeWorkers(after).map(w => w.taskId),
    [],
    'without an address the worker accepts no controls',
  );
  assert.equal(
    after.questionSince['alpha q-resolved'], undefined,
    'a question the snapshot no longer waits for is gone',
  );
  assert.equal(
    after.questionSince['alpha q-open'], now,
    'a still-open question keeps its original timestamp',
  );
  assert.deepEqual(
    worker.controlResults,
    ['cancel sent'],
    'event-accumulated fields survive the snapshot',
  );
});

test('a duplicate turn/undone the snapshot already contains fires no history reload', async () => {
  resetStores();
  const { attach, onMessage } = sync;
  // The completion signal of the FIRST session/history the effects ever
  // fire: the handler resolving this deferred is the explicit proof the
  // request went out — no settling window, no polling.
  const historyRequested = deferred<void>();
  // The event lands while the attach is on the wire: routing holds it,
  // and the release path applies it against the snapshot's seq — the
  // reducer drops it as a duplicate, so NO effect may follow it.
  handlers.set('kernel_request', ({ method }: any) => {
    if (method === 'session/attach') {
      onMessage({
        type: 'notification',
        method: 'session/event',
        params: {
          sessionId: 's-1',
          epoch: 'epoch-1',
          seq: 4,
          kind: 'turn/undone',
          payload: { turnId: 't-1', text: 'old input' },
        },
      });
      return snapshot(5);
    }
    if (method === 'session/history') {
      historyRequested.resolve();
      return { rows: [], firstMessageId: undefined, hasMoreBefore: false, legacyFormat: false };
    }
    throw { code: -32603, message: `unexpected ${method}` };
  });
  await attach('s-1');
  // `attach` completing means the release path — including any effect a
  // wrongly-accepted duplicate would have fired synchronously within it
  // — has fully run: zero history reads is an exact fact at this point.
  const historyReads = () => invocations.filter(i => i.cmd === 'kernel_request' && i.args.method === 'session/history');
  assert.equal(
    historyReads().length,
    0,
    `an event the snapshot already contains is not accepted: no effects, got ${historyReads().length} session/history`,
  );
  // Control: a genuinely new undo IS accepted — exactly one history
  // read follows it, and the request's own wire entry is the signal.
  onMessage({
    type: 'notification',
    method: 'session/event',
    params: {
      sessionId: 's-1',
      epoch: 'epoch-1',
      seq: 6,
      kind: 'turn/undone',
      payload: { turnId: 't-2', text: 'new input' },
    },
  });
  await historyRequested.promise;
  assert.equal(
    historyReads().length,
    1,
    'the accepted undo fires exactly one history read — and the duplicate before it fired none',
  );
});

test('an obsolete close event never re-attaches a live managed session', async () => {
  resetStores();
  const id = 's-close-a';
  const snap = { ...snapshot(5, 'e1'), session: { ...snapshot(5, 'e1').session, id } };
  wireManaged(id, [snap]);
  viewManaged(id);
  await sync.attach(id);
  assert.equal(calls('session/attach').length, 1, 'the initial subscribe flow attached once');
  assert.equal(useSessions.getState().timelines[id]?.seq, 5, 'fixture sane: installed at e1:5');
  // A close event the snapshot already contains (seq 4 <= 5): the
  // reducer drops it, so NOTHING may follow — above all not the
  // generation bump that would waste the live subscription.
  sync.onMessage(closeEvent(id, 'e1', 4));
  // Waiting out the coordinator chain covers any reconcile the event
  // could possibly have queued: whatever would run has run when this
  // returns.
  await sync.attach(id);
  assert.equal(
    calls('session/attach').length,
    1,
    `obsolete seq=4 close must not re-attach a live seq=5 session, got ${calls('session/attach').length}`,
  );
  assert.equal(useSessions.getState().timelines[id]?.epoch, 'e1');
});

test('a replayed close held for the re-attach window is not a rollover of the new epoch', async () => {
  resetStores();
  const id = 's-close-b';
  const firstSnapshot = { ...snapshot(5, 'e1'), session: { ...snapshot(5, 'e1').session, id } };
  const rehostSnapshot = { ...snapshot(1, 'e2'), session: { ...snapshot(1, 'e2').session, id } };
  // The re-attach's reply is gated: the test holds it while it replays
  // the close into the in-flight window. `entered` is the explicit
  // signal that the re-attach request reached the wire.
  const entered = deferred<void>();
  const gate = deferred<any>();
  let attachCount = 0;
  handlers.set('kernel_request', ({ method }: any) => {
    if (method === 'session/attach') {
      attachCount += 1;
      if (attachCount === 1) return firstSnapshot;
      if (attachCount === 2) {
        entered.resolve();
        return gate.promise;
      }
      return rehostSnapshot;
    }
    if (method === 'session/list') return [];
    if (method === 'session/detach') return { sessionId: id };
    if (method === 'session/history') return { rows: [], firstMessageId: undefined, hasMoreBefore: false, legacyFormat: false };
    throw { code: -32603, message: `unexpected ${method}` };
  });
  viewManaged(id);
  await sync.attach(id);
  assert.equal(calls('session/attach').length, 1);
  assert.equal(useSessions.getState().timelines[id]?.seq, 5);
  // The legitimate close: accepted at e1:6 — the host is dead, the
  // coordinator re-attaches towards the rehosted e2:1.
  sync.onMessage(closeEvent(id, 'e1', 6));
  await entered.promise;
  assert.equal(useSessions.getState().timelines[id]?.seq, 6, 'the close was accepted before the re-attach');
  // The server replays the very same close inside the reply window:
  // the timeline is already past it, so the reducer would drop it —
  // but it must never even reach the new epoch as a fake rollover.
  sync.onMessage(closeEvent(id, 'e1', 6));
  gate.resolve(rehostSnapshot);
  // Waiting out the coordinator chain covers the re-attach AND any
  // compensate work the replay could possibly have queued.
  await sync.attach(id);
  assert.equal(useSessions.getState().timelines[id]?.epoch, 'e2', 'the rehost snapshot installed');
  assert.equal(
    calls('session/attach').length,
    2,
    `the replayed close of the dead epoch must not force a third attach, got ${calls('session/attach').length}`,
  );
  assert.equal(
    useSessions.getState().timelines[id]?.needsResync ?? false,
    false,
    'a dead-epoch replay is not a gap of the new epoch — no resync either',
  );
  assert.equal(
    calls('session/history').length,
    0,
    'no history reload follows a close replay that was never new information',
  );
});

test('a newer-epoch event held for the re-attach window resyncs into exactly one more attach', async () => {
  resetStores();
  const id = 's-rollover';
  const firstSnapshot = { ...snapshot(5, 'e1'), session: { ...snapshot(5, 'e1').session, id } };
  const rehostSnapshot = { ...snapshot(1, 'e2'), session: { ...snapshot(1, 'e2').session, id } };
  const rolloverSnapshot = { ...snapshot(1, 'e3'), session: { ...snapshot(1, 'e3').session, id } };
  // The re-attach's reply is gated: while it is parked, an event of an
  // EVEN NEWER host epoch (e3) arrives — the session was rehosted
  // again behind the in-flight attach. It is kept by the dead-epoch
  // filter, and the reducer can only read it as a rollover of e2.
  const entered = deferred<void>();
  const gate = deferred<any>();
  let attachCount = 0;
  handlers.set('kernel_request', ({ method }: any) => {
    if (method === 'session/attach') {
      attachCount += 1;
      if (attachCount === 1) return firstSnapshot;
      if (attachCount === 2) {
        entered.resolve();
        return gate.promise;
      }
      return rolloverSnapshot;
    }
    if (method === 'session/list') return [];
    if (method === 'session/detach') return { sessionId: id };
    if (method === 'session/history') return { rows: [], firstMessageId: undefined, hasMoreBefore: false, legacyFormat: false };
    throw { code: -32603, message: `unexpected ${method}` };
  });
  viewManaged(id);
  await sync.attach(id);
  assert.equal(calls('session/attach').length, 1);
  // The legitimate close: accepted at e1:6 — the coordinator re-attaches
  // towards what it believes is the rehost (e2).
  sync.onMessage(closeEvent(id, 'e1', 6));
  await entered.promise;
  // A durable event of the third host generation lands inside the reply
  // window: proof that e2 is already dead when its snapshot arrives.
  sync.onMessage({
    type: 'notification',
    method: 'session/event',
    params: {
      sessionId: id,
      epoch: 'e3',
      seq: 1,
      kind: 'host/notice',
      payload: { text: 'rollover' },
    },
  });
  gate.resolve(rehostSnapshot);
  // Waiting out the coordinator chain covers the re-attach, the resync
  // the rollover triggers, and any further round they cascade into.
  await sync.attach(id);
  assert.equal(
    useSessions.getState().timelines[id]?.epoch,
    'e3',
    `the chain must converge on the newest host, got ${useSessions.getState().timelines[id]?.epoch}`,
  );
  assert.equal(
    useSessions.getState().timelines[id]?.needsResync ?? false,
    false,
    'the resync completed — the rollover was answered',
  );
  assert.equal(
    calls('session/attach').length,
    3,
    `exactly one resync attach follows the rollover — no more, no fewer — got ${calls('session/attach').length}`,
  );
});

test('a real close arriving mid-attach still kills the dead host reply and re-attaches', async () => {
  resetStores();
  const id = 's-close-c';
  const runningSnapshot = { ...snapshot(5, 'e1'), session: { ...snapshot(5, 'e1').session, id } };
  const rehostSnapshot = { ...snapshot(1, 'e2'), session: { ...snapshot(1, 'e2').session, id } };
  // The FIRST attach is gated: the real close lands inside its reply
  // window, exactly like a host dying while the answer is on the wire.
  const entered = deferred<void>();
  const gate = deferred<any>();
  let attachCount = 0;
  handlers.set('kernel_request', ({ method }: any) => {
    if (method === 'session/attach') {
      attachCount += 1;
      if (attachCount === 1) {
        entered.resolve();
        return gate.promise;
      }
      return rehostSnapshot;
    }
    if (method === 'session/list') return [];
    if (method === 'session/detach') return { sessionId: id };
    if (method === 'session/history') return { rows: [], firstMessageId: undefined, hasMoreBefore: false, legacyFormat: false };
    throw { code: -32603, message: `unexpected ${method}` };
  });
  viewManaged(id);
  const attached = sync.attach(id);
  await entered.promise;
  // The host closes while the e1:5 snapshot reply is still parked:
  // held for the reply window, then genuinely accepted against e1:5.
  sync.onMessage(closeEvent(id, 'e1', 6));
  gate.resolve(runningSnapshot);
  // The attach of the dead host is discarded even though its reply was
  // well-formed: the coordinator converges on the rehost.
  await attached;
  assert.equal(useSessions.getState().timelines[id]?.epoch, 'e2', 'converged on the rehosted snapshot');
  assert.equal(
    calls('session/attach').length,
    2,
    `exactly one re-attach follows the real close, got ${calls('session/attach').length}`,
  );
});

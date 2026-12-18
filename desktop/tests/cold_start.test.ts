// Cold-start race regression — drives the PRODUCTION sync.ts against a
// mocked Tauri boundary and asserts the user-visible store states:
//   1. subscribe-before-connect: the pushed kernel/status converges the
//      window to initialized, connected() exactly once;
//   2. connect-before-subscribe: initialized at subscribe; a duplicate
//      push never re-pulls or re-attaches;
//   3. first invoke failure: the store carries the visible failure and a
//      failed kernel state — the shell renders with the banner, never a
//      silent endless spinner.
// Run: node scripts/test-delegation.mjs tests/cold_start.test.ts
import test from 'node:test';
import assert from 'node:assert/strict';
import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';

// Mock the Tauri boundary BEFORE any production module loads it: the real
// @tauri-apps/api reads window.__TAURI_INTERNALS__ at call time, so a
// global stub is the entire fake surface — no module rewriting.
type Handler = (args: any) => any;
const handlers = new Map<string, Handler>();
export const invocations: { cmd: string; args: any }[] = [];
const channels: { onmessage: (message: any) => void }[] = [];
// The Channel wire format is an order-envelope, not the bare message:
// { index, message } — per-channel, starting at 0; messages must arrive
// in index order or they queue forever.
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

const RUNNING = { state: 'running', pid: 1, program: 'x', logPath: '' };
const INIT = { protocolVersion: 8, kernelVersion: 'x', pid: 1, auth: { scope: { kind: 'local' }, serverRole: 'daemon' } };

function reset() {
  handlers.clear();
  invocations.length = 0;
  handlers.set('kernel_request', ({ method }: any) => {
    if (method === 'project/list') return [];
    if (method === 'kernel/status') return [];
    throw { code: -32603, message: `unexpected ${method}` };
  });
}

const settle = async (rounds = 12) => {
  for (let i = 0; i < rounds; i++) await new Promise(r => setTimeout(r, 5));
};

test('global app shows approval and both builds without an initial connection error', async () => {
  reset();
  const { App } = await import('../src/ui/App.tsx');
  const { useConnection } = await import('../src/store/connections.ts');
  const { useSessions } = await import('../src/store/sessions.ts');
  const { seedStore } = await import('./ssr_seed.ts');
  seedStore(useSessions, { selection: { kind: 'none' }, view: 'main' } as never);
  const service = { platform: 'supported', registration: 'requiresApproval', compatibility: 'unknown', jobIdentity: 'ours', managedInstance: false, running: 'stopped', managementPhase: 'firstApprovalPending', diagnostic: 'state = not running' };
  seedStore(useConnection as never, { kernel: { state: 'blocked', service }, initialize: null, subscribeError: null } as never);
  const approval = renderToStaticMarkup(createElement(App));
  assert.match(approval, /批准后返回，继续启动/);
  assert.match(approval, /打开系统设置/);
  assert.doesNotMatch(approval, /role="alert"|<canvas|没有连上后台|内核已经退出/);
  seedStore(useConnection as never, { kernel: { state: 'blocked', service: { ...service, registration: 'enabled', compatibility: 'updateRequired', running: 'running', managedInstance: true, diagnostic: 'state = running', daemonPid: 42, daemonVersion: '0.1.0', desktopVersion: '0.1.0', daemonBuildId: 'aaaaaaaa-old', expectedBuildId: 'bbbbbbbb-new', daemonProtocolVersion: 8 } } } as never);
  const update = renderToStaticMarkup(createElement(App));
  assert.match(update, /构建 aaaaaaaa/);
  assert.match(update, /构建 bbbbbbbb/);
  assert.match(update, /协议 8/);
  assert.match(update, /更新并启动后台/);
  assert.doesNotMatch(update, /role="alert"|正常重启|没有连上后台|内核已经退出/);
  seedStore(useConnection as never, { kernel: { state: 'blocked', service: { ...service, registration: 'enabled', running: 'stopped' } } } as never);
  assert.match(renderToStaticMarkup(createElement(App)), /继续启动/);
  seedStore(useConnection as never, { kernel: { state: 'blocked', service: { ...service, registration: 'enabled', managementPhase: 'established' } } } as never);
  const stopped = renderToStaticMarkup(createElement(App));
  assert.match(stopped, /后台已停止/);
  assert.doesNotMatch(stopped, /role="alert"/);
  seedStore(useConnection as never, { kernel: { state: 'blocked', service: { ...service, registration: 'enabled', running: 'incompatible', diagnostic: '后台协议 9，桌面协议 8' } } } as never);
  const incompatible = renderToStaticMarkup(createElement(App));
  assert.match(incompatible, /协议不兼容|后台协议 9/);
  assert.doesNotMatch(incompatible, /不可达|更新并启动后台/);
  assert.equal(invocations.filter(entry => entry.cmd === 'kernel_request').length, 0);
  seedStore(useConnection as never, { kernel: null, initialize: null, subscribeError: null } as never);
  seedStore(useSessions, { selection: { kind: 'none' }, view: 'main' } as never);
});

test('subscribe-before-connect converges on the pushed status, connected once', async () => {
  reset();
  const { start } = await import('../src/kernel/sync.ts');
  const { useConnection } = await import('../src/store/connections.ts');
  handlers.set('kernel_subscribe', () => ({
    kernel: { state: 'failed', message: '还没有连接后台' },
    initialize: null,
  }));
  // a previous exited state resets the connected-once guard, exactly like
  // a fresh app run.
  useConnection.setState({ kernel: null, initialize: null, subscribeError: null });
  await start();
  await settle();
  assert.equal(useConnection.getState().initialize, null, 'pre-push: not initialized');
  // The startup thread finishes AFTER the subscription: shell pushes it.
  pushMessage({ type: 'kernel/status', status: { kernel: RUNNING, initialize: INIT } });
  await settle();
  const state = useConnection.getState();
  assert.equal(state.kernel?.state, 'running');
  assert.ok(state.initialize, 'initialized after the push');
  assert.equal(state.subscribeError, null);
  const pulls = invocations.filter(i => i.cmd === 'kernel_request' && i.args.method === 'project/list');
  assert.equal(pulls.length, 1, 'connected() ran exactly once');
});

test('connect-before-subscribe: initialized at subscribe, duplicate push never re-attaches', async () => {
  reset();
  // simulate a dropped prior connection so the once-guard resets
  const { start } = await import('../src/kernel/sync.ts');
  const { useConnection } = await import('../src/store/connections.ts');
  useConnection.setState({ kernel: null, initialize: null, subscribeError: null });
  const prior = channels.at(-1);
  if (prior) pushMessage({ type: 'kernel/exited', code: null, signal: null, stderrTail: '' }, prior);
  handlers.set('kernel_subscribe', () => ({ kernel: RUNNING, initialize: INIT }));
  await start();
  await settle();
  assert.equal(useConnection.getState().kernel?.state, 'running');
  assert.ok(useConnection.getState().initialize);
  const pullsBefore = invocations.filter(i => i.cmd === 'kernel_request').length;
  pushMessage({ type: 'kernel/status', status: { kernel: RUNNING, initialize: INIT } });
  await settle();
  const pullsAfter = invocations.filter(i => i.cmd === 'kernel_request').length;
  assert.equal(pullsAfter, pullsBefore, 'duplicate push is inert — no re-pull, no re-attach');
});

test('first invoke failure is visible: subscribeError + failed kernel state', async () => {
  reset();
  const { start } = await import('../src/kernel/sync.ts');
  const { useConnection } = await import('../src/store/connections.ts');
  useConnection.setState({ kernel: null, initialize: null, subscribeError: null });
  handlers.set('kernel_subscribe', () => ({
    __reject: { code: -32000, message: '初始化后台连接失败：连不上' },
  }));
  await start();
  await settle();
  const state = useConnection.getState();
  assert.ok(state.subscribeError, 'subscribeError visible');
  assert.equal(state.kernel?.state, 'failed', 'shell renders with the failure, not a spinner');
});

test('approval and update blocks never pull business data and recover exactly once', async () => {
  reset();
  const { start, connected } = await import('../src/kernel/sync.ts');
  const { useConnection } = await import('../src/store/connections.ts');
  const blocked = { state: 'blocked', service: { registration: 'requiresApproval', compatibility: 'unknown' } };
  handlers.set('kernel_subscribe', () => ({ kernel: blocked, initialize: null }));
  await start();
  await connected();
  pushMessage({ type: 'notification', method: 'catalog/changed', params: { projectKeys: [], sessions: [] } });
  await settle();
  assert.equal(useConnection.getState().kernel?.state, 'blocked');
  assert.equal(useConnection.getState().subscribeError, null);
  assert.equal(invocations.filter(entry => entry.cmd === 'kernel_request').length, 0);
  pushMessage({ type: 'kernel/status', status: { kernel: { state: 'blocked', service: { compatibility: 'updateRequired' } }, initialize: null } });
  await connected();
  assert.equal(invocations.filter(entry => entry.cmd === 'kernel_request').length, 0);
  pushMessage({ type: 'kernel/status', status: { kernel: RUNNING, initialize: INIT } });
  await Promise.all([connected(), connected()]);
  await settle();
  assert.equal(invocations.filter(entry => entry.cmd === 'kernel_request' && entry.args.method === 'project/list').length, 1);
  assert.equal(invocations.filter(entry => entry.cmd === 'kernel_request' && entry.args.method === 'kernel/status').length, 1);
});

test('failed business restore can be retried after a validated connection', async () => {
  reset();
  const { applyStatus, connected } = await import('../src/kernel/sync.ts');
  applyStatus({ kernel: { state: 'connecting' }, initialize: null });
  handlers.set('kernel_request', () => ({ __reject: { code: -32000, message: 'temporary read failure' } }));
  applyStatus({ kernel: RUNNING, initialize: INIT } as any);
  await connected();
  const { useConnection } = await import('../src/store/connections.ts');
  const { ConnectionRestoreNotice } = await import('../src/ui/main/Main.tsx');
  const { seedStore } = await import('./ssr_seed.ts');
  assert.match(useConnection.getState().restoreError!, /temporary read failure/);
  seedStore(useConnection as never, { ...useConnection.getState() } as never);
  assert.match(renderToStaticMarkup(createElement(ConnectionRestoreNotice)), /重试恢复目录/);
  reset();
  await Promise.all([connected(), connected()]);
  assert.equal(invocations.filter(entry => entry.cmd === 'kernel_request' && entry.args.method === 'project/list').length, 1);
  assert.equal(invocations.filter(entry => entry.cmd === 'kernel_restart').length, 0);
  assert.equal(useConnection.getState().restoreError, null);
  seedStore(useConnection as never, { ...useConnection.getState() } as never);
  const restored = renderToStaticMarkup(createElement(ConnectionRestoreNotice));
  assert.doesNotMatch(restored, /重试恢复目录|恢复后台连接|读取后台/);
});

test('business restoration stops when its validated connection is replaced', async () => {
  reset();
  const { applyStatus, connected } = await import('../src/kernel/sync.ts');
  const { useConnection } = await import('../src/store/connections.ts');
  applyStatus({ kernel: { state: 'connecting' }, initialize: null });
  let finish!: (projects: unknown[]) => void;
  handlers.set('kernel_request', ({ method }: any) => {
    assert.equal(method, 'project/list');
    return new Promise(resolve => { finish = resolve; });
  });
  applyStatus({ kernel: RUNNING, initialize: INIT } as any);
  const restoring = connected();
  applyStatus({ kernel: { state: 'blocked', service: { compatibility: 'updateRequired' } }, initialize: null } as any);
  finish([]);
  await restoring;
  assert.equal(invocations.filter(entry => entry.cmd === 'kernel_request').length, 1);
  assert.equal(useConnection.getState().restoreError, null);
  assert.equal(useConnection.getState().restoring, false);
});

test('real onMessage focus, approval return, reopen and new-session stay inert until validated', async () => {
  reset();
  const { onMessage, applyStatus, connected } = await import('../src/kernel/sync.ts');
  const { pickProject, selectSession } = await import('../src/kernel/actions.ts');
  const { useConnection } = await import('../src/store/connections.ts');
  const { useSessions } = await import('../src/store/sessions.ts');
  const unhandled: unknown[] = [];
  const errors: unknown[] = [];
  const onUnhandled = (cause: unknown) => unhandled.push(cause);
  const originalError = console.error;
  process.on('unhandledRejection', onUnhandled);
  console.error = (...args: unknown[]) => { errors.push(args); };
  try {
    useSessions.setState({ selection: { kind: 'none' }, projects: { loading: false }, sessions: {}, timelines: {} });
    for (const kernel of [null, RUNNING, { state: 'blocked', service: { registration: 'requiresApproval' } }, { state: 'blocked', service: { compatibility: 'updateRequired' } }]) {
      applyStatus({ kernel, initialize: null } as any);
      onMessage({ type: 'window/focus', focused: false });
      assert.equal(useConnection.getState().focused, false);
      onMessage({ type: 'window/focus', focused: true });
      onMessage({ type: 'app/reopened' });
      onMessage({ type: 'app/newSession' });
      onMessage({ type: 'notification', method: 'catalog/changed', params: { projectKeys: [], sessions: [] } } as any);
      await pickProject();
      await selectSession('offline', 'offline');
      await settle(2);
      assert.equal(useConnection.getState().focused, true);
    }
    assert.equal(invocations.length, 0, 'no business calls or native directory dialogs before validation');
    assert.equal(useSessions.getState().projects.error, undefined);
    handlers.set('quit_confirmed', () => null);
    onMessage({ type: 'app/quitRequested' });
    await settle(2);
    assert.equal(invocations.filter(entry => entry.cmd === 'quit_confirmed').length, 1);
    onMessage({ type: 'kernel/status', status: { kernel: RUNNING, initialize: INIT } } as any);
    onMessage({ type: 'window/focus', focused: true });
    await connected();
    assert.equal(invocations.filter(entry => entry.args?.method === 'project/list').length, 1, 'focus does not duplicate initial restoration');
    onMessage({ type: 'window/focus', focused: true });
    await settle();
    assert.equal(invocations.filter(entry => entry.args?.method === 'project/list').length, 2, 'verified focus refresh resumes');
    assert.deepEqual(unhandled, []);
    assert.deepEqual(errors, []);
    assert.deepEqual(useConnection.getState().errors, []);
  } finally {
    process.off('unhandledRejection', onUnhandled);
    console.error = originalError;
  }
});

test('recovery chooses one safe primary action for actual service states', async () => {
  const { serviceRecovery } = await import('../src/ui/settings/Service.tsx');
  const state = { platform: 'supported', registration: 'enabled', jobIdentity: 'ours', managedInstance: true, running: 'running', compatibility: 'updateRequired' } as any;
  assert.equal(serviceRecovery(state).command, 'service_reregister');
  assert.match(serviceRecovery(state).reason, /后台需要更新/);
  assert.match(serviceRecovery({ ...state, running: 'stopped', diagnostic: 'state = spawn failed / OS_REASON_CODESIGNING' }).reason, /重新登记修复签名/);
  assert.equal(serviceRecovery({ ...state, running: 'stopped', compatibility: 'unknown', registration: 'notRegistered' }).command, 'service_reregister');
  assert.equal(serviceRecovery({ ...state, registration: 'requiresApproval' }).command, 'service_open_login_items');
  assert.equal(serviceRecovery({ ...state, compatibility: 'current' }).command, 'connect');
  assert.equal(serviceRecovery({ ...state, compatibility: 'current', registration: 'requiresApproval' }).command, 'connect');
  assert.equal(serviceRecovery({ ...state, compatibility: 'current', running: 'stopped', managementPhase: 'firstApprovalPending' }).command, 'service_request_start');
  for (const patch of [{ jobIdentity: 'none', managedInstance: false }, { platform: 'unsupported', managedInstance: false }]) {
    assert.match(serviceRecovery({ ...state, ...patch }).reason, /原启动方式退出旧实例/);
    assert.equal(serviceRecovery({ ...state, ...patch, compatibility: 'current' }).command, 'connect');
  }
  for (const jobIdentity of ['unknown', 'foreign']) {
    assert.equal(serviceRecovery({ ...state, jobIdentity, diagnostic: '归属无法核实' }).command, 'check');
    assert.match(serviceRecovery({ ...state, jobIdentity, diagnostic: '归属无法核实' }).reason, /归属无法核实/);
  }
  assert.equal(serviceRecovery({ ...state, managedInstance: false }).command, 'check');
});

test('missing registered job repairs once and stopped own jobs retain an explicit repair path', async () => {
  const { serviceRecovery, serviceCanReregister, ServicePanel } = await import('../src/ui/settings/Service.tsx');
  const { useConnection } = await import('../src/store/connections.ts');
  const { seedStore } = await import('./ssr_seed.ts');
  const stopped = { platform: 'supported', registration: 'enabled', jobIdentity: 'ours', managedInstance: false, running: 'stopped', compatibility: 'unknown' } as any;
  assert.equal(serviceRecovery(stopped)?.command, 'service_request_start');
  assert.equal(serviceCanReregister(stopped), true);
  seedStore(useConnection as never, { kernel: { state: 'blocked', service: stopped }, initialize: null, subscribeError: null } as never);
  const settings = renderToStaticMarkup(createElement(ServicePanel));
  assert.equal((settings.match(/>启动后台<\/button>/g) ?? []).length, 1);
  assert.equal((settings.match(/>更新并启动后台…<\/button>/g) ?? []).length, 1);
  for (const compact of [false, true]) {
    const missing = { ...stopped, jobIdentity: 'none' };
    assert.equal(serviceRecovery(missing)?.command, 'service_reregister');
    seedStore(useConnection as never, { kernel: { state: 'blocked', service: missing } } as never);
    const markup = renderToStaticMarkup(createElement(ServicePanel, { compact }));
    assert.match(markup, /系统启动任务已丢失，需要重新登记修复/);
    assert.equal((markup.match(/>更新并启动后台…<\/button>/g) ?? []).length, 1);
    assert.doesNotMatch(markup, />启动后台<\/button>/);
  }
  for (const patch of [
    { jobIdentity: 'unknown' }, { jobIdentity: 'foreign' }, { jobIdentity: 'unrecognized' },
    { registration: 'requiresApproval' }, { registration: 'unknown' }, { registration: 'disabled' },
    { running: 'unknown' }, { running: 'unreachable' }, { running: 'incompatible' },
    { platform: 'unsupported' }, { homeConflict: '路径冲突' }, { prefsCorrupt: '配置损坏' }, { draining: true },
    { running: 'running', compatibility: 'updateRequired', managedInstance: false },
  ]) {
    const unsafe = { ...stopped, ...patch };
    assert.equal(serviceCanReregister(unsafe), false, JSON.stringify(patch));
    assert.notEqual(serviceRecovery(unsafe)?.command, 'service_reregister', JSON.stringify(patch));
  }
  const current = { ...stopped, running: 'running', compatibility: 'current', managedInstance: true };
  assert.equal(serviceRecovery(current, true), null, 'validated settings have no connect action');
  assert.equal(serviceRecovery(current)?.command, 'connect', 'blocked view retains one reconnect action');
  seedStore(useConnection as never, { kernel: null, initialize: null, subscribeError: null } as never);
});

test('homepage shows actual startup and blocked connection errors even for a running service', async () => {
  reset();
  const { App } = await import('../src/ui/App.tsx');
  const { useConnection } = await import('../src/store/connections.ts');
  const { useSessions } = await import('../src/store/sessions.ts');
  const { seedStore } = await import('./ssr_seed.ts');
  seedStore(useSessions, { selection: { kind: 'session', projectKey: 'offline-project', sessionId: 'offline-session' }, view: 'main' } as never);
  const message = 'fix-path-env failed: shell environment unavailable';
  seedStore(useConnection as never, { kernel: { state: 'failed', message }, initialize: null, subscribeError: null } as never);
  assert.match(renderToStaticMarkup(createElement(App)), /fix-path-env failed: shell environment unavailable/);
  const service = { platform: 'supported', registration: 'enabled', jobIdentity: 'ours', managedInstance: true, running: 'running', compatibility: 'current', diagnostic: 'state = running' };
  seedStore(useConnection as never, { kernel: { state: 'blocked', service, message: '后台握手失败：已验证实例发生变化' }, initialize: null } as never);
  const markup = renderToStaticMarkup(createElement(App));
  assert.match(markup, /role="alert"[^>]*>后台握手失败：已验证实例发生变化<\/div>/);
  assert.equal((markup.match(/role="alert"/g) ?? []).length, 1);
  assert.equal((markup.match(/>连接后台<\/button>/g) ?? []).length, 1);
  assert.equal(invocations.length, 0);
  seedStore(useConnection as never, { kernel: null, initialize: null, subscribeError: null } as never);
  seedStore(useSessions, { selection: { kind: 'none' }, view: 'main' } as never);
});

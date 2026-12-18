/**
 * Browser harness entry: mounts the REAL App shell (Sidebar + Main +
 * Inspector) in Chromium with a transport stub at the Tauri IPC
 * boundary — the one allowed fake. Everything above the transport is
 * production code: stores, event routing, effects, components, CSS.
 *
 * Driving API (window.__harness):
 * - `fixture` — the mutable fixture world; `bumpRevision()` simulates a
 *   content change (commit/undo).
 * - `emitSessionEvent(sessionId, events)` — injects durable session
 *   events through the production notification pipeline.
 * - `selectSession(projectKey, sessionId)` — the production action.
 */
import { StrictMode } from 'react';
import { createRoot } from 'react-dom/client';
import { App } from '../../src/ui/App';
import { useConnection } from '../../src/store/connections';
import { useSessions } from '../../src/store/sessions';
import { useContextView } from '../../src/store/context-view';
import { onMessage } from '../../src/kernel/sync';
import { selectSession } from '../../src/kernel/actions';
import '../../src/styles/index.css';
import { usePrefs } from '../../src/store/prefs';
import { FixtureServer, PROJECT_KEY, SESSION_A, SESSION_B, memoryList, sessionHistoryResult, snapshot } from './fixture';

const fixture = new FixtureServer();

// ---- transport stub: the Tauri v2 IPC surface the app uses ----

type Json = Record<string, unknown>;

function sessionSummary(id: string, title: string): Json {
  return {
    id,
    title,
    status: 'active',
    updatedAt: '2025-01-01T00:00:00Z',
    model: 'fixture-model',
    tags: [],
    owner: { kind: 'thisServer' },
  };
}

function kernelRequest(method: string, params: Json): unknown {
  switch (method) {
    case 'project/list':
      return [
        {
          key: PROJECT_KEY,
          title: 'fixture project',
          root: '/tmp/fixture-project',
          sessionCount: 2,
          lastUpdated: '2025-01-01T00:00:00Z',
        },
      ];
    case 'session/list':
      return [sessionSummary(SESSION_A, '会话甲'), sessionSummary(SESSION_B, '会话乙')];
    case 'kernel/status':
      return [];
    case 'session/attach':
      return snapshot(params.sessionId as string);
    case 'session/history':
      return sessionHistoryResult();
    case 'memory/list':
      return memoryList(params.sessionId as string);
    case 'context/projection':
      return fixture.overview();
    case 'context/projectionItems':
      return fixture.items(params);
    case 'session/open':
      return null;
    case 'worker/list':
      return [];
    case 'context/report':
      throw { code: -32601, message: 'fixture: no report' };
    case 'project/config':
      throw { code: -32601, message: 'fixture: no project config' };
    default:
      throw { code: -32601, message: `fixture: unimplemented method ${method}` };
  }
}

// Tauri v2 internals the JS API touches: `invoke` resolves commands;
// callbacks registered through transformCallback are looked up by id.
const callbacks = new Map<number, (value: unknown) => void>();
let nextCallbackId = 1;

// The ui-prefs file, in-memory: the harness exercises the real invoke
// surface of ui_get_language/ui_set_language and the appearance pair —
// what the shell owns is the persistence, so the fixture mirrors exactly
// that. The language's `system` resolves to zh here (matching the
// runner's Chinese assertions); the appearance's `system` resolution is
// the WebView's own media query, exactly as in production — the fixture
// stores the preference only, never a resolved appearance.
let fixtureLanguagePreference: 'system' | 'zh' | 'en' = 'system';
let fixtureAppearancePreference: 'system' | 'light' | 'dark' = 'system';

(window as Record<string, unknown>).__TAURI_INTERNALS__ = {
  invoke(cmd: string, args?: Json): Promise<unknown> {
    if (cmd === 'plugin:event|listen') return Promise.resolve(0);
    if (cmd === 'plugin:event|unlisten') return Promise.resolve();
    if (cmd === 'ui_get_language') {
      return Promise.resolve({ language: fixtureLanguagePreference === 'en' ? 'en' : 'zh', preference: fixtureLanguagePreference });
    }
    if (cmd === 'ui_set_language') {
      fixtureLanguagePreference = ((args as Json).preference as 'system' | 'zh' | 'en') ?? 'system';
      return Promise.resolve({ language: fixtureLanguagePreference === 'en' ? 'en' : 'zh', preference: fixtureLanguagePreference });
    }
    if (cmd === 'ui_get_appearance') {
      return Promise.resolve({ preference: fixtureAppearancePreference });
    }
    if (cmd === 'ui_set_appearance') {
      fixtureAppearancePreference = ((args as Json).preference as 'system' | 'light' | 'dark') ?? 'system';
      return Promise.resolve({ preference: fixtureAppearancePreference });
    }
    if (cmd === 'kernel_subscribe') {
      // The channel object arrives with a numeric `__TAURI_CHANNEL_MARKER__`
      // id; its onmessage is driven by emitSessionEvent below.
      return Promise.resolve({
        kernel: { state: 'running', version: 'fixture', logPath: '/tmp/fixture-kernel.log' },
        initialize: {
          protocolVersion: 7,
          kernelVersion: 'fixture',
          pid: 4242,
          auth: { scope: 'local', serverRole: 'fixture' },
        },
      });
    }
    if (cmd === 'kernel_request') {
      const method = (args as Json).method as string;
      const params = ((args as Json).params ?? {}) as Json;
      try {
        return Promise.resolve(kernelRequest(method, params));
      } catch (error) {
        return Promise.reject(error);
      }
    }
    return Promise.reject(new Error(`fixture: unknown tauri command ${cmd}`));
  },
  transformCallback(callback: (value: unknown) => void): number {
    const id = nextCallbackId++;
    callbacks.set(id, callback);
    return id;
  },
  metadata: { currentWindow: { label: 'main' }, currentWebview: { label: 'main' } },
};

// ---- driving API ----

/** One durable notification per event — the wire shape, through the
 * production notification pipeline (batching, routing, effects). */
function emitSessionEvent(sessionId: string, events: Array<{ kind: string; payload: Record<string, unknown> }>, firstSeq: number) {
  events.forEach((event, index) => {
    onMessage({
      type: 'notification',
      method: 'session/event',
      params: { sessionId, epoch: `epoch-${sessionId}`, seq: firstSeq + index, kind: event.kind, payload: event.payload },
    } as never);
  });
}

(window as Record<string, unknown>).__harness = {
  fixture,
  emitSessionEvent,
  selectSession,
  callbacks,
  stores: { useSessions, useConnection, useContextView, usePrefs },
};

// ---- seed and mount ----

// Deterministic chrome: inspector closed until a test opens it.
usePrefs.setState({ inspectorOpen: false });

// Kernel state directly: the harness does not run sync.start() (it would
// loop the full connect lifecycle); the shell renders off this store.
useConnection.setState({
  kernel: { state: 'running', pid: 4242, program: 'fixture', logPath: '/tmp/fixture-kernel.log' },
  initialize: {
    protocolVersion: 7,
    kernelVersion: 'fixture',
    pid: 4242,
    auth: { scope: { kind: 'local' }, serverRole: 'fixture' },
  },
} as never);

// The catalog, as loadProjects()/session/list would have loaded it.
useSessions.setState({
  projects: {
    loading: false,
    value: [
      {
        key: PROJECT_KEY,
        title: 'fixture project',
        root: '/tmp/fixture-project',
        sessionCount: 2,
        lastUpdated: '2025-01-01T00:00:00Z',
      },
    ],
  },
  sessions: {
    [PROJECT_KEY]: {
      loading: false,
      value: [sessionSummary(SESSION_A, '会话甲'), sessionSummary(SESSION_B, '会话乙')],
    },
  },
} as never);

const root = document.getElementById('root');
if (!root) throw new Error('harness html has no #root');
createRoot(root).render(
  <StrictMode>
    <App />
  </StrictMode>,
);

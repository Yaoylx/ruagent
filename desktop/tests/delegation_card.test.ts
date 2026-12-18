// SSR regression tests for the DelegationCard itself (stage-3 recheck
// r2): driving the REAL zustand timelines store and the REAL card
// component, asserting on the rendered HTML — spinning, labels, the
// ticking clock — not just reducer facts. Run:
//   node scripts/test-delegation.mjs tests/delegation_card.test.ts
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { renderToStaticMarkup } from 'react-dom/server';
import React, { createElement } from 'react';
import { DelegationCard } from '../src/ui/transcript/DelegationCard';
import { useSessions } from '../src/store/sessions';
import { useWorkers } from '../src/store/workers';
import { emptyTimeline, type TimelineState, type LiveWorker } from '../src/store/timeline/index';
import type { ToolView } from '../src/store/timeline/rows';

const SESSION = 's';

function tool(over: Partial<ToolView> = {}): ToolView {
  return {
    callId: 'call-1',
    name: 'work_agent',
    argumentsPreview: JSON.stringify({ task_id: 'task-a', prompt: 'do it', worker_profile: 'pi' }),
    running: false,
    live: false,
    readOnly: false,
    taskId: 'task-a',
    ...over,
  };
}

function worker(over: Partial<LiveWorker> = {}): LiveWorker {
  return {
    taskId: 'task-a',
    phase: { kind: 'running' },
    activity: [],
    pendingQuestions: [],
    controlResults: [],
    ...over,
  };
}

// SSR caveat: zustand reads the server snapshot from `getInitialState()`
// — frozen at store creation — so `setState` alone NEVER reaches a
// server-side render. The shim below makes `useSyncExternalStore` use
// the client snapshot (the live store state) for exactly one render:
// pure test scaffolding — the component, the selectors and the store
// content under test are all production code.
const originalUseSyncExternalStore = React.useSyncExternalStore;

function renderWithLiveStores(element: React.ReactElement): string {
  React.useSyncExternalStore = ((subscribe: unknown, getSnapshot: unknown) =>
    (getSnapshot as () => unknown)()) as never;
  try {
    return renderToStaticMarkup(element);
  } finally {
    React.useSyncExternalStore = originalUseSyncExternalStore;
  }
}

function install(timeline: Partial<TimelineState>) {
  useSessions.setState(state => ({
    timelines: { ...state.timelines, [SESSION]: { ...emptyTimeline(SESSION), attached: true, ...timeline } },
  }));
}

function uninstall() {
  useSessions.setState({ timelines: {} } as never, true);
  useWorkers.setState({ lists: {} } as never);
}

function renderCard(over: Partial<ToolView> = {}) {
  return renderWithLiveStores(
    createElement(DelegationCard, {
      sessionId: SESSION,
      taskId: 'task-a',
      tool: tool(over),
      workerAttributed: true,
    }),
  );
}

test('detached host: a running worker is no evidence — no spin, no clock, 未记录结果', () => {
  // The orphan history row of a finished turn, worker attributed and
  // still "running" in the cached table — but the host is GONE.
  install({ attached: false, workers: [worker()] });
  useWorkers.setState({
    lists: {
      [SESSION]: { value: [{ taskId: 'task-a', profile: 'pi', createdAtMs: 1 }] },
    },
  } as never);
  try {
    const html = renderCard();
    assert.ok(html.includes('未记录结果'), html);
    assert.ok(!html.includes('animate-spin'), `no spinner without a host: ${html}`);
    assert.ok(!html.includes('运行中'), html);
  } finally {
    uninstall();
  }
});

test('attached host: the same worker is running evidence again', () => {
  install({ attached: true, workers: [worker()] });
  try {
    const html = renderCard();
    assert.ok(html.includes('animate-spin'), `the authoritative snapshot restores the running state: ${html}`);
  } finally {
    uninstall();
  }
});

test('snapshot reconcile: working without questions renders 运行中', () => {
  install({ attached: true, workers: [worker({ phase: { kind: 'working' } })] });
  try {
    const html = renderCard();
    assert.ok(html.includes('运行中'), html);
    assert.ok(!html.includes('等你回答'), html);
  } finally {
    uninstall();
  }
});

test('snapshot reconcile: working with one unanswered question renders 等你回答', () => {
  install({
    attached: true,
    workers: [
      worker({
        phase: { kind: 'working' },
        pendingQuestions: [{ requestId: 'q1', method: '_pi/input', title: 'input?', details: {} }] as never,
      }),
    ],
  });
  try {
    const html = renderCard();
    assert.ok(html.includes('等你回答'), html);
    assert.ok(html.includes('等你回答的问题数：1'), html);
  } finally {
    uninstall();
  }
});

test('terminal snapshot state stays terminal', () => {
  install({ attached: true, workers: [worker({ phase: { kind: 'error' } })] });
  try {
    const html = renderCard();
    assert.ok(html.includes('未记录结果'), `a terminal worker is no running evidence for an open row: ${html}`);
    assert.ok(!html.includes('animate-spin'), html);
  } finally {
    uninstall();
  }
});

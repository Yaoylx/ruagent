// The invalidation wiring at the desktop's seam: which session events
// invalidate the projection view, and which must NOT. Driven through the
// production `afterEvents` effect handler with seeded stores — no mocks
// of the logic under test, only the Tauri IPC boundary (which these
// tests never reach meaningfully).
// Run: node scripts/test-delegation.mjs tests/context_invalidation_tests.ts
import test from 'node:test';
import assert from 'node:assert/strict';

(globalThis as unknown as { window: unknown }).window = {
  __TAURI_INTERNALS__: {
    invoke: () => new Promise(() => {}), // in-flight forever: fire-and-forget refreshes settle nowhere
    transformCallback: () => 0,
    unregisterCallback: () => {},
  },
};

const { seedStore } = await import('./ssr_seed.ts');
const { afterEvents } = await import('../src/kernel/effects.ts');
const { projectOf } = await import('../src/kernel/sync.ts');
const { useSessions } = await import('../src/store/sessions.ts');
const { useConnection } = await import('../src/store/connections.ts');
const { useContextView, beginOverview, acceptOverview, beginPage, acceptPage } = await import('../src/store/context-view.ts');

const SID = 'sess-inv';
const EPOCH = 'e-1';

function seedWithSelection() {
  // loadNewest's fire-and-forget refresh needs the project key; the
  // invoke itself never settles in this harness, so nothing unhandled
  // escapes the test.
  projectOf.set(SID, 'proj-1');
  seedStore(useConnection, { quit: { phase: 'idle' }, closing: {} } as never);
  seedStore(useSessions, {
    timelines: {
      [SID]: { attached: true, epoch: EPOCH, seq: 0, needsResync: false, pendingMerges: [], tails: [], workers: [] },
    },
    sessions: {},
  } as never);
  seedStore(useContextView, { views: {} } as never);
  const started = beginOverview(SID, EPOCH)!;
  acceptOverview(SID, started.ticket, EPOCH, {
    revision: 'r-1',
    viewRevision: 1,
    lastSentViewRevision: null,
    rawMessages: 2,
    projectedRecords: 2,
    rawTokens: 20,
    projectedTokens: 20,
    pendingCalls: 0,
    method: 'm',
    classes: [],
    pieces: [
      {
        startId: 1,
        endId: 2,
        startRef: 'm00001',
        endRef: 'm00002',
        messages: 2,
        blockId: null,
        hasSummary: false,
        rawTokens: 20,
        projectedTokens: 20,
        rawClasses: [],
        projectedClasses: [],
        protected: [],
        pendingCalls: 0,
      },
    ],
    blocks: [],
  });
  const sel = beginPage(SID, EPOCH, { scope: { kind: 'piece', startId: 1, endId: 2 }, cursor: { kind: 'start' }, pieceBlockId: null })!;
  acceptPage(SID, sel.ticket, EPOCH, { kind: 'page', revision: 'r-1', items: [], hasBefore: false, hasAfter: false });
}

// afterEvents receives the inner event objects (sync.ts unwraps the
// session/event notifications before calling it).
const notify = (kind: string) => [{ kind, payload: {} }] as never;

test('turn/finished marks the overview dirty; selection and page survive for the swap', () => {
  seedWithSelection();
  assert.equal(useContextView.getState().views[SID]!.overview.dirty, false);
  afterEvents(SID, notify('turn/finished'));
  const view = useContextView.getState().views[SID]!;
  // Convergence is immediate: the dirty mark is consumed by the refetch
  // it triggered (the invoke never settles in this harness, so the fetch
  // is still in flight) — never a dirty-but-idle view.
  assert.equal(view.overview.loading, true, 'finished turns carry committed writes: invalidate and immediately refetch');
  assert.equal(view.overview.dirty, false, 'the refetch consumed the dirty mark');
  assert.ok(view.selection, 'the selection stays: cross-revision survival is decided by the swap, not the event');
  assert.ok(view.shown, 'the old revision keeps displaying until the new group swaps in');
});

test('turn/undone hard-resets: selection, page and detail die even where ids repeat', () => {
  seedWithSelection();
  afterEvents(SID, notify('turn/undone'));
  const view = useContextView.getState().views[SID]!;
  assert.equal(view.selection, undefined, 'rebound ids must never inherit the old selection');
  assert.equal(view.shown, undefined);
  // The empty view is born dirty AND converges immediately: the harness's
  // never-settling invoke leaves the refetch in flight.
  assert.equal(view.overview.loading, true, 'the open page refetches after undo instead of staying blank');
});

test('mid-turn events must NOT invalidate: no flicker while the turn runs', () => {
  for (const kind of ['turn/started', 'turn/toolOutput', 'assistant/delta', 'context/status', 'host/status']) {
    seedWithSelection();
    afterEvents(SID, notify(kind));
    const view = useContextView.getState().views[SID]!;
    assert.equal(view.overview.dirty, false, `${kind} must not dirty the overview`);
    assert.equal(view.selection !== undefined, true, `${kind} keeps the selection`);
  }
});

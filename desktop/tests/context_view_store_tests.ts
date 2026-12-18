// The context view store's concurrency discipline, driven as pure state
// transitions (the store is zustand/vanilla, no RPC anywhere in these
// tests): late answers dropped by ticket/epoch/revision/selection keys,
// cross-revision double buffering observed never to display a mixed
// revision, selection survival and the undo/reset semantics.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import type { ContextProjection } from '../src/protocol/generated/ContextProjection';
import type { ProjectionPiece } from '../src/protocol/generated/ProjectionPiece';
import type { ContextProjectionItemsResult } from '../src/protocol/generated/ContextProjectionItemsResult';
import type { ProjectionItem } from '../src/protocol/generated/ProjectionItem';
import {
  acceptDetail,
  acceptOverview,
  acceptPage,
  beginDetail,
  beginOverview,
  beginPage,
  beginPendingPage,
  closeDetailIfCurrent,
  detailKeyOf,
  invalidateContextView,
  noteStale,
  releaseContextView,
  selectionSurvives,
  undoContextView,
  useContextView,
  viewOf,
  type DetailTarget,
} from '../src/store/context-view';

const SID = 'sess-1';
const EPOCH = 'e-1';

function piece(startId: number, endId: number, blockId: string | null, projected = 10): ProjectionPiece {
  return {
    startId,
    endId,
    startRef: `m${String(startId).padStart(5, '0')}`,
    endRef: `m${String(endId).padStart(5, '0')}`,
    messages: endId - startId + 1,
    blockId,
    hasSummary: blockId !== null,
    rawTokens: 20,
    projectedTokens: projected,
    rawClasses: [],
    projectedClasses: [],
    protected: [],
    pendingCalls: 0,
  };
}

function mkOverview(revision: string, pieces: ProjectionPiece[]): ContextProjection {
  return {
    revision,
    viewRevision: 1,
    lastSentViewRevision: null,
    rawMessages: pieces.at(-1)?.endId ?? 0,
    projectedRecords: pieces.length,
    rawTokens: pieces.length * 20,
    projectedTokens: pieces.reduce((sum, p) => sum + p.projectedTokens, 0),
    pendingCalls: 0,
    method: 'utf8_json_bytes_div3_fixed_budget_v2',
    classes: [],
    pieces,
    blocks: [],
  };
}

function item(messageId: number): ProjectionItem {
  return {
    messageId,
    messageRef: `m${String(messageId).padStart(5, '0')}`,
    role: 'user',
    origin: 'user_input',
    blockId: null,
    summaryBefore: false,
    state: { kind: 'visible' },
    rawTokens: 5,
    projectedTokens: 5,
    rawClasses: [],
    projectedClasses: [],
    calls: [],
    results: [],
    protection: [],
    preview: '',
  };
}

function pageResult(revision: string, ids: number[]): Extract<ContextProjectionItemsResult, { kind: 'page' }> {
  return { kind: 'page', revision, items: ids.map(item), hasBefore: false, hasAfter: false };
}

function reset() {
  useContextView.setState({ views: {} });
}

test('first load displays immediately without buffering', () => {
  reset();
  const started = beginOverview(SID, EPOCH);
  assert.ok(started);
  assert.equal(viewOf(SID)!.overview.loading, true);
  acceptOverview(SID, started!.ticket, EPOCH, mkOverview('rev-1', [piece(1, 3, null)]));
  const view = viewOf(SID)!;
  assert.equal(view.shown?.overview.revision, 'rev-1');
  assert.equal(view.pending, undefined);
  assert.equal(view.overview.loading, false);
});

test('a new revision buffers instead of swapping until its page arrives', () => {
  reset();
  // Revision 1 displayed, piece 2..4 selected.
  const started = beginOverview(SID, EPOCH)!;
  acceptOverview(SID, started.ticket, EPOCH, mkOverview('rev-1', [piece(1, 1, null), piece(2, 4, null), piece(5, 5, null)]));
  const sel = beginPage(SID, EPOCH, { scope: { kind: 'piece', startId: 2, endId: 4 }, cursor: { kind: 'start' }, pieceBlockId: null })!;
  acceptPage(SID, sel.ticket, EPOCH, pageResult('rev-1', [2, 3, 4]));

  // The turn ends: invalidation, then the new revision's overview arrives.
  invalidateContextView(SID, EPOCH);
  assert.equal(viewOf(SID)!.overview.dirty, true);
  const reloaded = beginOverview(SID, EPOCH)!;
  assert.ok(reloaded.ticket > started.ticket, 'tickets count up globally');

  // While the overview fetch is in flight, watch every intermediate state.
  const seen: string[] = [];
  const unsubscribe = useContextView.subscribe(state => {
    const v = state.views[SID];
    if (v?.shown) seen.push(`${v.shown.overview.revision}/${v.shown.page?.revision ?? '-'}`);
  });
  acceptOverview(SID, reloaded.ticket, EPOCH, mkOverview('rev-2', [piece(1, 1, null), piece(2, 4, null), piece(5, 5, null)]));
  // Buffered: the old consistent group still displays, atomically.
  assert.equal(viewOf(SID)!.shown?.overview.revision, 'rev-1');
  assert.equal(viewOf(SID)!.shown?.page?.revision, 'rev-1');
  assert.ok(viewOf(SID)!.pending?.overview, 'the new revision waits in the buffer');

  // Its re-read page arrives: ONE transition carries both to rev-2.
  const pending = beginPendingPage(SID, EPOCH)!;
  acceptPage(SID, pending.ticket, EPOCH, pageResult('rev-2', [2, 3, 4]));
  assert.equal(viewOf(SID)!.shown?.overview.revision, 'rev-2');
  assert.equal(viewOf(SID)!.shown?.page?.revision, 'rev-2');
  assert.equal(viewOf(SID)!.pending, undefined);
  unsubscribe();
  // Never a mixed state: every observed pair is internally consistent.
  for (const snapshot of seen) {
    assert.notEqual(snapshot, 'rev-1/rev-2');
    assert.notEqual(snapshot, 'rev-2/rev-1');
  }
});

test('a selection that does not survive swaps immediately and is cleared', () => {
  reset();
  const started = beginOverview(SID, EPOCH)!;
  acceptOverview(SID, started.ticket, EPOCH, mkOverview('rev-1', [piece(1, 2, null), piece(3, 5, null)]));
  const sel = beginPage(SID, EPOCH, { scope: { kind: 'piece', startId: 3, endId: 5 }, cursor: { kind: 'start' }, pieceBlockId: null })!;
  acceptPage(SID, sel.ticket, EPOCH, pageResult('rev-1', [3, 4, 5]));
  invalidateContextView(SID, EPOCH);
  const reloaded = beginOverview(SID, EPOCH)!;
  // The recompressed history has a block over 3..5: the piece bounds moved.
  const compressed = piece(3, 5, 'b00001');
  acceptOverview(SID, reloaded.ticket, EPOCH, mkOverview('rev-2', [piece(1, 2, null), compressed]));
  const view = viewOf(SID)!;
  assert.equal(view.shown?.overview.revision, 'rev-2', 'no surviving selection: swap now');
  assert.equal(view.selection, undefined, 'selection cleared');
  assert.equal(view.shown?.page, undefined, 'the old page is not carried over');
});

test('piece survival requires the same covering block: rebound ids do not survive', () => {
  reset();
  const compressed = mkOverview('rev-1', [piece(1, 4, 'b00001'), piece(5, 5, null)]);
  assert.equal(
    selectionSurvives(compressed, { scope: { kind: 'piece', startId: 1, endId: 4 }, cursor: { kind: 'start' }, pieceBlockId: 'b00001' }),
    true,
  );
  // Same bounds, but the block is GONE after an undo: must not survive.
  assert.equal(
    selectionSurvives(compressed, { scope: { kind: 'piece', startId: 1, endId: 4 }, cursor: { kind: 'start' }, pieceBlockId: 'b00099' }),
    false,
  );
  assert.equal(
    selectionSurvives(compressed, { scope: { kind: 'piece', startId: 1, endId: 4 }, cursor: { kind: 'start' }, pieceBlockId: null }),
    false,
    'an uncompressed selection does not survive compression of the same bounds',
  );
});

test('the merge loop: invalidation during a flight keeps dirty, refetch drops the old ticket', () => {
  reset();
  const first = beginOverview(SID, EPOCH)!;
  invalidateContextView(SID, EPOCH);
  // A second begin while the first is still in flight is skipped — one
  // overview request at a time.
  assert.equal(beginOverview(SID, EPOCH), undefined);
  // The in-flight answer lands, but the dirty flag survived: the merge
  // loop's refetch is armed, its content displayed in the meantime.
  acceptOverview(SID, first.ticket, EPOCH, mkOverview('rev-0', [piece(1, 1, null)]));
  assert.equal(viewOf(SID)!.overview.dirty, true);
  assert.equal(viewOf(SID)!.shown?.overview.revision, 'rev-0');
  // The refetch consumes a fresh ticket; afterwards the old ticket is dead.
  const second = beginOverview(SID, EPOCH)!;
  assert.ok(second.ticket > first.ticket);
  acceptOverview(SID, first.ticket, EPOCH, mkOverview('rev-x', [piece(1, 1, null)]));
  assert.ok(viewOf(SID)!.overview.loading, 'a replayed old ticket must not close the new fetch');
  acceptOverview(SID, second.ticket, EPOCH, mkOverview('rev-1', [piece(1, 1, null)]));
  assert.equal(viewOf(SID)!.overview.loading, false);
});

test('acceptance after release or epoch change is dropped wholesale', () => {
  reset();
  const started = beginOverview(SID, EPOCH)!;
  releaseContextView(SID);
  acceptOverview(SID, started.ticket, EPOCH, mkOverview('rev-1', [piece(1, 1, null)]));
  assert.equal(viewOf(SID), undefined, 'a released session never resurrects from a late answer');

  // Epoch change: the same ticket is meaningless across hosts.
  const again = beginOverview(SID, 'e-2')!;
  acceptOverview(SID, again.ticket, 'e-1', mkOverview('rev-x', [piece(1, 1, null)]));
  assert.equal(viewOf(SID)?.shown, undefined, 'the foreign epoch is dropped');
  acceptOverview(SID, again.ticket, 'e-2', mkOverview('rev-x', [piece(1, 1, null)]));
  assert.ok(viewOf(SID)?.shown, 'the matching epoch lands');
});

test('undo clears selection, page and detail; in-flight answers of the old era die', () => {
  reset();
  const started = beginOverview(SID, EPOCH)!;
  acceptOverview(SID, started.ticket, EPOCH, mkOverview('rev-1', [piece(1, 2, null)]));
  const sel = beginPage(SID, EPOCH, { scope: { kind: 'piece', startId: 1, endId: 2 }, cursor: { kind: 'start' }, pieceBlockId: null })!;
  // The page request is still IN FLIGHT when the undo lands.
  assert.equal(viewOf(SID)!.page.loading, true);
  undoContextView(SID, EPOCH);
  const view = viewOf(SID)!;
  assert.equal(view.selection, undefined);
  assert.equal(view.shown, undefined);
  assert.equal(view.detailTarget, undefined);
  assert.equal(view.overview.dirty, true, 'the merge loop re-reads');
  // The old era's answer arrives after the reset: never applied.
  acceptPage(SID, sel.ticket, EPOCH, pageResult('rev-1', [1, 2]));
  assert.equal(viewOf(SID)!.shown, undefined);
});

test('a stale answer re-arms the overview fetch and clears child loading', () => {
  reset();
  const started = beginOverview(SID, EPOCH)!;
  acceptOverview(SID, started.ticket, EPOCH, mkOverview('rev-1', [piece(1, 2, null)]));
  const sel = beginPage(SID, EPOCH, { scope: { kind: 'piece', startId: 1, endId: 2 }, cursor: { kind: 'start' }, pieceBlockId: null })!;
  assert.equal(viewOf(SID)!.page.loading, true);
  const stale = noteStale(SID, EPOCH, sel.ticket, { kind: 'stale', revision: 'rev-2' });
  assert.equal(stale, true);
  assert.equal(viewOf(SID)!.overview.dirty, true);
  assert.equal(viewOf(SID)!.page.loading, false);
});

test('stale notes are validated: wrong ticket, wrong epoch and post-release are dropped', () => {
  reset();
  const started = beginOverview(SID, EPOCH)!;
  acceptOverview(SID, started.ticket, EPOCH, mkOverview('rev-1', [piece(1, 2, null)]));
  const sel = beginPage(SID, EPOCH, { scope: { kind: 'piece', startId: 1, endId: 2 }, cursor: { kind: 'start' }, pieceBlockId: null })!;
  // A stale frame for a ticket that is not the in-flight one: ignored.
  assert.equal(noteStale(SID, EPOCH, sel.ticket + 999, { kind: 'stale', revision: 'x' }), false);
  assert.equal(viewOf(SID)!.overview.dirty, false, 'no dirty flag from a foreign stale frame');
  assert.equal(viewOf(SID)!.page.loading, true);
  // The right ticket but the wrong epoch: ignored.
  assert.equal(noteStale(SID, 'e-old', sel.ticket, { kind: 'stale', revision: 'x' }), false);
  assert.equal(viewOf(SID)!.overview.dirty, false);
  // After release, the same stale frame must not recreate the slot.
  releaseContextView(SID);
  assert.equal(noteStale(SID, EPOCH, sel.ticket, { kind: 'stale', revision: 'x' }), false);
  assert.equal(viewOf(SID), undefined, 'no resurrection after release');
});

test('close/reopen of the same session and epoch can never collide tickets', () => {
  reset();
  // First generation: begin and abandon in-flight requests.
  const firstOverview = beginOverview(SID, EPOCH)!;
  acceptOverview(SID, firstOverview.ticket, EPOCH, mkOverview('rev-1', [piece(1, 2, null)]));
  const firstPage = beginPage(SID, EPOCH, { scope: { kind: 'piece', startId: 1, endId: 2 }, cursor: { kind: 'start' }, pieceBlockId: null })!;
  releaseContextView(SID);
  // Second generation in the same session+epoch: a fresh slot.
  const secondOverview = beginOverview(SID, EPOCH)!;
  assert.ok(secondOverview.ticket > firstPage.ticket, 'globally monotonic: no collision with the abandoned generation');
  // The abandoned page answer of the first generation is dropped even
  // though the session and epoch are identical.
  acceptPage(SID, firstPage.ticket, EPOCH, pageResult('rev-1', [1, 2]));
  assert.equal(viewOf(SID)?.shown?.page, undefined);
  acceptOverview(SID, secondOverview.ticket, EPOCH, mkOverview('rev-2', [piece(1, 2, null)]));
  assert.equal(viewOf(SID)?.shown?.overview.revision, 'rev-2');
});

test('a late invalid-params of an older detail request never closes the newer detail', () => {
  reset();
  const started = beginOverview(SID, EPOCH)!;
  acceptOverview(SID, started.ticket, EPOCH, mkOverview('rev-1', [piece(1, 2, null)]));
  // The user opens one detail, then another before the first answers.
  const first: DetailTarget = { key: detailKeyOf({ kind: 'summary', blockId: 'b00001' }), request: { kind: 'summary', blockId: 'b00001' } };
  const second: DetailTarget = { key: detailKeyOf({ kind: 'message', messageId: 2 }), request: { kind: 'message', messageId: 2 } };
  const firstReq = beginDetail(SID, EPOCH, first)!;
  const secondReq = beginDetail(SID, EPOCH, second)!;
  assert.ok(secondReq.ticket > firstReq.ticket);
  // The first request's -32602 arrives late: it owns nothing anymore.
  assert.equal(closeDetailIfCurrent(SID, firstReq.ticket, EPOCH), false);
  assert.equal(viewOf(SID)!.detailTarget?.key, second.key, 'the newer expansion survives');
  assert.equal(viewOf(SID)!.detail.loading, true, 'the newer request is untouched');
  // The CURRENT request's own -32602 closes as designed.
  assert.equal(closeDetailIfCurrent(SID, secondReq.ticket, EPOCH), true);
  assert.equal(viewOf(SID)!.detailTarget, undefined);
  // And a released page is not resurrected by closeDetailIfCurrent either.
  releaseContextView(SID);
  assert.equal(closeDetailIfCurrent(SID, secondReq.ticket, EPOCH), false);
  assert.equal(viewOf(SID), undefined);
});

test('details validate key and revision; the target survives a swap for re-request', () => {
  reset();
  const started = beginOverview(SID, EPOCH)!;
  acceptOverview(SID, started.ticket, EPOCH, mkOverview('rev-1', [piece(1, 2, null)]));
  const target: DetailTarget = { key: detailKeyOf({ kind: 'summary', blockId: 'b00001' }), request: { kind: 'summary', blockId: 'b00001' } };
  const detail = beginDetail(SID, EPOCH, target)!;
  const rows = { kind: 'rows', revision: 'rev-1', messageId: 3, focusCallId: null, rows: [] } as const;
  // Wrong key: dropped.
  acceptDetail(SID, detail.ticket, EPOCH, rows, 'message:9');
  assert.equal(viewOf(SID)!.detail.value, undefined);
  // Matching key and revision: lands.
  acceptDetail(SID, detail.ticket, EPOCH, rows, target.key);
  assert.equal(viewOf(SID)!.detail.value?.result.kind, 'rows');

  // Across a swap the value is dropped but the TARGET survives.
  invalidateContextView(SID, EPOCH);
  const reloaded = beginOverview(SID, EPOCH)!;
  acceptOverview(SID, reloaded.ticket, EPOCH, mkOverview('rev-2', [piece(1, 2, null)]));
  assert.equal(viewOf(SID)!.detailTarget?.key, target.key, 'target survives for re-request');
  assert.equal(viewOf(SID)!.detail.value, undefined, 'the old revision value is gone');
});

test('closing a detail clears the target', () => {
  reset();
  const started = beginOverview(SID, EPOCH)!;
  acceptOverview(SID, started.ticket, EPOCH, mkOverview('rev-1', [piece(1, 2, null)]));
  const target: DetailTarget = { key: 'call:c1', request: { kind: 'call', callId: 'c1' } };
  beginDetail(SID, EPOCH, target);
  assert.ok(viewOf(SID)!.detailTarget);
  beginDetail(SID, EPOCH, undefined);
  assert.equal(viewOf(SID)!.detailTarget, undefined);
});

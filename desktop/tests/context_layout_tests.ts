// Pure math of the context page's two tracks. Fixture fields are exactly
// the generated type fields the real RPC produces (camelCase) — the wire
// shape is asserted by the in-process RPC test on the Rust side, so these
// fixtures stand in for real overviews honestly.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import type { ContextProjection } from '../src/protocol/generated/ContextProjection';
import type { ProjectionPiece } from '../src/protocol/generated/ProjectionPiece';
import type { ProjectionBlock } from '../src/protocol/generated/ProjectionBlock';
import { K_MIN, MIN, GAP, layoutTracks, pieceOf, rectForPiece, relatedPieces, rovingTabIndex, summarySplit } from '../src/ui/context/layout';

function piece(
  startId: number,
  endId: number,
  blockId: string | null,
  rawTokens: number,
  projectedTokens: number,
): ProjectionPiece {
  return {
    startId,
    endId,
    startRef: `m${String(startId).padStart(5, '0')}`,
    endRef: `m${String(endId).padStart(5, '0')}`,
    messages: endId - startId + 1,
    blockId,
    hasSummary: false,
    rawTokens,
    projectedTokens,
    rawClasses: [],
    projectedClasses: [],
    protected: [],
    pendingCalls: 0,
  };
}

function block(blockId: string, pieces: number[], summaryTokens: number): ProjectionBlock {
  return {
    blockId,
    topic: 'fixture',
    messages: 2,
    pieces,
    rawTokens: 100,
    summaryTokens,
    keptMessages: 0,
    keptTokens: 0,
    archivesUserOriginals: false,
    commit: null,
  };
}

function overview(pieces: ProjectionPiece[], blocks: ProjectionBlock[]): ContextProjection {
  return {
    revision: 'r',
    viewRevision: 1,
    lastSentViewRevision: null,
    rawMessages: pieces.at(-1)?.endId ?? 0,
    projectedRecords: pieces.length,
    rawTokens: pieces.reduce((sum, p) => sum + p.rawTokens, 0),
    projectedTokens: pieces.reduce((sum, p) => sum + p.projectedTokens, 0),
    pendingCalls: 0,
    method: 'utf8_json_bytes_div3_fixed_budget_v2',
    classes: [],
    pieces,
    blocks,
  };
}

test('widths follow tokens and the denser track sets the shared k', () => {
  // Two uncompressed pieces of different sizes, no compression anywhere.
  const pieces = [piece(1, 1, null, 100, 100), piece(2, 2, null, 10_000, 10_000)];
  const layout = layoutTracks(overview(pieces, []), 1_000);
  assert.equal(layout.upper.rects.length, 2);
  assert.ok(!layout.overflow, 'fits without overflow');
  // The exact fit: total width equals the container width.
  assert.ok(Math.abs(layout.upper.width - 1_000) < 1e-6, `upper width ${layout.upper.width}`);
  // Monotonic in tokens: the bigger piece is wider.
  assert.ok(layout.upper.rects[1].width > layout.upper.rects[0].width);
  // Both tracks identical here and their gap is exactly GAP.
  assert.ok(Math.abs(layout.upper.rects[1].x - (layout.upper.rects[0].x + layout.upper.rects[0].width) - GAP) < 1e-6);
});

test('adjacent blocks have no gap pieces and no extra spacing', () => {
  // b00001 covers piece 0, b00002 piece 1 — compressed directly one after
  // the other. If widths were a fixed 2N+1 grid or inserted phantom gaps,
  // the spacing would differ from an uncompressed run.
  const pieces = [
    piece(1, 2, 'b00001', 500, 500),
    piece(3, 4, 'b00002', 500, 500),
    piece(5, 5, null, 500, 500),
  ];
  const layout = layoutTracks(overview(pieces, [block('b00001', [0], 500), block('b00002', [1], 500)]), 600);
  assert.equal(layout.lower.rects.length, 3);
  const [a, b, c] = layout.lower.rects;
  assert.ok(Math.abs(b.x - (a.x + a.width) - GAP) < 1e-6);
  assert.ok(Math.abs(c.x - (b.x + b.width) - GAP) < 1e-6);
  // Equal tokens everywhere: equal widths — no block-count-dependent fixed width.
  assert.equal(a.width, b.width);
  assert.equal(b.width, c.width);
});

test('a summary wider than its originals makes the upper track wider than the lower', () => {
  // The compressed exchange compresses to a LONGER summary: upper grows.
  const pieces = [
    piece(1, 1, null, 100, 100),
    piece(2, 5, 'b00001', 400, 4_000),
    piece(6, 6, null, 100, 100),
  ];
  const layout = layoutTracks(overview(pieces, [block('b00001', [1], 4_000)]), 700);
  assert.ok(layout.upper.width > layout.lower.width, 'upper wider');
  assert.equal(layout.contentWidth, layout.upper.width);
  // And the reverse: aggressive compression — lower wider.
  const reverse = layoutTracks(
    overview(
      [piece(1, 1, null, 100, 100), piece(2, 5, 'b00001', 4_000, 400), piece(6, 6, null, 100, 100)],
      [block('b00001', [1], 400)],
    ),
    700,
  );
  assert.ok(reverse.lower.width > reverse.upper.width, 'lower wider');
  assert.equal(reverse.contentWidth, reverse.lower.width);
});

test('fully hidden legacy pieces have no upper rectangle but stay positioned', () => {
  // A legacy archive-all block covers pieces 1..2 contiguously here and
  // hides everything: projected tokens 0, no upper rect, still a position
  // for the connector to fan towards.
  const pieces = [
    piece(1, 1, null, 100, 100),
    piece(2, 3, 'b00001', 800, 0),
    piece(4, 5, 'b00001', 800, 0),
    piece(6, 6, null, 100, 100),
  ];
  const layout = layoutTracks(overview(pieces, [block('b00001', [1, 2], 120)]), 800);
  assert.equal(layout.upper.rects.length, 2, 'only the uncompressed pieces draw above');
  assert.deepEqual(
    layout.upper.rects.map(rect => rect.piece),
    [0, 3],
  );
  assert.equal(layout.lower.rects.length, 4, 'the lower track keeps every original');
  // Positions exist for ALL four pieces — zero-width ones sit where the
  // next rectangle begins.
  assert.equal(layout.upper.positions.length, 4);
  assert.equal(layout.upper.positions[1], layout.upper.positions[2]);
  assert.equal(layout.upper.positions[3], layout.upper.rects[1].x);
});

test('k never drops below K_MIN: content overflows and scrolls instead of squeezing', () => {
  const pieces = [piece(1, 1, null, 1_000_000, 1_000_000), piece(2, 2, null, 1_000_000, 1_000_000)];
  const layout = layoutTracks(overview(pieces, []), 120);
  assert.equal(layout.upper.k, K_MIN);
  assert.ok(layout.overflow, 'content wider than the container');
  assert.ok(layout.contentWidth > 120);
  // Widths still follow the formula at K_MIN — the floor, not a squeeze.
  assert.ok(Math.abs(layout.upper.rects[0].width - (MIN + K_MIN * Math.pow(1_000_000, 0.55))) < 1e-6);
});

test('zero-width pieces never create width and their track keeps others exact', () => {
  // A piece with no raw tokens at all (defensive: no blocks) must not
  // distort the lower track either.
  const pieces = [piece(1, 1, null, 300, 300), piece(2, 2, null, 0, 0), piece(3, 3, null, 300, 300)];
  const layout = layoutTracks(overview(pieces, []), 500);
  assert.equal(layout.lower.rects.length, 2);
  assert.ok(!layout.overflow);
});

test('related pieces: same block, batch siblings, and uncompressed singles', () => {
  // b00001 (pieces 1,3 — non-contiguous like a legacy multi-piece block)
  // and b00002 (piece 5) committed in ONE batch; b00003 (piece 6) separate.
  const pieces = [
    piece(1, 1, null, 100, 100),
    piece(2, 3, 'b00001', 200, 50),
    piece(4, 4, null, 100, 100),
    piece(5, 6, 'b00001', 200, 0),
    piece(7, 7, null, 100, 100),
    piece(8, 9, 'b00002', 300, 90),
    piece(10, 10, 'b00003', 150, 60),
  ];
  const b1 = block('b00001', [1, 3], 140);
  const b2 = block('b00002', [5], 90);
  b1.commit = {
    callId: 'cc1',
    callMessageId: 10,
    resultMessageId: 11,
    batch: [
      { blockId: 'b00001', active: true },
      { blockId: 'b00002', active: true },
    ],
    directReplaced: [],
  };
  const proj = overview(pieces, [b1, b2, block('b00003', [6], 60)]);
  assert.deepEqual([...relatedPieces(proj, 1)].sort(), [1, 3, 5], 'block pieces plus batch sibling pieces');
  assert.deepEqual([...relatedPieces(proj, 3)].sort(), [1, 3, 5], 'same from the other piece');
  assert.deepEqual([...relatedPieces(proj, 0)].sort(), [0], 'uncompressed pieces relate to themselves only');
  assert.deepEqual([...relatedPieces(proj, 6)].sort(), [6], 'a separately committed block is no sibling');
});

test('a fitted layout never draws a rect narrower than MIN', () => {
  // The Tauri minimum-width shape: 34 small pieces inside the 564px
  // track width — k hits the floor, every rect keeps MIN and the
  // layout honestly overflows instead of squeezing.
  const pieces = Array.from({ length: 34 }, (_, i) => piece(1 + i, 1 + i, null, 167, 167));
  const layout = layoutTracks(overview(pieces, []), 564);
  for (const rect of [...layout.upper.rects, ...layout.lower.rects]) {
    assert.ok(rect.width >= MIN, `rect of piece ${rect.piece} narrower than MIN: ${rect.width}`);
  }
  assert.equal(layout.overflow, true);
});

test('summarySplit: a sub-6px kept share merges the whole rect into the summary', () => {
  // Wide rectangle, mostly history bytes with a small kept share: split.
  const split = summarySplit(200, 600, 1000);
  assert.ok(split.summaryW > 0 && split.keptW > 0, 'both shares draw when wide enough');
  assert.ok(Math.abs(split.summaryW + 2 + split.keptW - 200) < 1e-6, 'shares plus seam fill the rectangle');
  // A kept share of 3% of 150px = 4.5px minus the seam: too narrow.
  const thin = summarySplit(150, 970, 1000);
  assert.equal(thin.keptW, 0);
  assert.equal(thin.summaryW, 150, 'the whole rectangle draws as the summary');
  // No non-history bytes at all: the whole rectangle is the summary.
  const pure = summarySplit(150, 1000, 1000);
  assert.equal(pure.keptW, 0);
  assert.equal(pure.summaryW, 150);
  // An empty byte picture degenerates to the full-width summary too.
  const empty = summarySplit(150, 0, 0);
  assert.equal(empty.keptW, 0);
  assert.equal(empty.summaryW, 150);
  // A summary share narrower than 6px also collapses the split.
  const thinSummary = summarySplit(150, 30, 1000);
  assert.equal(thinSummary.keptW, 0);
  assert.equal(thinSummary.summaryW, 150);
});

test('rovingTabIndex: out-of-range positions fall back, never untabbable', () => {
  // The user's arrow-key position is honored while it exists.
  assert.equal(rovingTabIndex(2, 0, 6), 2);
  // A recompression shrinking the pieces invalidates a stale position.
  assert.equal(rovingTabIndex(5, 1, 3), 1, 'stale roving falls back to the first selected');
  assert.equal(rovingTabIndex(3, 0, 3), 0, 'edge overflow falls back too');
  // Negative or null roving uses the fallback directly.
  assert.equal(rovingTabIndex(null, 2, 6), 2);
  assert.equal(rovingTabIndex(-1, 2, 6), 2);
  // A first-selected beyond the shrunken count clamps into range.
  assert.equal(rovingTabIndex(null, 5, 3), 2);
  // An empty piece list stays safe.
  assert.equal(rovingTabIndex(4, 0, 0), 0);
});

test('rectForPiece: upper rect for visible pieces, real lower rect for hidden ones', () => {
  // Piece 1 is fully hidden in the projection: no upper rectangle. Its
  // scroll target must be the LOWER rectangle's own x/width — never the
  // upper track's zero-width insertion point, which sits far left of it
  // here because the compressed piece is narrower than the original.
  const pieces = [
    piece(1, 1, null, 1000, 1000),
    // A compressed-but-visible piece upstream, so the tracks diverge
    // BEFORE the hidden piece: its upper insertion point and its lower
    // rectangle genuinely sit at different x positions.
    piece(2, 2, 'b00000', 1000, 100),
    piece(3, 4, 'b00001', 1000, 0),
    piece(5, 5, null, 100, 100),
  ];
  const layout = layoutTracks(overview(pieces, [block('b00000', [1], 100), block('b00001', [2], 100)]), 800);
  const visible = rectForPiece(layout, 0);
  assert.ok(visible, 'uncompressed piece has a rect');
  assert.equal(visible, layout.upper.rects.find(rect => rect.piece === 0), 'visible pieces resolve to the upper rect');
  const hidden = rectForPiece(layout, 2);
  assert.ok(hidden, 'hidden piece still has a rect — the lower one');
  assert.equal(hidden, layout.lower.rects.find(rect => rect.piece === 2), 'hidden pieces resolve to the lower rect');
  assert.notEqual(hidden.x, layout.upper.positions[2], 'the lower rect x is NOT the upper insertion point');
  assert.ok(hidden.width > 0, 'the lower rect carries real width');
  assert.equal(rectForPiece(layout, 99), undefined, 'out-of-range indexes have no rect');
});

test('pieceOf binary-searches exactly: interiors, boundaries, gaps reject nothing', () => {
  // Pieces partition the canonical sequence contiguously, so every id in
  // range lands in exactly one piece.
  const pieces = [piece(1, 1, null, 10, 10), piece(2, 4, 'b00001', 30, 5), piece(5, 9, null, 50, 50)];
  const proj = overview(pieces, [block('b00001', [1], 5)]);
  assert.equal(pieceOf(proj, 1), 0);
  assert.equal(pieceOf(proj, 2), 1);
  assert.equal(pieceOf(proj, 4), 1, 'end boundary is inside the piece');
  assert.equal(pieceOf(proj, 5), 2, 'the next piece starts right after');
  assert.equal(pieceOf(proj, 9), 2);
  assert.equal(pieceOf(proj, 10), undefined, 'beyond the history there is no piece');
});

// Pure layout math of the context page's two tracks — no JSX, so the
// node tests drive it directly with generated-type fixtures.
//
// Widths: w(t) = MIN + k·t^0.55 for a positive token count, 0 otherwise
// (a fully hidden piece has no upper rectangle). Both tracks share one k,
// solved so the wider track exactly fits the container; when that k drops
// below K_MIN the content overflows and the container scrolls instead of
// squeezing rectangles into noise. A piece width is NEVER a fixed
// function of the block count — adjacent blocks have no gap pieces, the
// summary can be wider than the originals and the upper track can be
// wider or narrower than the lower one.
import type { ContextProjection } from '../../protocol/generated/ContextProjection';
import type { ProjectionPiece } from '../../protocol/generated/ProjectionPiece';

// MIN 14 / GAP 4: pieces of the polished canvas are 44px tall tap
// targets, so the minimum width stays clickable and adjacent pieces
// keep a visible breathing gap instead of fusing into one bar.
export const MIN = 14;
export const GAP = 4;
export const K_MIN = 0.08;

export type Rect = {
  /// Index into ContextProjection.pieces.
  piece: number;
  x: number;
  width: number;
  tokens: number;
};

export type TrackLayout = {
  /// Rectangles of pieces with positive width on this track, in order.
  rects: Rect[];
  /// Positions of EVERY piece (including zero-width ones): the x the
  /// rectangle would start at, used by the connectors between tracks.
  positions: number[];
  width: number;
  k: number;
};

export type TracksLayout = {
  upper: TrackLayout;
  lower: TrackLayout;
  /// The shared horizontal content width — the wider of the two tracks.
  contentWidth: number;
  /// True when K_MIN was hit and the content is wider than the viewport
  /// (the container scrolls).
  overflow: boolean;
};

function layTrack(pieces: ProjectionPiece[], tokens: (piece: ProjectionPiece) => number, k: number): TrackLayout {
  const rects: Rect[] = [];
  const positions: number[] = [];
  let x = 0;
  pieces.forEach((piece, index) => {
    positions.push(x);
    const t = tokens(piece);
    if (t <= 0) return;
    const width = MIN + k * Math.pow(t, 0.55);
    rects.push({ piece: index, x, width, tokens: t });
    x += width + GAP;
  });
  const width = rects.length > 0 ? x - GAP : 0;
  return { rects, positions, width, k };
}

function solveK(pieces: ProjectionPiece[], tokens: (piece: ProjectionPiece) => number, width: number): number {
  const positive = pieces.filter(piece => tokens(piece) > 0);
  if (positive.length === 0) return K_MIN;
  const powered = positive.reduce((sum, piece) => sum + Math.pow(tokens(piece), 0.55), 0);
  const fixed = positive.length * MIN + (positive.length - 1) * GAP;
  if (width <= fixed) return K_MIN;
  return Math.max(K_MIN, (width - fixed) / powered);
}

/// The two tracks of one overview inside a container `width` pixels wide.
/// One shared k: whichever track is denser decides it, the sparser track
/// simply ends shorter — never a forced equal width or a fixed 2N+1 grid.
export function layoutTracks(projection: ContextProjection, width: number): TracksLayout {
  const upperTokens = (piece: ProjectionPiece) => piece.projectedTokens;
  const lowerTokens = (piece: ProjectionPiece) => piece.rawTokens;
  const k = Math.min(
    solveK(projection.pieces, upperTokens, width),
    solveK(projection.pieces, lowerTokens, width),
  );
  const upper = layTrack(projection.pieces, upperTokens, k);
  const lower = layTrack(projection.pieces, lowerTokens, k);
  const contentWidth = Math.max(upper.width, lower.width);
  return {
    upper,
    lower,
    contentWidth,
    // Half a pixel of float noise from the exact-fit solve is not an
    // overflow the user can scroll; anything beyond that is.
    overflow: contentWidth > width + 0.5,
  };
}

/// The width split of a summary-bearing piece's upper rectangle: the
/// summary share follows the history bytes, the rest is kept-verbatim
/// bytes riding at track height with a 2px seam. When there are no
/// non-history bytes, or either share would be narrower than 6px, the
/// split is abandoned entirely — the whole rectangle draws as the
/// summary, because a sub-6px sliver is noise, not information, and the
/// funnel's top edge must always agree with the rectangle's edges.
export function summarySplit(uw: number, historyBytes: number, totalBytes: number): { summaryW: number; keptW: number } {
  const ws = totalBytes > 0 ? (historyBytes / totalBytes) * uw : uw;
  const keptW = uw - ws - 2;
  if (totalBytes - historyBytes > 0 && ws >= 6 && keptW >= 6) return { summaryW: ws, keptW };
  return { summaryW: uw, keptW: 0 };
}

/// The toolbar's roving-tabindex position: the user's arrow-key position
/// while it still exists inside the pieces, otherwise the first selected
/// piece (or the very first one). A recompression shrinking the piece
/// count must never leave every button untabbable.
export function rovingTabIndex(roving: number | null, firstSelected: number, count: number): number {
  if (count <= 0) return 0;
  if (roving !== null && roving >= 0 && roving < count) return roving;
  return Math.min(Math.max(0, firstSelected), count - 1);
}

/// The rectangle a piece ACTUALLY draws on a track: the upper rect when
/// it exists, otherwise the lower one. Scrolling a piece into view must
/// use one real rectangle's x and width — never the zero-width insertion
/// point `upper.positions` of a piece that draws nothing above.
export function rectForPiece(layout: TracksLayout, index: number): Rect | undefined {
  return layout.upper.rects.find(rect => rect.piece === index) ?? layout.lower.rects.find(rect => rect.piece === index);
}

/// Indexes of the pieces linked to `index`: itself, every other piece of
/// the same block entity, and — through the block's commit batch — the
/// pieces of its sibling blocks. Uncompressed pieces relate to themselves
/// only.
export function relatedPieces(projection: ContextProjection, index: number): Set<number> {
  const piece = projection.pieces[index];
  const related = new Set<number>([index]);
  if (!piece?.blockId) return related;
  const block = projection.blocks.find(block => block.blockId === piece.blockId);
  if (!block) return related;
  for (const pieceIndex of block.pieces) related.add(pieceIndex);
  for (const mark of block.commit?.batch ?? []) {
    const sibling = projection.blocks.find(candidate => candidate.blockId === mark.blockId);
    for (const pieceIndex of sibling?.pieces ?? []) related.add(pieceIndex);
  }
  return related;
  // pieces indexes are typed as plain numbers; every access above is
  // bounds-checked through find on the same array.
}

/// The piece holding `messageId`: pieces partition the canonical sequence
/// contiguously, so a binary search on startId lands exactly — a jump never
/// pages blindly through hundreds of messages.
export function pieceOf(projection: ContextProjection, messageId: number): number | undefined {
  let lo = 0;
  let hi = projection.pieces.length - 1;
  let answer: number | undefined;
  while (lo <= hi) {
    const mid = (lo + hi) >> 1;
    const piece = projection.pieces[mid];
    if (piece && piece.startId <= messageId) {
      answer = mid;
      lo = mid + 1;
    } else {
      hi = mid - 1;
    }
  }
  if (answer === undefined) return undefined;
  const found = projection.pieces[answer];
  return found && found.endId >= messageId ? answer : undefined;
}

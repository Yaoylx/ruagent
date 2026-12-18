// The projection canvas: one integrated SVG holding the recessed window
// plate, the upper track (what the next request carries), the 120px
// light bands flowing down to the lower track (the canonical history),
// plus the legend and the keyboard-first piece toolbar underneath.
//
// Widths stay the layout's honest sub-linear token map — adjacent pieces
// sit GAP apart, a summary wider than its originals stretches the upper
// track, and narrow windows scroll horizontally behind a fade mask
// instead of squeezing. Colors are real class bytes tinted over the
// panel; the only solid block on the canvas is the summary itself.
// Theme differences ride the --cp-* CSS variables of tokens.css — the
// same cascade as every other token (media query for the system
// follower, the root dark/light classes for the pins) — never a JS
// appearance hook, which has no server snapshot and would crash SSR.
import { useEffect, useId, useMemo, useRef, useState } from 'react';
import type { ContextProjection } from '../../protocol/generated/ContextProjection';
import type { ProjectionPiece } from '../../protocol/generated/ProjectionPiece';
import type { ProjectionBlock } from '../../protocol/generated/ProjectionBlock';
import type { ClassBytes } from '../../protocol/generated/ClassBytes';
import type { ItemsScope } from '../../protocol/generated/ItemsScope';
import { cx } from '../common/ui';
import { tokenCount } from '../inspector/context_render';
import { layoutTracks, rectForPiece, relatedPieces, rovingTabIndex, summarySplit } from './layout';
import { t, useT } from '../../l10n/t';

const PAD_X = 16; // horizontal inset of both tracks inside the svg
const LABEL_Y = 22; // baseline of the upper-track label 投影历史
const UPPER_Y = 34; // upper track top; its bottom is 78
const TRACK_H = 44;
const SUMMARY_OUT = 4; // the summary block bulges 4px above and below
const WIN_H = 94; // window plate y 0..94, radius 14
const LOWER_Y = 198; // lower track top = the bands' bottom edge
const LOWER_LABEL_Y = 262; // baseline of the lower-track label 原始历史
const SVG_H = 272;
const DIM = 0.28;
// The funnel of a summary-bearing piece starts at 78 — not at the
// summary block's own bottom edge 82 — so the summary rectangle covers
// the funnel's top 4px and meets the kept-verbatim strip flush.
const BAND_TOP = 78;
const BAND_BOTTOM = 198;
const STUB_TOP = 166;

const radius = (w: number) => Math.min(7, Math.max(3, w / 4));
const fits = (text: string, w: number) => w >= 16 + 6.6 * text.length;

export type PieceSelection = { scope: ItemsScope; pieceBlockId: string | null };

function sameSelection(a: PieceSelection | undefined, pieceIndex: number, projection: ContextProjection): boolean {
  if (!a) return false;
  const piece = projection.pieces[pieceIndex];
  if (!piece) return false;
  if (a.scope.kind === 'block') return piece.blockId === a.scope.blockId;
  return a.scope.startId === piece.startId && a.scope.endId === piece.endId;
}

export function pieceLabel(piece: ProjectionPiece): string {
  // The refs come from the projection itself; a single-message piece
  // must not synthesize its ref from the id — refs are content keys, and
  // history-shaped ids do not always map to the same padded string.
  return piece.startId === piece.endId ? piece.startRef : `${piece.startRef}–${piece.endRef}`;
}

/// The class with the largest byte share — the key behind a piece's
/// inner edge stroke and its uncompressed chip dot.
function dominantKey(classes: ClassBytes[]): string | null {
  let best: string | null = null;
  let bytes = 0;
  for (const entry of classes) {
    if (entry.bytes > bytes) {
      bytes = entry.bytes;
      best = entry.key;
    }
  }
  return best;
}

/// The hover text shared by the SVG <title> and the toolbar's title
/// attribute — one function, one wording.
export function pieceTitle(piece: ProjectionPiece, block: Pick<ProjectionBlock, 'topic'> | undefined): string {
  const lines: string[] = [];
  if (piece.blockId) {
    lines.push(`${pieceLabel(piece)} ${block ? `${piece.blockId}「${block.topic}」` : piece.blockId}`);
    let line = t("原始约 {{v0}} → 投影约 {{v1}} tokens", { v0: tokenCount(piece.rawTokens), v1: tokenCount(piece.projectedTokens) });
    if (piece.hasSummary) line += t('，承载摘要');
    if (piece.projectedTokens === 0) line += t('，投影中隐藏');
    lines.push(line);
  } else {
    lines.push(pieceLabel(piece));
    lines.push(t("约 {{v0}} tokens", { v0: tokenCount(piece.rawTokens) }));
  }
  if (piece.protected.length > 0) {
    const reasons = piece.protected.flatMap(entry => entry.reasons);
    lines.push(t("受保护：{{v0}}", { v0: reasons.join('；') }));
  }
  if (piece.pendingCalls > 0) lines.push(t("{{v0}} 个调用进行中", { v0: piece.pendingCalls }));
  return lines.join('\n');
}

const band = (tl: number, tr: number, bl: number, br: number, yT: number, yB: number) => {
  const yM = (yT + yB) / 2;
  return `M${tl},${yT} C${tl},${yM} ${bl},${yM} ${bl},${yB} L${br},${yB} C${br},${yM} ${tr},${yM} ${tr},${yT} Z`;
};

/// Byte-proportional class segments of one tinted rectangle: zero seams,
/// clipped to the piece radius by the caller's clipPath. Every segment
/// after the first starts exactly where the previous one ended; the last
/// one extends to the rectangle's edge so float noise never shows a gap.
function Segments({ x, y, w, h, classes }: { x: number; y: number; w: number; h: number; classes: ClassBytes[] }) {
  useT();
  const positive = classes.filter(entry => entry.bytes > 0);
  const total = positive.reduce((sum, entry) => sum + entry.bytes, 0);
  let offset = 0;
  return (
    <>
      {positive.map((entry, index) => {
        const width = index === positive.length - 1 ? w - offset : (entry.bytes / total) * w;
        const rect = (
          <rect key={entry.key} x={x + offset} y={y} width={Math.max(0, width)} height={h} style={{ fill: `color-mix(in srgb, var(--ds-map-${entry.key}) var(--cp-tint), var(--ds-panel))` }} />
        );
        offset += width;
        return rect;
      })}
    </>
  );
}

function scrollEdges(node: HTMLDivElement): { atStart: boolean; atEnd: boolean } {
  return {
    atStart: node.scrollLeft <= 1,
    atEnd: node.scrollLeft + node.clientWidth >= node.scrollWidth - 1,
  };
}

/// The canvas, legend and piece toolbar. A zero-width measurement (SSR,
/// first mount) renders only the scroller shell — the legend and toolbar
/// are plain DOM and render regardless.
export function Tracks({
  projection,
  selected,
  onSelectPiece,
}: {
  projection: ContextProjection;
  selected?: PieceSelection;
  onSelectPiece: (pieceIndex: number) => void;
}) {
  useT();
  const uid = useId().replace(/[^a-zA-Z0-9]/g, '');
  const scrollerRef = useRef<HTMLDivElement>(null);
  const toolbarRef = useRef<HTMLDivElement>(null);
  const [viewport, setViewport] = useState(0);
  const [hovered, setHovered] = useState<number | null>(null);
  const [focusedChip, setFocusedChip] = useState<number | null>(null);
  const [roving, setRoving] = useState<number | null>(null);
  const [edges, setEdges] = useState({ atStart: true, atEnd: true });
  // The canvas focus ring belongs to KEYBOARD focus only. Chromium's
  // :focus-visible matches even programmatic focus after a mouse click
  // whenever no keyboard-evident element was focused before — so the
  // input modality is tracked explicitly instead: keydown is keyboard,
  // pointerdown is not. Capture phase, so the modality is already set
  // when the resulting focus event reaches the toolbar button.
  const modality = useRef<'keyboard' | 'pointer'>('pointer');
  useEffect(() => {
    const toKeyboard = () => {
      modality.current = 'keyboard';
    };
    const toPointer = () => {
      modality.current = 'pointer';
    };
    window.addEventListener('keydown', toKeyboard, true);
    window.addEventListener('pointerdown', toPointer, true);
    return () => {
      window.removeEventListener('keydown', toKeyboard, true);
      window.removeEventListener('pointerdown', toPointer, true);
    };
  }, []);

  useEffect(() => {
    const node = scrollerRef.current;
    if (!node) return;
    // clientWidth, not contentRect: the layout width must be the exact
    // box the svg will scroll inside, and the overflow flag must agree
    // with the DOM's own scrollWidth > clientWidth comparison.
    const measure = () => {
      setViewport(node.clientWidth);
      setEdges(scrollEdges(node));
    };
    const observer = new ResizeObserver(measure);
    observer.observe(node);
    measure();
    return () => observer.disconnect();
  }, []);

  // The layout object must be referentially stable across renders that
  // do not change its inputs: the scroll-into-view effect depends on it,
  // and an unstable reference would re-run that effect after every
  // onScroll state update — yanking the user's manual horizontal scroll
  // back to the selection.
  const layout = useMemo(() => (viewport > 0 ? layoutTracks(projection, viewport - 2 * PAD_X - 1) : null), [projection, viewport]);
  const svgWidth = layout ? Math.max(viewport, Math.ceil(layout.contentWidth + 2 * PAD_X)) : 0;
  const overflow = layout !== null && svgWidth > viewport + 1;

  // Content changes do not resize the scroller, so the edge fade
  // re-syncs whenever the content width or the viewport itself changes;
  // scrolling syncs through onScroll.
  useEffect(() => {
    const node = scrollerRef.current;
    if (!node) return;
    const next = scrollEdges(node);
    setEdges(prev => (prev.atStart === next.atStart && prev.atEnd === next.atEnd ? prev : next));
  }, [svgWidth, viewport]);

  const selectedIndex = projection.pieces.findIndex((_, index) => sameSelection(selected, index, projection));

  // Hover wins, then the keyboard-focused chip, then the selection:
  // everything in `hot` glows, everything else drops to DIM opacity.
  const active = hovered ?? focusedChip;
  let hot: Set<number> | null = null;
  if (active !== null) {
    hot = relatedPieces(projection, active);
  } else if (selectedIndex >= 0) {
    const union = new Set<number>();
    projection.pieces.forEach((_, index) => {
      if (!sameSelection(selected, index, projection)) return;
      for (const member of relatedPieces(projection, index)) union.add(member);
    });
    if (union.size > 0) hot = union;
  }
  const dimmed = (index: number) => hot !== null && !hot.has(index);

  // A selection change or a newly focused chip scrolls its rectangle
  // into the viewport — instantaneous, never an animation.
  const selectionKey = JSON.stringify(selected?.scope ?? null);
  useEffect(() => {
    const node = scrollerRef.current;
    if (!node || !layout) return;
    const target = focusedChip ?? (selectedIndex >= 0 ? selectedIndex : null);
    if (target === null) return;
    // One real rectangle, one coordinate pair: a fully hidden piece has
    // no upper rect, so its visibility is the LOWER rectangle's — never
    // the upper track's zero-width insertion point.
    const rect = rectForPiece(layout, target);
    if (!rect) return;
    const x = PAD_X + rect.x;
    const width = rect.width;
    const viewLeft = node.scrollLeft;
    const viewRight = viewLeft + node.clientWidth;
    if (x >= viewLeft && x + width <= viewRight) return;
    node.scrollTo({ left: Math.max(0, x - 48) });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [selectionKey, focusedChip, layout]);

  const firstSelected = selectedIndex >= 0 ? selectedIndex : 0;
  // A recompression can shrink the piece count underneath a roving
  // position the user arrow-keyed to earlier — out-of-range roving must
  // fall back, or every button becomes untabbable.
  const rovingIndex = rovingTabIndex(roving, firstSelected, projection.pieces.length);
  const hasCompressed = projection.pieces.some(piece => piece.blockId !== null);

  const mask = overflow
    ? `linear-gradient(to right, ${edges.atStart ? '#000' : 'transparent'} 0, #000 24px, #000 calc(100% - 24px), ${edges.atEnd ? '#000' : 'transparent'} 100%)`
    : undefined;

  const pieceBlock = (piece: ProjectionPiece) =>
    piece.blockId ? projection.blocks.find(candidate => candidate.blockId === piece.blockId) : undefined;

  // ---- per-piece band geometry ----
  const bands: { index: number; d: string; gradient: string; dimmed: boolean }[] = [];
  if (layout) {
    projection.pieces.forEach((piece, index) => {
      if (!piece) return;
      const upper = layout.upper.rects.find(rect => rect.piece === index);
      const lower = layout.lower.rects.find(rect => rect.piece === index);
      if (!lower) return;
      const lx = PAD_X + lower.x;
      const lr = lx + lower.width;
      const ux = upper ? PAD_X + upper.x : null;
      const ur = upper ? PAD_X + upper.x + upper.width : null;
      if (!piece.blockId) {
        if (ux === null || ur === null) return;
        bands.push({ index, d: band(ux, ur, lx, lr, BAND_TOP, BAND_BOTTOM), gradient: hot?.has(index) ? 'band-hot' : 'band', dimmed: dimmed(index) });
      } else if (piece.hasSummary) {
        if (ux === null || ur === null) return;
        bands.push({ index, d: band(ux, ur, lx, lr, BAND_TOP, BAND_BOTTOM), gradient: hot?.has(index) ? 'funnel-hot' : 'funnel', dimmed: dimmed(index) });
      } else if (piece.projectedTokens > 0) {
        if (ux === null || ur === null) return;
        // The soft funnel has no dedicated hot stops of its own; the
        // highlighted form reuses the stronger summary-funnel stops.
        bands.push({ index, d: band(ux, ur, lx, lr, BAND_TOP, BAND_BOTTOM), gradient: hot?.has(index) ? 'funnel-hot' : 'funnel-soft', dimmed: dimmed(index) });
      } else {
        // Fully hidden pieces draw no line across the gap — only the
        // stub of a shadow sitting on the lower rectangle.
        const inset = 0.18 * lower.width;
        bands.push({ index, d: band(lx + inset, lr - inset, lx, lr, STUB_TOP, BAND_BOTTOM), gradient: 'stub', dimmed: dimmed(index) });
      }
    });
  }

  const interaction = (index: number) => ({
    onMouseEnter: () => setHovered(index),
    onMouseLeave: () => setHovered(null),
    onClick: () => {
      // SVG elements cannot take keyboard focus: after a canvas click
      // document.activeElement is BODY, and the overlay's layered Esc
      // (which requires the focus inside the dialog) would be dead.
      // Hand the focus to this piece's toolbar button — mouse input
      // does not match :focus-visible there, so no keyboard ring
      // appears, but Esc unwinds detail then page immediately.
      setRoving(index);
      toolbarRef.current?.querySelectorAll('button')[index]?.focus({ preventScroll: true });
      onSelectPiece(index);
    },
  });

  // One tinted rectangle with its clipPath, inner edge stroke and the
  // optional hot emphasis ring. `edge` picks the stroke mix: dominant
  // class color for plain pieces, history for anything inside a block.
  const tintedRect = (
    key: string,
    clipId: string,
    x: number,
    y: number,
    w: number,
    h: number,
    classes: ClassBytes[],
    historyEdge: boolean,
    showHot: boolean,
  ) => {
    const r = radius(w);
    const total = classes.reduce((sum, entry) => sum + entry.bytes, 0);
    const key0 = dominantKey(classes);
    const edge = historyEdge
      ? 'color-mix(in srgb, var(--ds-map-history) 55%, transparent)'
      : key0
        ? `color-mix(in srgb, var(--ds-map-${key0}) var(--cp-edge), transparent)`
        : 'var(--ds-line-strong)';
    return (
      <g key={key}>
        <clipPath id={clipId}>
          <rect x={x} y={y} width={w} height={h} rx={r} />
        </clipPath>
        {total > 0 ? (
          <g clipPath={`url(#${clipId})`}>
            <Segments x={x} y={y} w={w} h={h} classes={classes} />
          </g>
        ) : (
          <rect x={x} y={y} width={w} height={h} rx={r} style={{ fill: 'var(--ds-tile-active)' }} />
        )}
        <rect
          x={x + 0.5}
          y={y + 0.5}
          width={Math.max(0, w - 1)}
          height={Math.max(0, h - 1)}
          rx={Math.max(0, r - 0.5)}
          fill="none"
          style={{ stroke: total > 0 ? edge : 'var(--ds-line-strong)' }}
          strokeWidth={1}
        />
        {showHot && (
          <rect
            x={x + 0.5}
            y={y + 0.5}
            width={Math.max(0, w - 1)}
            height={Math.max(0, h - 1)}
            rx={Math.max(0, r - 0.5)}
            fill="none"
            style={{ stroke: 'color-mix(in srgb, var(--ds-ink) 40%, transparent)' }}
            strokeWidth={1}
          />
        )}
      </g>
    );
  };

  const selectionRing = (x: number, y: number, w: number, h: number) => {
    const r = radius(w) + 2.75;
    return (
      <rect
        x={x - 2.75}
        y={y - 2.75}
        width={w + 5.5}
        height={h + 5.5}
        rx={r}
        fill="none"
        style={{ stroke: 'var(--ds-ink)' }}
        strokeWidth={1.5}
      />
    );
  };

  const focusRing = (x: number, y: number, w: number, h: number) => {
    const r = radius(w) + 4.5;
    return (
      <rect
        x={x - 4.5}
        y={y - 4.5}
        width={w + 9}
        height={h + 9}
        rx={r}
        fill="none"
        style={{ stroke: 'color-mix(in oklab, var(--ds-focus) 45%, transparent)' }}
        strokeWidth={2}
      />
    );
  };

  const markers = (piece: ProjectionPiece, x: number, y: number, w: number) => {
    if (w < 20) return null;
    const marks = [];
    const hasProtected = piece.protected.length > 0;
    const hasPending = piece.pendingCalls > 0;
    const cx0 = x + w - 8;
    if (hasProtected) {
      marks.push(<circle key="p" cx={cx0} cy={y + 8} r={2.5} style={{ fill: 'var(--ds-ink-2)' }} />);
    }
    if (hasPending) {
      marks.push(
        <circle key="c" cx={hasProtected ? cx0 - 8 : cx0} cy={y + 8} r={2.5} fill="none" style={{ stroke: 'var(--ds-ink-3)' }} strokeWidth={1.25} />,
      );
    }
    return marks;
  };

  return (
    <div className="mt-6">
      <div
        ref={scrollerRef}
        role="img"
        aria-label={t("投影画布")}
        data-overflow={overflow ? 'true' : 'false'}
        className="scroll overflow-x-auto overflow-y-hidden"
        style={{ maskImage: mask, WebkitMaskImage: mask }}
        onScroll={() => setEdges(prev => {
          const node = scrollerRef.current;
          if (!node) return prev;
          const next = scrollEdges(node);
          return prev.atStart === next.atStart && prev.atEnd === next.atEnd ? prev : next;
        })}
      >
        {layout && (
          <svg width={svgWidth} height={SVG_H} className="block">
            <defs>
              <linearGradient id={`${uid}-band`} gradientUnits="userSpaceOnUse" x1={0} x2={0} y1={BAND_TOP} y2={BAND_BOTTOM}>
                <stop offset={0} style={{ stopColor: 'var(--ds-ink)', stopOpacity: 'var(--cp-band-end)' }} />
                <stop offset={0.5} style={{ stopColor: 'var(--ds-ink)', stopOpacity: 'var(--cp-band-mid)' }} />
                <stop offset={1} style={{ stopColor: 'var(--ds-ink)', stopOpacity: 'var(--cp-band-end)' }} />
              </linearGradient>
              <linearGradient id={`${uid}-band-hot`} gradientUnits="userSpaceOnUse" x1={0} x2={0} y1={BAND_TOP} y2={BAND_BOTTOM}>
                <stop offset={0} style={{ stopColor: 'var(--ds-ink)', stopOpacity: 'var(--cp-band-hot-end)' }} />
                <stop offset={0.5} style={{ stopColor: 'var(--ds-ink)', stopOpacity: 'var(--cp-band-hot-mid)' }} />
                <stop offset={1} style={{ stopColor: 'var(--ds-ink)', stopOpacity: 'var(--cp-band-hot-end)' }} />
              </linearGradient>
              <linearGradient id={`${uid}-funnel`} gradientUnits="userSpaceOnUse" x1={0} x2={0} y1={BAND_TOP} y2={BAND_BOTTOM}>
                <stop offset={0} style={{ stopColor: 'var(--ds-map-history)', stopOpacity: 'var(--cp-funnel-top)' }} />
                <stop offset={1} style={{ stopColor: 'var(--ds-map-history)', stopOpacity: 'var(--cp-funnel-bottom)' }} />
              </linearGradient>
              <linearGradient id={`${uid}-funnel-hot`} gradientUnits="userSpaceOnUse" x1={0} x2={0} y1={BAND_TOP} y2={BAND_BOTTOM}>
                <stop offset={0} style={{ stopColor: 'var(--ds-map-history)', stopOpacity: 'var(--cp-funnel-hot-top)' }} />
                <stop offset={1} style={{ stopColor: 'var(--ds-map-history)', stopOpacity: 'var(--cp-funnel-hot-bottom)' }} />
              </linearGradient>
              <linearGradient id={`${uid}-funnel-soft`} gradientUnits="userSpaceOnUse" x1={0} x2={0} y1={BAND_TOP} y2={BAND_BOTTOM}>
                <stop offset={0} style={{ stopColor: 'var(--ds-map-history)', stopOpacity: 'var(--cp-soft-top)' }} />
                <stop offset={1} style={{ stopColor: 'var(--ds-map-history)', stopOpacity: 'var(--cp-soft-bottom)' }} />
              </linearGradient>
              <linearGradient id={`${uid}-stub`} gradientUnits="userSpaceOnUse" x1={0} x2={0} y1={STUB_TOP} y2={BAND_BOTTOM}>
                <stop offset={0} style={{ stopColor: 'var(--ds-map-history)', stopOpacity: 0 }} />
                <stop offset={1} style={{ stopColor: 'var(--ds-map-history)', stopOpacity: 'var(--cp-stub)' }} />
              </linearGradient>
            </defs>

            {/* the recessed window plate behind the upper track */}
            <rect x={0} y={0} width={svgWidth} height={WIN_H} rx={14} style={{ fill: 'var(--ds-sidebar)' }} />
            <text x={PAD_X} y={LABEL_Y} fontSize={12} fontWeight={500} style={{ fill: 'var(--ds-ink-3)', pointerEvents: 'none' }}>
              {t("投影历史")}
            </text>

            {/* the light bands, underneath the pieces themselves */}
            {bands.map(entry => (
              <path
                key={entry.index}
                d={entry.d}
                fill={`url(#${uid}-${entry.gradient})`}
                style={{ opacity: entry.dimmed ? DIM : undefined, transition: 'opacity 120ms ease', cursor: 'default' }}
                {...interaction(entry.index)}
              >
                <title>{pieceTitle(projection.pieces[entry.index]!, pieceBlock(projection.pieces[entry.index]!))}</title>
              </path>
            ))}

            {/* upper track pieces */}
            {projection.pieces.map((piece, index) => {
              if (!piece) return null;
              const upper = layout.upper.rects.find(rect => rect.piece === index);
              if (!upper) return null;
              const block = pieceBlock(piece);
              const ux = PAD_X + upper.x;
              const uw = upper.width;
              const classes = piece.projectedClasses;
              const totalBytes = classes.reduce((sum, entry) => sum + entry.bytes, 0);
              const isSelected = sameSelection(selected, index, projection);
              const isHot = hot?.has(index) === true;
              const opacity = dimmed(index) ? DIM : undefined;
              const transition = 'opacity 120ms ease';
              const label = pieceLabel(piece);
              const shapes = [];
              if (piece.hasSummary) {
                const historyBytes = classes.filter(entry => entry.key === 'history').reduce((sum, entry) => sum + entry.bytes, 0);
                const kept = classes.filter(entry => entry.key !== 'history' && entry.bytes > 0);
                // A kept share narrower than 6px is never drawn on its
                // own: the whole rectangle then belongs to the summary,
                // so the funnel top edge and the rectangle always agree.
                const split = summarySplit(uw, historyBytes, totalBytes);
                const splitKept = split.keptW > 0;
                const summaryW = split.summaryW;
                const keptW = split.keptW;
                // The summary block: the canvas's only solid rectangle,
                // bulging SUMMARY_OUT above and below the track.
                shapes.push(
                  <g key="summary">
                    <rect x={ux} y={UPPER_Y - SUMMARY_OUT} width={summaryW} height={TRACK_H + 2 * SUMMARY_OUT} rx={radius(summaryW)} style={{ fill: 'var(--ds-map-history)' }} />
                    {isHot && (
                      <rect
                        x={ux + 0.5}
                        y={UPPER_Y - SUMMARY_OUT + 0.5}
                        width={Math.max(0, summaryW - 1)}
                        height={Math.max(0, TRACK_H + 2 * SUMMARY_OUT - 1)}
                        rx={Math.max(0, radius(summaryW) - 0.5)}
                        fill="none"
                        style={{ stroke: 'color-mix(in srgb, var(--ds-ink) 40%, transparent)' }}
                        strokeWidth={1}
                      />
                    )}
                    {fits(piece.blockId ?? '', summaryW) && (
                      <text x={ux + 9} y={60} fontSize={11} fontWeight={500} style={{ fill: 'var(--ds-bg)', pointerEvents: 'none', fontVariantNumeric: 'tabular-nums' }}>
                        {piece.blockId}
                      </text>
                    )}
                  </g>,
                );
                if (splitKept) {
                  // Kept verbatim bytes ride at track height right of the
                  // summary, tinted by their own classes, edged in history.
                  shapes.push(tintedRect('kept', `${uid}-u${index}k`, ux + summaryW + 2, UPPER_Y, keptW, TRACK_H, kept, true, isHot));
                  if (fits(label, keptW)) {
                    const dom = dominantKey(kept);
                    shapes.push(
                      <text key="kept-label" x={ux + summaryW + 2 + 9} y={60} fontSize={11} style={{ fill: dom ? `color-mix(in srgb, var(--ds-map-${dom}) 50%, var(--ds-ink))` : 'var(--ds-ink-3)', pointerEvents: 'none', fontVariantNumeric: 'tabular-nums' }}>
                        {label}
                      </text>,
                    );
                  }
                }
              } else {
                shapes.push(tintedRect('piece', `${uid}-u${index}`, ux, UPPER_Y, uw, TRACK_H, classes, piece.blockId !== null, isHot));
                if (fits(label, uw)) {
                  const dom = dominantKey(classes);
                  shapes.push(
                    <text key="label" x={ux + 9} y={60} fontSize={11} style={{ fill: dom ? `color-mix(in srgb, var(--ds-map-${dom}) 50%, var(--ds-ink))` : 'var(--ds-ink-3)', pointerEvents: 'none', fontVariantNumeric: 'tabular-nums' }}>
                      {label}
                    </text>,
                  );
                }
              }
              return (
                <g key={index} style={{ opacity, transition, cursor: 'default' }} {...interaction(index)}>
                  <title>{pieceTitle(piece, block)}</title>
                  {shapes}
                  {markers(piece, ux, UPPER_Y, uw)}
                  {isSelected &&
                    (piece.hasSummary
                      ? selectionRing(ux, UPPER_Y - SUMMARY_OUT, uw, TRACK_H + 2 * SUMMARY_OUT)
                      : selectionRing(ux, UPPER_Y, uw, TRACK_H))}
                  {focusedChip === index &&
                    (piece.hasSummary
                      ? focusRing(ux, UPPER_Y - SUMMARY_OUT, uw, TRACK_H + 2 * SUMMARY_OUT)
                      : focusRing(ux, UPPER_Y, uw, TRACK_H))}
                </g>
              );
            })}

            {/* lower track pieces */}
            {projection.pieces.map((piece, index) => {
              if (!piece) return null;
              const lower = layout.lower.rects.find(rect => rect.piece === index);
              if (!lower) return null;
              const upper = layout.upper.rects.find(rect => rect.piece === index);
              const block = pieceBlock(piece);
              const lx = PAD_X + lower.x;
              const lw = lower.width;
              const compressed = piece.blockId !== null;
              const isSelected = sameSelection(selected, index, projection);
              const isHot = hot?.has(index) === true;
              const opacity = dimmed(index) ? DIM : undefined;
              const transition = 'opacity 120ms ease';
              const label = pieceLabel(piece);
              return (
                <g key={index} style={{ opacity, transition, cursor: 'default' }} {...interaction(index)}>
                  <title>{pieceTitle(piece, block)}</title>
                  {compressed ? (
                    <>
                      {/* The collapsed original keeps its own class tints
                          inside a faded group; the dashed outline sits
                          OUTSIDE that group and stays fully opaque — the
                          piece reads as retracted but still present. */}
                      <g style={{ opacity: 'var(--cp-collapsed)' }}>
                        {tintedRect('piece', `${uid}-l${index}`, lx, LOWER_Y, lw, TRACK_H, piece.rawClasses, false, isHot)}
                      </g>
                      <rect
                        x={lx + 0.5}
                        y={LOWER_Y + 0.5}
                        width={Math.max(0, lw - 1)}
                        height={Math.max(0, TRACK_H - 1)}
                        rx={Math.max(0, radius(lw) - 0.5)}
                        fill="none"
                        style={{ stroke: 'var(--ds-ink-4)' }}
                        strokeWidth={1}
                        strokeDasharray="3 3"
                      />
                      {fits(label, lw) && (
                        <text x={lx + 9} y={224} fontSize={11} style={{ fill: 'var(--ds-ink-3)', pointerEvents: 'none', fontVariantNumeric: 'tabular-nums' }}>
                          {label}
                        </text>
                      )}
                    </>
                  ) : (
                    tintedRect('piece', `${uid}-l${index}`, lx, LOWER_Y, lw, TRACK_H, piece.rawClasses, false, isHot)
                  )}
                  {!upper && markers(piece, lx, LOWER_Y, lw)}
                  {isSelected && selectionRing(lx, LOWER_Y, lw, TRACK_H)}
                  {focusedChip === index && focusRing(lx, LOWER_Y, lw, TRACK_H)}
                </g>
              );
            })}

            <text x={PAD_X} y={LOWER_LABEL_Y} fontSize={12} fontWeight={500} style={{ fill: 'var(--ds-ink-3)', pointerEvents: 'none' }}>
              {t("原始历史")}
            </text>
          </svg>
        )}
      </div>

      {/* legend */}
      {projection.classes.length > 0 && (
        <div className="mt-3 flex flex-wrap items-center gap-x-4 gap-y-1 px-1 text-xs text-ink-3">
          {projection.classes.map(entry => (
            <span key={entry.key} className="inline-flex items-center gap-1.5">
              <i className="inline-block size-2 rounded-full" style={{ background: `var(--ds-map-${entry.key})` }} />
              {entry.label}
            </span>
          ))}
          {hasCompressed && (
            <span className="inline-flex items-center gap-1.5">
              <i className="inline-block h-2 w-3.5 rounded-[2px] border border-dashed border-ink-4" />
              {t("已收起原文")}
            </span>
          )}
        </div>
      )}

      {/* the piece toolbar: the keyboard entry point of the canvas */}
      <div ref={toolbarRef} role="toolbar" aria-label={t("片段")} className="scroll mt-4 flex items-center gap-1 overflow-x-auto pb-1">
        <span aria-hidden className="me-1 shrink-0 text-xs text-ink-4">{t("片段")}</span>
        {projection.pieces.map((piece, index) => {
          if (!piece) return null;
          const block = pieceBlock(piece);
          const isSelected = sameSelection(selected, index, projection);
          const compressed = piece.blockId !== null;
          const dom = dominantKey(piece.rawClasses);
          const dot = compressed
            ? piece.projectedTokens > 0
              ? { background: 'var(--ds-map-history)' }
              : { boxShadow: 'inset 0 0 0 1.5px var(--ds-map-history)' }
            : { background: dom ? `var(--ds-map-${dom})` : 'var(--ds-ink-3)' };
          return (
            <button
              key={index}
              type="button"
              title={pieceTitle(piece, block)}
              aria-pressed={isSelected}
              tabIndex={rovingIndex === index ? 0 : -1}
              className={cx(
                'inline-flex h-7 shrink-0 items-center gap-1.5 rounded-2xs px-2 text-xs tabular-nums transition-colors',
                isSelected ? 'bg-tile-active text-ink' : 'text-ink-3 hover:bg-tile-hover hover:text-ink',
              )}
              onClick={() => onSelectPiece(index)}
              onFocus={() => {
                // Mouse-routed focus (clicking the canvas or the chip
                // itself) never paints the keyboard ring on top of the
                // selection ring; keyboard focus always does. Blur is
                // what clears.
                if (modality.current === 'keyboard') {
                  setFocusedChip(index);
                }
              }}
              onBlur={() => setFocusedChip(prev => (prev === index ? null : prev))}
              onMouseEnter={() => setHovered(index)}
              onMouseLeave={() => setHovered(null)}
              onKeyDown={event => {
                const count = projection.pieces.length;
                let target: number | null = null;
                if (event.key === 'ArrowLeft') target = Math.max(0, index - 1);
                else if (event.key === 'ArrowRight') target = Math.min(count - 1, index + 1);
                else if (event.key === 'Home') target = 0;
                else if (event.key === 'End') target = count - 1;
                if (target === null) return;
                event.preventDefault();
                setRoving(target);
                // Keyboard movement is keyboard focus by definition —
                // never rely on the browser's :focus-visible heuristic
                // alone for the ring and the scroll-into-view.
                setFocusedChip(target);
                const bar = toolbarRef.current;
                const chip = bar?.querySelectorAll('button')[target];
                // preventScroll keeps the outer page from jumping — but
                // it also leaves the overflowing toolbar itself
                // unscrolled, so the bar scrolls horizontally on its
                // own, just enough to reveal the focused chip fully.
                chip?.focus({ preventScroll: true });
                if (bar && chip) {
                  const barRect = bar.getBoundingClientRect();
                  const chipRect = chip.getBoundingClientRect();
                  if (chipRect.left < barRect.left) {
                    bar.scrollTo({ left: bar.scrollLeft - (barRect.left - chipRect.left) });
                  } else if (chipRect.right > barRect.right) {
                    bar.scrollTo({ left: bar.scrollLeft + (chipRect.right - barRect.right) });
                  }
                }
              }}
            >
              <i className="inline-block size-2 shrink-0 rounded-full" style={dot} />
              {pieceLabel(piece)}
            </button>
          );
        })}
      </div>
    </div>
  );
}

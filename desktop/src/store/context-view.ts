// The context projection page's per-session view state. One overview at a
// time; selections, pages and details are only ever displayed at the
// revision they were read at. Late responses are dropped by ticket, epoch,
// revision and selection keys — never applied. Cross-revision updates are
// double-buffered: the new overview and the re-read page swap in together,
// so the user never watches a half-updated pair of tracks.
//
// The store itself is pure state transitions; the RPC side effects live in
// kernel/actions.ts. Tests drive the transitions directly.
import { create } from 'zustand';
import type { ContextProjection } from '../protocol/generated/ContextProjection';
import type { ContextProjectionItemsResult } from '../protocol/generated/ContextProjectionItemsResult';
import type { ItemsCursor } from '../protocol/generated/ItemsCursor';
import type { ItemsRequest } from '../protocol/generated/ItemsRequest';
import type { ItemsScope } from '../protocol/generated/ItemsScope';
import type { ProjectionItem } from '../protocol/generated/ProjectionItem';

export type ViewError =
  /// JSON-RPC -32601: an older kernel without these methods.
  | { kind: 'unsupported'; message: string }
  /// SESSION_NOT_HOSTED: the page reads hosted sessions only.
  | { kind: 'notHosted'; message: string }
  | { kind: 'error'; message: string };

export type PageState = {
  revision: string;
  scopeKey: string;
  cursorKey: string;
  items: ProjectionItem[];
  hasBefore: boolean;
  hasAfter: boolean;
};

export type DetailState = {
  revision: string;
  key: string;
  result: Extract<ContextProjectionItemsResult, { kind: 'rows' }> | Extract<ContextProjectionItemsResult, { kind: 'summary' }>;
};

export type Selection = {
  scope: ItemsScope;
  cursor: ItemsCursor;
  /// The covering block of the piece the selection was made on (null for
  /// an uncompressed piece, absent for a block scope): cross-revision
  /// survival compares it, so an undo-and-recompress collision on the
  /// same bounds never counts as the same selection.
  pieceBlockId?: string | null;
  /// The message a jump targeted: the page scrolls it into view and
  /// highlights it once the items arrive. Plain navigation drops it.
  focusMessageId?: number;
};
export type DetailTarget = { key: string; request: ItemsRequest };

export type SessionContextView = {
  /// The attach epoch every request was issued against; a mismatch drops
  /// the response even when tickets match (re-attach means a new host).
  epoch: string | null;
  overview: {
    loading: boolean;
    dirty: boolean;
    /// Ticket of the in-flight overview request.
    ticket: number;
    error?: ViewError;
  };
  /// The displayed group; page is consistent at overview.revision.
  shown?: { overview: ContextProjection; page?: PageState };
  /// The incoming group of a NEW revision: swaps in whole once the
  /// overview and — when the selection survives — its page have arrived.
  pending?: { overview?: ContextProjection; page?: PageState };
  selection?: Selection;
  page: {
    loading: boolean;
    ticket: number;
    error?: ViewError;
    /// The pending revision whose re-read was already attempted once.
    /// Auto-retries are bounded by it: a failure shows instead of looping.
    pendingAttemptedAt?: string;
  };
  /// The expanded detail target (independent of revision: it is
  /// re-requested after every swap while it still exists there).
  detailTarget?: DetailTarget;
  detail: {
    loading: boolean;
    ticket: number;
    value?: DetailState;
    error?: ViewError;
    /// The revision the current target was last requested at. A failed
    /// request does not auto-repeat at the same revision; a swap changes
    /// the revision and therefore re-arms exactly one re-request.
    attemptedAt?: string;
  };
};

export type ContextViewState = {
  views: Record<string, SessionContextView>;
};

export const useContextView = create<ContextViewState>(() => ({ views: {} }));

/// Tickets are issued from ONE process-wide monotonic counter, never from
/// per-session state: a released-and-recreated slot starts empty, but an
/// answer of the OLD page generation can never collide with a ticket of
/// the NEW one, no matter how fast close/reopen cycles happen. Tickets
/// only ever compare for equality inside one slot, so the global counter
/// is strictly stronger than per-session counting was.
let nextTicketValue = 0;
function nextTicket(): number {
  nextTicketValue += 1;
  return nextTicketValue;
}

const emptyView = (epoch: string | null): SessionContextView => ({
  epoch,
  overview: { loading: false, dirty: true, ticket: 0 },
  page: { loading: false, ticket: 0 },
  detail: { loading: false, ticket: 0 },
});

export function viewOf(sessionId: string): SessionContextView | undefined {
  return useContextView.getState().views[sessionId];
}

function mutate(sessionId: string, epoch: string | null, change: (view: SessionContextView) => SessionContextView) {
  useContextView.setState(state => ({
    views: {
      ...state.views,
      [sessionId]: change(state.views[sessionId] ?? emptyView(epoch)),
    },
  }));
}

export const scopeKeyOf = (scope: ItemsScope) => JSON.stringify(scope);
export const cursorKeyOf = (cursor: ItemsCursor) => JSON.stringify(cursor);
export const detailKeyOf = (request: ItemsRequest): string => {
  switch (request.kind) {
    case 'message':
      return `message:${request.messageId}`;
    case 'call':
      return `call:${request.callId}`;
    case 'summary':
      return `summary:${request.blockId}`;
    case 'page':
      return `page:${JSON.stringify(request.scope)}`;
  }
};

/// Whether the selection still names something in this overview: the same
/// block id, or an uncompressed piece with exactly the same bounds (the
/// plan's cross-revision survival rule); a block member's piece scope
/// survives only when the same bounds still belong to the same block.
export function selectionSurvives(overview: ContextProjection, selection: Selection): boolean {
  const scope = selection.scope;
  if (scope.kind === 'block') {
    return overview.blocks.some(block => block.blockId === scope.blockId);
  }
  return overview.pieces.some(
    piece =>
      piece.startId === scope.startId && piece.endId === scope.endId && piece.blockId === (selection.pieceBlockId ?? null),
  );
}

function swapWhenReady(view: SessionContextView): SessionContextView {
  const pending = view.pending;
  if (!pending?.overview) return view;
  // A surviving selection waits for its page; everything else swaps now.
  if (view.selection && selectionSurvives(pending.overview, view.selection) && !pending.page) {
    return view;
  }
  const selectionAlive = view.selection && selectionSurvives(pending.overview, view.selection);
  return {
    ...view,
    shown: {
      overview: pending.overview,
      ...(selectionAlive && pending.page ? { page: pending.page } : {}),
    },
    pending: undefined,
    ...(selectionAlive ? {} : { selection: undefined }),
    // The detail target survives the swap abstractly; its VALUE does not —
    // the actions layer re-requests it at the new revision.
    detail: { ...view.detail, value: undefined, loading: false, error: undefined },
  };
}

// ---------- invalidation and release ----------

/// Mirrors invalidateContextReport's conditions: attach/detach, context or
/// model changes. An epoch change is a hard reset (a new host instance);
/// within one epoch the overview goes dirty and the merge logic refetches.
export function invalidateContextView(sessionId: string, epoch: string | null) {
  const existing = viewOf(sessionId);
  if (!existing) return;
  mutate(sessionId, epoch, view => {
    if (view.epoch !== epoch) return emptyView(epoch);
    return { ...view, overview: { ...view.overview, dirty: true } };
  });
  converge(sessionId, epoch);
}

/// The convergence hook, registered by the actions layer at module init:
/// every invalidation ENDS in a refetch decision instead of relying on
/// each caller to remember it. The store never imports the actions layer
/// (a cycle); the hook inverts the dependency.
type Converge = (sessionId: string, epoch: string | null) => void;
let convergeHook: Converge | null = null;
export function registerConvergence(fn: Converge) {
  convergeHook = fn;
}
const converge = (sessionId: string, epoch: string | null) => convergeHook?.(sessionId, epoch);

/// turn/undone: the content moved backwards — selection, page and detail
/// of the old era are meaningless even when ids repeat. The slot tickets
/// die with the state; the globally unique tickets of in-flight answers
/// can never match the slots of the fresh view.
export function undoContextView(sessionId: string, epoch: string | null) {
  const existing = viewOf(sessionId);
  if (!existing) return;
  mutate(sessionId, epoch, () => emptyView(epoch));
  // The empty view is born dirty: converge immediately instead of
  // leaving the open page blank until the user happens to refresh.
  converge(sessionId, epoch);
}

/// Page closed or session switched: every in-flight response dies with
/// the view state — nothing is applied afterwards.
export function releaseContextView(sessionId: string) {
  useContextView.setState(state => {
    if (!state.views[sessionId]) return state;
    const views = { ...state.views };
    delete views[sessionId];
    return { views };
  });
}

// ---------- overview fetch lifecycle ----------

/// Starts an overview fetch unless one is in flight. Returns the ticket
/// and epoch the response must carry to be accepted.
export function beginOverview(sessionId: string, epoch: string | null): { ticket: number; epoch: string | null } | undefined {
  const existing = viewOf(sessionId) ?? emptyView(epoch);
  if (existing.overview.loading) return undefined;
  const ticket = nextTicket();
  mutate(sessionId, epoch, view => ({
    ...view,
    epoch,
    overview: { loading: true, dirty: false, ticket, error: undefined },
  }));
  return { ticket, epoch };
}

export function classifyError(error: unknown): ViewError {
  const rpc = (error as { rpc?: { code?: number; data?: { code?: string } } })?.rpc;
  const code = (error as { code?: string | null })?.code;
  const message = error instanceof Error ? error.message : String(error);
  if (rpc?.code === -32601) return { kind: 'unsupported', message };
  if (code === 'SESSION_NOT_HOSTED') return { kind: 'notHosted', message };
  return { kind: 'error', message };
}

export function acceptOverview(
  sessionId: string,
  ticket: number,
  epoch: string | null,
  value: ContextProjection,
) {
  if (!viewOf(sessionId)) return;
  mutate(sessionId, epoch, view => {
    if (view.overview.ticket !== ticket || view.epoch !== epoch) return view;
    const base: SessionContextView = {
      ...view,
      overview: { ...view.overview, loading: false },
    };
    // First content or same revision: display immediately, no buffering.
    if (!view.shown) {
      return { ...base, shown: { overview: value } };
    }
    if (view.shown.overview.revision === value.revision) {
      return {
        ...base,
        shown: { overview: value, ...(view.shown.page ? { page: view.shown.page } : {}) },
      };
    }
    // A new revision: buffer it; the swap waits for the selection's page.
    return swapWhenReady({ ...base, pending: { overview: value } });
  });
}

export function failOverview(sessionId: string, ticket: number, epoch: string | null, error: ViewError) {
  if (!viewOf(sessionId)) return;
  mutate(sessionId, epoch, view => {
    if (view.overview.ticket !== ticket || view.epoch !== epoch) return view;
    return { ...view, overview: { ...view.overview, loading: false, error } };
  });
}

// ---------- page fetch lifecycle ----------

/// Selects a scope/cursor (user action) and issues the page request for
/// it. Same-revision navigation replaces the page directly; there is no
/// buffering inside one revision.
export function beginPage(
  sessionId: string,
  epoch: string | null,
  selection: Selection,
): { ticket: number; revision: string; scopeKey: string; cursorKey: string } | undefined {
  const view = viewOf(sessionId);
  const revision = view?.shown?.overview.revision;
  if (!view || !revision) return undefined;
  const ticket = nextTicket();
  mutate(sessionId, epoch, current => ({
    ...current,
    selection,
    page: { loading: true, ticket, error: undefined },
  }));
  return {
    ticket,
    revision,
    scopeKey: scopeKeyOf(selection.scope),
    cursorKey: cursorKeyOf(selection.cursor),
  };
}

/// Issues the page re-read of the PENDING revision (the double buffer's
/// second half). Distinct from beginPage: it does not touch the selection
/// and it validates against the pending overview, not the shown one.
export function beginPendingPage(sessionId: string, epoch: string | null): { ticket: number; revision: string; scopeKey: string; cursorKey: string } | undefined {
  const view = viewOf(sessionId);
  if (!view?.pending?.overview || !view.selection) return undefined;
  const revision = view.pending.overview.revision;
  const ticket = nextTicket();
  mutate(sessionId, epoch, current => ({
    ...current,
    page: { loading: true, ticket, error: undefined, pendingAttemptedAt: revision },
  }));
  return {
    ticket,
    revision,
    scopeKey: scopeKeyOf(view.selection.scope),
    cursorKey: cursorKeyOf(view.selection.cursor),
  };
}

export function acceptPage(sessionId: string, ticket: number, epoch: string | null, result: Extract<ContextProjectionItemsResult, { kind: 'page' }>) {
  if (!viewOf(sessionId)) return;
  mutate(sessionId, epoch, view => {
    if (view.page.ticket !== ticket || view.epoch !== epoch) return view;
    if (!view.selection) return { ...view, page: { ...view.page, loading: false } };
    const page: PageState = {
      revision: result.revision,
      scopeKey: scopeKeyOf(view.selection.scope),
      cursorKey: cursorKeyOf(view.selection.cursor),
      items: result.items,
      hasBefore: result.hasBefore,
      hasAfter: result.hasAfter,
    };
    const base = { ...view, page: { ...view.page, loading: false } };
    // The pending re-read completing the buffer: swap the group.
    if (view.pending?.overview && result.revision === view.pending.overview.revision) {
      return swapWhenReady({ ...base, pending: { ...view.pending, page } });
    }
    // Same-revision navigation: only adopt when the response still matches
    // what the user last selected AND the displayed revision.
    if (view.shown?.overview.revision === result.revision) {
      return { ...base, shown: { ...view.shown, overview: view.shown.overview, page } };
    }
    return base;
  });
}

export function failPage(sessionId: string, ticket: number, epoch: string | null, error: ViewError) {
  if (!viewOf(sessionId)) return;
  mutate(sessionId, epoch, view => {
    if (view.page.ticket !== ticket || view.epoch !== epoch) return view;
    return { ...view, page: { ...view.page, loading: false, error } };
  });
}

/// A stale answer anywhere means the overview moved: drop the child
/// response and re-read the overview. The note only applies to the
/// request it answers: the ticket must match the in-flight child request
/// it arrived for and the epoch must match; a released page never
/// resurrects — a stale frame of an older generation or an older page
/// instance changes nothing. Returns true when the note was applied.
export function noteStale(
  sessionId: string,
  epoch: string | null,
  ticket: number,
  result: ContextProjectionItemsResult,
): boolean {
  if (result.kind !== 'stale') return false;
  const existing = viewOf(sessionId);
  if (!existing || existing.epoch !== epoch) return false;
  const forPage = existing.page.loading && existing.page.ticket === ticket;
  const forDetail = existing.detail.loading && existing.detail.ticket === ticket;
  if (!forPage && !forDetail) return false;
  mutate(sessionId, epoch, view => ({
    ...view,
    overview: { ...view.overview, dirty: true },
    page: forPage ? { ...view.page, loading: false } : view.page,
    detail: forDetail ? { ...view.detail, loading: false } : view.detail,
  }));
  return true;
}

// ---------- detail fetch lifecycle ----------

export function beginDetail(
  sessionId: string,
  epoch: string | null,
  target: DetailTarget | undefined,
): { ticket: number; revision: string } | undefined {
  const view = viewOf(sessionId);
  const revision = view?.shown?.overview.revision;
  if (!view || !revision) return undefined;
  const ticket = nextTicket();
  mutate(sessionId, epoch, current => ({
    ...current,
    detailTarget: target,
    detail: target
      ? { loading: true, ticket, error: undefined, attemptedAt: revision }
      : { loading: false, ticket, error: undefined },
  }));
  return target ? { ticket, revision } : undefined;
}

export function acceptDetail(
  sessionId: string,
  ticket: number,
  epoch: string | null,
  result: Extract<ContextProjectionItemsResult, { kind: 'rows' }> | Extract<ContextProjectionItemsResult, { kind: 'summary' }>,
  key: string,
) {
  if (!viewOf(sessionId)) return;
  mutate(sessionId, epoch, view => {
    if (view.detail.ticket !== ticket || view.epoch !== epoch) return view;
    if (!view.detailTarget || detailKeyOf(view.detailTarget.request) !== key) {
      return { ...view, detail: { ...view.detail, loading: false } };
    }
    if (view.shown?.overview.revision !== result.revision) {
      return { ...view, detail: { ...view.detail, loading: false } };
    }
    return {
      ...view,
      detail: {
        loading: false,
        ticket: view.detail.ticket,
        value: { revision: result.revision, key, result },
      },
    };
  });
}

export function failDetail(sessionId: string, ticket: number, epoch: string | null, error: ViewError) {
  if (!viewOf(sessionId)) return;
  mutate(sessionId, epoch, view => {
    if (view.detail.ticket !== ticket || view.epoch !== epoch) return view;
    return { ...view, detail: { ...view.detail, loading: false, error } };
  });
}

/// Closes the expansion ONLY when the ticket still owns the detail slot:
/// the -32602 (target gone) answer of an older request must never close
/// a detail the user opened afterwards. Returns true when it closed.
export function closeDetailIfCurrent(sessionId: string, ticket: number, epoch: string | null): boolean {
  const existing = viewOf(sessionId);
  if (!existing || existing.epoch !== epoch) return false;
  if (!existing.detail.loading || existing.detail.ticket !== ticket) return false;
  mutate(sessionId, epoch, view => ({
    ...view,
    detailTarget: undefined,
    detail: { loading: false, ticket: view.detail.ticket },
  }));
  return true;
}

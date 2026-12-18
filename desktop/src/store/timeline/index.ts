// The timeline of one session: a pure reducer over attach snapshots,
// history pages and session events (plan §8.3). Completed turns come from
// `session/history`; the running turn is built from events only.
import { applyEvent } from './events';
import { compressionBlocks, mergeHistory, projectPage, SCALE } from './history';
import type { LiveTurn, LiveWorker, SessionEventNotification, TimelineAction, TimelineState } from './types';
import { questionKey } from './workers';

export * from './types';
export { outcomeLabel } from './events';
export { activeWorkers, sameAddress, workerStateLabel, workerWaiting, questionKey } from './workers';

/// The admission verdict of one event against the current state (M2 D2):
/// only `apply` events are accepted — dropped and resync-triggering events
/// must never drive a side effect.
function admit(state: TimelineState, event: SessionEventNotification): 'apply' | 'drop' | 'resync' {
  if (!state.attached || state.needsResync) return 'drop';
  if (event.epoch !== state.epoch) return 'resync';
  if (event.seq === undefined) {
    // An ephemeral event that follows an older durable event was sent
    // before the snapshot, which already contains it.
    if (event.afterSeq !== undefined && event.afterSeq < state.seq) return 'drop';
    return 'apply';
  }
  if (event.seq <= state.seq) return 'drop';
  if (event.seq !== state.seq + 1) return 'resync';
  return 'apply';
}

/// Durable events apply in `seq` order; a gap or an epoch change means
/// events were lost, so the session is attached again (`needsResync`).
function applyNotification(state: TimelineState, event: SessionEventNotification, now: number): TimelineState {
  const verdict = admit(state, event);
  if (verdict === 'drop') return state;
  if (verdict === 'resync') return { ...state, needsResync: true };
  if (event.seq === undefined) return applyEvent(state, event, now);
  return { ...applyEvent(state, event, now), seq: event.seq };
}

/// Reduces a batch of events and reports exactly the ones that were
/// ACCEPTED (M2 D2): side effects follow `accepted` — never the raw
/// batch, which may carry duplicates the snapshot already contained or
/// events that only prove a gap.
export function reduceEvents(
  state: TimelineState,
  events: SessionEventNotification[],
  now: number,
): { state: TimelineState; accepted: SessionEventNotification[] } {
  const accepted: SessionEventNotification[] = [];
  let next = state;
  for (const event of events) {
    if (admit(next, event) === 'apply') accepted.push(event);
    next = applyNotification(next, event, now);
  }
  return { state: next, accepted };
}

function fromSnapshot(state: TimelineState, action: Extract<TimelineAction, { type: 'attached' }>): TimelineState {
  const { snapshot, now } = action;
  const known = new Map(state.workers.map(worker => [worker.taskId, worker]));
  const workers: LiveWorker[] = snapshot.workers.map(view => {
    const before = known.get(view.taskId);
    // The snapshot's state and question count can contradict each other
    // when it was projected by an older host. The questions are the
    // authoritative fact and terminal states always win: waiting with
    // nothing left to answer means working, and a non-terminal state
    // with unanswered questions means waiting — regardless of the
    // projected label.
    // The snapshot row is authoritative as transmitted: the wire phase
    // and the question count can never contradict each other, because
    // waiting is a derivation, not a stored state.
    // The snapshot is authoritative for the snapshot-carried fields
    // wholesale (M2 D4): a snapshot without an address means the old
    // generation is dead — it must NOT survive through the spread of
    // `before`. What `before` contributes are only the event-accumulated
    // local fields the snapshot does not carry at all.
    return {
      controlResults: before?.controlResults ?? [],
      ...(before?.delegationPrompt !== undefined ? { delegationPrompt: before.delegationPrompt } : {}),
      ...(before?.resumedFrom !== undefined ? { resumedFrom: before.resumedFrom } : {}),
      ...(before?.prompt !== undefined ? { prompt: before.prompt } : {}),
      ...(before?.result !== undefined ? { result: before.result } : {}),
      ...(before?.error !== undefined ? { error: before.error } : {}),
      ...(before?.candidate !== undefined ? { candidate: before.candidate } : {}),
      ...(before?.workerSessionId !== undefined ? { workerSessionId: before.workerSessionId } : {}),
      taskId: view.taskId,
      phase: view.phase,
      activity: view.activity,
      pendingQuestions: view.pendingQuestions,
      ...(view.address ? { address: view.address } : {}),
    };
  });
  // Rebuilt from the snapshot alone (M2 D4): keys of questions that are
  // no longer asked are gone; a question still open keeps the timestamp
  // it was first seen with.
  const questionSince: Record<string, number> = {};
  for (const worker of snapshot.workers) {
    for (const question of worker.pendingQuestions) {
      const key = questionKey(worker.taskId, question.requestId);
      questionSince[key] = state.questionSince[key] ?? now;
    }
  }
  const turn = snapshot.activeTurn;
  const activeTurn: LiveTurn | null = turn
    ? {
        turnId: turn.turnId,
        text: turn.text,
        startedAtMs: turn.startedAtMs,
        stopRequested: turn.stopRequested,
        fromSnapshot: true,
        ...(turn.origin !== undefined && turn.origin !== null ? { origin: turn.origin } : {}),
        ...(turn.beforeMessageId !== undefined && turn.beforeMessageId !== null
          ? { beforeMessageId: turn.beforeMessageId }
          : {}),
        ...(turn.step !== undefined && turn.step !== null ? { step: turn.step } : {}),
        items: turn.partialMessages.map(m => ({
          kind: 'message' as const,
          messageId: m.messageId,
          messageKind: m.kind,
          text: m.text,
          // The snapshot's own completion facts: absent means still
          // streaming (or a kernel before the field — unmatchable
          // either way), never a license for text equality.
          complete: m.completed === true,
          ...(m.sourceMessageId !== undefined && m.sourceMessageId !== null
            ? { sourceMessageId: m.sourceMessageId }
            : {}),
        })),
      }
    : null;
  return {
    ...state,
    epoch: snapshot.epoch,
    seq: snapshot.seq,
    attached: true,
    needsResync: false,
    status: snapshot.status,
    model: snapshot.model,
    context: snapshot.context ?? null,
    workingState: snapshot.workingState,
    adminRunning: snapshot.adminRunning ? { label: snapshot.adminRunning, opId: snapshot.adminOpId ?? '' } : null,
    undo: snapshot.undo ?? null,
    hostPid: snapshot.host?.pid ?? null,
    checkout: snapshot.session.checkout ?? null,
    activeTurn,
    // A retry wait in effect when the snapshot was taken resumes as the
    // initial model status: the client counts down from its deadline with
    // the local clock, and the next status event ends it — it never
    // sticks. Rows of the failed attempt are already absent from
    // partialMessages, so nothing else is needed.
    modelStatus: turn?.retry
      ? {
          state: 'retrying',
          attempt: turn.retry.attempt,
          maxAttempts: turn.retry.maxAttempts,
          delayMs: turn.retry.delayMs,
          deadlineMs: turn.retry.deadlineMs,
          reason: turn.retry.reason,
          discardIds: [],
        }
      : null,
    workers,
    questionSince,
  };
}

function applyHistory(state: TimelineState, action: Extract<TimelineAction, { type: 'history' }>): TimelineState {
  const { page, mode } = action;
  const items = projectPage(page.rows);
  // The newest page is authoritative for every message from its first on. A
  // loaded row in that span the page no longer has means the messages were
  // rewritten (a terminal undid a turn and sent others, reusing the ids):
  // those rows go, and the rest is read again rather than mixed.
  const boundary = (page.firstMessageId ?? 0) * SCALE;
  const incoming = new Set(items.map(item => item.key));
  const rewritten =
    mode === 'refresh' && state.history.some(item => item.sort >= boundary && !incoming.has(item.key));
  const loaded = rewritten ? state.history.filter(item => item.sort < boundary) : state.history;
  const history = mode === 'newest' ? items : mergeHistory(loaded, items);
  const blocks = compressionBlocks(history);
  // A new compression block can cover messages loaded earlier, whose rows
  // then sit after its point: reload rather than show it out of place.
  const merging = mode === 'range' || mode === 'refresh';
  const staleBlocks =
    rewritten || (merging && state.historyLoaded && blocks.some(b => !state.compressionBlocks.includes(b)));
  // `historyLoaded` means the newest page was read; a range fetched before
  // that (a hosted session nobody opened) only adds rows.
  const first =
    mode === 'newest'
      ? (page.firstMessageId ?? null)
      : Math.min(state.firstMessageId ?? Infinity, page.firstMessageId ?? Infinity);
  const tails =
    mode === 'newest'
      ? state.tails.map(tail =>
          tail.messageIds && page.firstMessageId !== undefined && tail.messageIds.to >= page.firstMessageId
            ? { ...tail, merged: true, items: [] }
            : tail,
        )
      : state.tails;
  return {
    ...state,
    history,
    compressionBlocks: blocks,
    firstMessageId: first !== null && Number.isFinite(first) ? first : null,
    hasMoreBefore: merging ? state.hasMoreBefore : page.hasMoreBefore,
    legacyFormat: state.legacyFormat || page.legacyFormat,
    historyLoaded: state.historyLoaded || mode === 'newest',
    needsHistoryReload: staleBlocks,
    tails,
    activeTurn: state.activeTurn && mode === 'newest' ? { ...state.activeTurn, fromSnapshot: true } : state.activeTurn,
  };
}

export function reduce(state: TimelineState, action: TimelineAction): TimelineState {
  switch (action.type) {
    case 'attached':
      return fromSnapshot(state, action);
    case 'detached':
      // No host any more (closed, or the kernel exited): its workers have
      // no control channel and their questions nobody can answer.
      return {
        ...state,
        attached: false,
        activeTurn: null,
        modelStatus: null,
        adminRunning: null,
        workers: state.workers.map(({ address: _address, ...worker }) => ({ ...worker, pendingQuestions: [] })),
        questionSince: {},
      };
    case 'history':
      return applyHistory(state, action);
    case 'restoredTaken':
      return { ...state, restoredText: null };
    case 'turnMerged':
      return {
        ...state,
        pendingMerges: state.pendingMerges.filter(id => id !== action.turnId),
        tails: state.tails.map(tail => (tail.turnId === action.turnId ? { ...tail, merged: true, items: [] } : tail)),
      };
    case 'mergeFailed':
      return {
        ...state,
        pendingMerges: state.pendingMerges.filter(id => id !== action.turnId),
        tails: state.tails.map(tail => (tail.turnId === action.turnId ? { ...tail, mergeError: action.error } : tail)),
      };
    case 'lagged':
      return { ...state, needsResync: true };
    case 'event':
      return applyNotification(state, action.event, action.now);
    case 'events':
      return reduceEvents(state, action.events, action.now).state;
  }
}

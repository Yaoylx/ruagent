import { maxSort, messageSort, SCALE } from './history';
import type { LiveItem, LiveTurn, Notice, SessionEventNotification, TimelineState, TurnTail } from './types';
import { applyWorkerEvent } from './workers';
import { t } from '../../l10n/t';

const OUTCOME_LABELS = {
  completed: "完成",
  refused: "拒绝",
  modelFailed: "模型失败",
  contextFailed: "上下文失败",
  stepLimitExceeded: "步数用尽",
  stoppedByUser: "已停止",
  failed: "失败",
  fatal: "会话不能继续",
} as const;

/// Looked up at render/event time, so the label answers in the CURRENT
/// language — the keys stay the Chinese source strings.
export const outcomeLabel = (outcome: keyof typeof OUTCOME_LABELS) => t(OUTCOME_LABELS[outcome]);

/// Where something after the newest row sorts (history, tails, notices).
export function endAnchor(state: TimelineState): number {
  const tail = state.tails.reduce((max, t) => Math.max(max, t.anchor), 0);
  const notice = state.notices.reduce((max, n) => Math.max(max, n.anchor), 0);
  return Math.max(maxSort(state.history), tail, notice) + 0.001;
}

function withTurn(state: TimelineState, change: (turn: LiveTurn) => LiveTurn): TimelineState {
  return state.activeTurn ? { ...state, activeTurn: change(state.activeTurn) } : state;
}

/// A notice goes into the running turn, or after everything shown.
function notice(state: TimelineState, tone: Notice['tone'], text: string): TimelineState {
  if (state.activeTurn) {
    return withTurn(state, turn => ({ ...turn, items: [...turn.items, { kind: 'notice', tone, text }] }));
  }
  const key = `n${state.noticeCounter + 1}`;
  return {
    ...state,
    noticeCounter: state.noticeCounter + 1,
    notices: [...state.notices, { key, anchor: endAnchor(state), tone, text }],
  };
}

function updateItem(
  items: LiveItem[],
  match: (item: LiveItem) => boolean,
  change: (item: LiveItem) => LiveItem,
): LiveItem[] | null {
  const index = items.findIndex(match);
  if (index < 0) return null;
  const next = items.slice();
  next[index] = change(items[index] as LiveItem);
  return next;
}

function finishTurn(state: TimelineState, event: Extract<SessionEventNotification, { kind: 'turn/finished' }>) {
  const p = event.payload;
  const turn = state.activeTurn;
  const items = turn?.items ?? [];
  const taskIds = [
    ...new Set(items.flatMap(item => (item.kind === 'tool' && item.taskId ? [item.taskId] : []))),
  ];
  const anchor = p.messageIds ? messageSort(p.messageIds.to, true) : endAnchor(state);
  const tail: TurnTail = {
    turnId: p.turnId,
    outcome: p.outcome,
    taskIds,
    items,
    userText: turn?.text ?? '',
    ...(turn?.origin !== undefined ? { origin: turn.origin } : {}),
    merged: false,
    anchor,
    ...(p.stepsUsed !== undefined ? { stepsUsed: p.stepsUsed } : {}),
    ...(p.elapsedMs !== undefined ? { elapsedMs: p.elapsedMs } : {}),
    ...(p.messageIds ? { messageIds: p.messageIds } : {}),
    ...(p.error ? { error: p.error } : {}),
    ...(p.traceError ? { traceError: p.traceError } : {}),
  };
  return {
    ...state,
    activeTurn: null,
    modelStatus: null,
    tails: [...state.tails.filter(t => t.turnId !== p.turnId), tail],
    pendingMerges: p.messageIds ? [...state.pendingMerges, p.turnId] : state.pendingMerges,
    undo: p.undo ? { turnId: p.turnId, verdict: p.undo } : null,
  };
}

/// The turn is gone from the context: its tail and the history rows of its
/// messages go (later messages reuse those ids), and its text is kept for
/// the composer.
function undoTurn(state: TimelineState, event: Extract<SessionEventNotification, { kind: 'turn/undone' }>) {
  const p = event.payload;
  const range = p.messageIds;
  return {
    ...state,
    tails: state.tails.filter(t => t.turnId !== p.turnId),
    pendingMerges: state.pendingMerges.filter(id => id !== p.turnId),
    history: range
      ? state.history.filter(item => item.sort < range.from * SCALE || item.sort >= (range.to + 1) * SCALE)
      : state.history,
    undo: null,
    restoredText: p.text,
  };
}

/// One event of an attached session, already checked for `seq` order.
export function applyEvent(state: TimelineState, event: SessionEventNotification, now: number): TimelineState {
  const worker = applyWorkerEvent(state, event, now);
  if (worker) return worker;
  switch (event.kind) {
    case 'turn/started': {
      const p = event.payload;
      // The boundary the turn was claimed at: rows with a greater
      // message id belong to THIS turn. Kernels before the field send
      // NOTHING — and nothing is what the client knows: an absent
      // boundary stays undefined rather than being guessed from the
      // locally loaded history. The guess is unsound both ways: history
      // not yet loaded would masquerade as an explicit zero (placing
      // every later-loaded row inside the turn), and a partial window
      // would excuse rows older than the window. Live tool evidence of
      // the turn itself is unaffected — it never needed the boundary.
      const turn: LiveTurn = {
        turnId: p.turnId,
        text: p.text,
        startedAtMs: p.startedAtMs,
        stopRequested: false,
        items: [],
        fromSnapshot: false,
        ...(p.beforeMessageId !== undefined && p.beforeMessageId !== null
          ? { beforeMessageId: p.beforeMessageId }
          : {}),
        ...(p.origin !== undefined && p.origin !== null ? { origin: p.origin } : {}),
      };
      return { ...state, activeTurn: turn, modelStatus: null, undo: null };
    }
    case 'turn/step':
      return withTurn(state, turn => ({ ...turn, step: event.payload.step }));
    case 'message/delta': {
      const p = event.payload;
      return withTurn(state, turn => {
        const items =
          updateItem(
            turn.items,
            item => item.kind === 'message' && item.messageId === p.messageId,
            item => (item.kind === 'message' ? { ...item, text: item.text + p.delta } : item),
          ) ?? [...turn.items, { kind: 'message', messageId: p.messageId, messageKind: p.kind, text: p.delta, complete: false }];
        return { ...turn, items };
      });
    }
    case 'message/completed': {
      const p = event.payload;
      const done: LiveItem = {
        kind: 'message',
        messageId: p.messageId,
        messageKind: p.kind,
        text: p.text,
        complete: true,
        ...(p.sourceMessageId !== undefined && p.sourceMessageId !== null ? { sourceMessageId: p.sourceMessageId } : {}),
      };
      return withTurn(state, turn => ({
        ...turn,
        items:
          updateItem(turn.items, item => item.kind === 'message' && item.messageId === p.messageId, () => done) ?? [
            ...turn.items,
            done,
          ],
      }));
    }
    case 'model/status': {
      const status = event.payload.status;
      const next = { ...state, modelStatus: status };
      if (status.state === 'responseFailed') return notice(next, 'error', t("模型响应失败：{{v0}}", { v0: status.message }));
      if (status.state === 'compressionRequired') {
        return notice(next, 'warning', t("上下文占用 {{v0}}%，超过 90%，先压缩", { v0: (status.occupancy * 100).toFixed(1) }));
      }
      if (status.state === 'retrying') {
        // Atomic with entering the wait: the failed attempt's uncommitted
        // rows leave the live turn. Completed rows (complete: true, with
        // their persisted source) are never in discardIds, but the guard
        // stays — a row is only ever removed while uncommitted.
        const discarded = new Set(status.discardIds);
        return withTurn(next, turn => ({
          ...turn,
          items: turn.items.filter(
            item => !(item.kind === 'message' && !item.complete && discarded.has(item.messageId)),
          ),
        }));
      }
      return next;
    }
    case 'tool/proposed': {
      const p = event.payload;
      const item: LiveItem = {
        kind: 'tool',
        callId: p.callId,
        toolName: p.toolName,
        step: p.step,
        argumentsPreview: p.argumentsPreview,
        argumentsTruncated: p.argumentsTruncated,
        started: false,
        ...(p.taskId ? { taskId: p.taskId } : {}),
      };
      return withTurn(state, turn => ({ ...turn, items: [...turn.items, item] }));
    }
    case 'tool/started':
    case 'tool/finished': {
      const p = event.payload;
      const finished = event.kind === 'tool/finished' ? event.payload : null;
      // The known elapsed time survives the live rows: history carries no
      // elapsed fact, so when the turn's rows are replaced by history the
      // cache fills the gap (rows.ts), keyed by the call id alone.
      const cached: TimelineState = finished
        ? { ...state, toolElapsedMs: { ...state.toolElapsedMs, [p.callId]: finished.elapsedMs } }
        : state;
      return withTurn(cached, turn => {
        const change = (item: LiveItem): LiveItem =>
          item.kind !== 'tool'
            ? item
            : {
                ...item,
                started: true,
                ...(p.taskId ? { taskId: p.taskId } : {}),
                ...(finished
                  ? {
                      outcome: finished.outcome,
                      elapsedMs: finished.elapsedMs,
                      outputChars: finished.outputChars,
                      ...(finished.outputPreview ? { outputPreview: finished.outputPreview } : {}),
                    }
                  : {}),
              };
        const items = updateItem(turn.items, item => item.kind === 'tool' && item.callId === p.callId, change);
        // A call proposed before this client attached: shown from here on.
        const missing: LiveItem = change({
          kind: 'tool',
          callId: p.callId,
          toolName: p.toolName,
          step: turn.step ?? 0,
          argumentsPreview: '',
          argumentsTruncated: false,
          started: true,
        });
        return { ...turn, items: items ?? [...turn.items, missing] };
      });
    }
    case 'turn/finished':
      return finishTurn(state, event);
    case 'undo/changed':
      return { ...state, undo: event.payload.undo ?? null };
    case 'turn/undone':
      return undoTurn(state, event);
    case 'turn/stopRequested':
      return withTurn(state, turn => ({
        ...turn,
        stopRequested: true,
      }));
    case 'session/recovered': {
      const r = event.payload.recovery;
      const parts: string[] = [];
      if (r.exitCause) parts.push(t("上次退出原因：{{v0}}", { v0: r.exitCause }));
      if (r.repairedCalls.length) parts.push(t("已修复被中断工具调用数：{{v0}}", { v0: r.repairedCalls.length }));
      if (r.interruptedTasks.length) parts.push(t("已确认停止的任务数：{{v0}}", { v0: r.interruptedTasks.length }));
      if (r.unconfirmedExits.length) parts.push(t("未能确认退出且未自动续跑的任务数：{{v0}}", { v0: r.unconfirmedExits.length }));
      return notice(state, 'info', parts.length ? t("会话恢复：{{v0}}", { v0: parts.join(t(" · ")) }) : t("已检测到恢复证据"));
    }
    case 'context/status':
      return { ...state, context: event.payload.status };
    case 'memory/notice': {
      const p = event.payload;
      let next = state;
      for (const proposal of p.proposals) next = notice(next, 'info', t("新经验提案（尚未生效）：{{v0}}", { v0: describeMemory(proposal) }));
      for (const rule of p.rules) next = notice(next, 'info', t("新登记的长期规则：{{v0}}", { v0: describeMemory(rule) }));
      return next;
    }
    case 'workingState/changed':
      return { ...state, workingState: event.payload.state };
    case 'model/changed':
      return { ...state, model: event.payload.identity, context: null };
    case 'admin/started':
      return notice(
        { ...state, adminRunning: { label: event.payload.label, opId: event.payload.adminOpId } },
        'info',
        t("worker 管理操作开始：{{v0}}", { v0: event.payload.label }),
      );
    case 'admin/finished': {
      const outcome = event.payload.outcome;
      const next = { ...state, adminRunning: null };
      if (outcome.result === 'ok') return notice(next, 'info', t("worker 管理操作完成：{{v0}}", { v0: outcome.output }));
      const label = outcome.result === 'error' ? t("失败") : t("崩溃");
      return notice(next, 'error', t("worker 管理操作{{v0}}：{{v1}}", { v0: label, v1: outcome.message }));
    }
    case 'host/status': {
      const status = event.payload.status;
      const next = { ...state, status };
      if (status.state === 'closed') return { ...next, activeTurn: null, adminRunning: null, modelStatus: null };
      if (status.state === 'failed') return notice(next, 'error', t("会话宿主失败：{{v0}}", { v0: status.message }));
      return next;
    }
    case 'host/notice':
      return notice(state, 'warning', event.payload.text);
    default:
      return state;
  }
}

/// A memory proposal or rule as the kernel announces it (opaque JSON).
function describeMemory(value: unknown): string {
  if (value && typeof value === 'object') {
    const entry = value as Record<string, unknown>;
    const title = typeof entry.title === 'string' ? entry.title : '';
    const reference = typeof entry.ref === 'string' ? entry.ref : typeof entry.reference === 'string' ? entry.reference : '';
    if (title || reference) return [title, reference && `（${reference}）`].join('');
  }
  return JSON.stringify(value);
}

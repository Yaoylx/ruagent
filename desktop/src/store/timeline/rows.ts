// Display rows of a timeline: history, finished turns not yet replaced by
// history, notices, the running turn and the open questions, in order.
import type { ToolResultView } from '../../protocol/generated/ToolResultView';
import type { HistoryItem, HistoryRow, LiveItem, LiveTurn, LiveWorker, TimelineState, TurnTail } from './types';
import { SCALE } from './history';
import type { WorkerAddress } from '../../protocol/generated/WorkerAddress';
import type { WorkerQuestion } from '../../protocol/generated/WorkerQuestion';
import { questionKey, workerRunning } from './workers';
import { t } from '../../l10n/t';

/// The main agent's tools that only read (src/tool/: file reads, context
/// queries in context_query.rs, status); runs of them fold into a group.
export const READ_ONLY_TOOLS = new Set([
  'file_read',
  'list_files',
  'search_files',
  'context_status',
  'read_context',
  'read_delivery',
  'search_context',
]);
const DELEGATIONS = new Set(['work_agent', 'resume_work_agent']);

/// Terminal failure of one call, from ITS OWN data only: a persisted
/// result flagged as error, or a live outcome in the KNOWN failure
/// vocabulary. An outcome outside the production vocabulary (legacy or
/// foreign) is ambiguous, not a failure — it never becomes an error
/// tool row (plan night1127-toolcards rule 2; ambiguity never borrows).
const KNOWN_FAILURE_OUTCOMES = new Set([
  'invalidArguments',
  'executionFailed',
  'unknownTool',
  'denied',
  'stopped',
  'abandoned',
  'unfinished',
]);
const outcomeFailed = (outcome?: string) => outcome !== undefined && KNOWN_FAILURE_OUTCOMES.has(outcome);
export const delegationFailed = (tool: { result?: { isError: boolean }; outcome?: string }) =>
  tool.result?.isError === true || outcomeFailed(tool.outcome);

/// The live finish event's preview as a row's result display: the error
/// itself for a failed call, the output text for a success — one
/// projection shared by live rows and the history overlay.
function liveResultDisplay(item: Extract<LiveItem, { kind: 'tool' }>): ToolResultDisplay | undefined {
  if (!item.outputPreview) return undefined;
  return {
    preview: item.outputPreview.text,
    truncated: item.outputPreview.truncated,
    isError: outcomeFailed(item.outcome),
  };
}

/// A delegation row with no terminal result of its own: success or failure.
export const delegationOpen = (tool: ToolView) => tool.result === undefined && tool.outcome === undefined;

/// The call's own arguments, decoded only when they are complete JSON.
/// Truncated live previews cannot be decoded (src/host/hub.rs:313) and
/// yield nothing rather than guessing; nothing is borrowed from a worker
/// or task record.
export function delegationArguments(tool: ToolView): { prompt?: string; profile?: string } {
  const raw = tool.live ? tool.argumentsPreview : (tool.detail ?? '');
  try {
    const input = JSON.parse(raw) as { prompt?: unknown; worker_profile?: unknown };
    return {
      ...(typeof input.prompt === 'string' ? { prompt: input.prompt } : {}),
      ...(typeof input.worker_profile === 'string' ? { profile: input.worker_profile } : {}),
    };
  } catch {
    return {};
  }
}

/// The worker status out of THIS call's own complete result body
/// (worker.status serialized in src/worker.rs). A truncated preview
/// proves nothing — the status is then unknown, never guessed.
export function delegationResultStatus(tool: ToolView): 'completed' | 'needsReview' | 'failed' | undefined {
  const preview = tool.result?.preview;
  if (!preview || tool.result?.truncated) return undefined;
  try {
    const body = JSON.parse(preview) as { worker?: { status?: unknown } };
    const status = body.worker?.status;
    if (status === 'completed' || status === 'needs_review' || status === 'failed') {
      return status === 'needs_review' ? 'needsReview' : status;
    }
  } catch {
    // Not a full JSON result body (share view or legacy): status unknown.
  }
  return undefined;
}

/// What a tool row shows as its result. Live rows derive it from the
/// finish event's output preview (which has no persisted message id —
/// one is never fabricated), history rows from the persisted result.
export type ToolResultDisplay = Pick<ToolResultView, 'preview' | 'truncated' | 'isError'>;

export type ToolView = {
  callId: string;
  name: string;
  argumentsPreview: string;
  detail?: string;
  result?: ToolResultDisplay;
  running: boolean;
  outcome?: string;
  elapsedMs?: number;
  live: boolean;
  /// Runs of read-only tools fold into a group.
  readOnly: boolean;
  /// The delegated task of a work_agent/resume_work_agent call; kept on
  /// failure rows too so id reuse is provable from the rows themselves.
  taskId?: string;
};

export type DisplayRow =
  | { key: string; kind: 'user'; text: string }
  | { key: string; kind: 'assistant'; text: string; streaming: boolean }
  | { key: string; kind: 'thinking'; text: string; streaming: boolean }
  | { key: string; kind: 'hiddenReasoning' }
  | { key: string; kind: 'refusal'; text: string }
  | { key: string; kind: 'tool'; tool: ToolView }
  | { key: string; kind: 'toolGroup'; tools: ToolView[]; rows: DisplayRow[] }
  | {
      key: string;
      kind: 'delegation';
      taskId: string;
      tool: ToolView;
      /// This row is the only still-open delegation of its task, so the
      /// live worker state of that task provably belongs to THIS call.
      /// Ambiguity (several open rows, or any terminal row) never gets
      /// live worker fields: attribution is per call or nothing.
      workerAttributed?: boolean;
    }
  | { key: string; kind: 'system'; tone: 'info' | 'warning' | 'error'; text: string; detail?: string }
  | { key: string; kind: 'tail'; tail: TurnTail }
  | { key: string; kind: 'status'; turnId: string }
  | { key: string; kind: 'undo' }
  | {
      key: string;
      kind: 'question';
      taskId: string;
      address: WorkerAddress;
      question: WorkerQuestion;
      since: number;
    };

const preview = (value: unknown, limit = 240) => {
  const text = typeof value === 'string' ? value : JSON.stringify(value);
  return text.length > limit ? `${text.slice(0, limit)}…` : text;
};

/// One wire history row as a display row. Exported for the context
/// projection page's detail expansion, which renders rows outside the
/// transcript's live merging: pass `toolElapsedMs = undefined` and the
/// default `resultlessRuns` there — orphans of closed turns never spin.
export function historyRow(
  key: string,
  row: HistoryRow,
  toolElapsedMs?: Record<string, number>,
  resultlessRuns = false,
): DisplayRow {
  switch (row.kind) {
    case 'user':
      return { key, kind: 'user', text: row.text };
    case 'assistantText':
      return { key, kind: 'assistant', text: row.text, streaming: false };
    case 'thinking':
      return { key, kind: 'thinking', text: row.text, streaming: false };
    case 'hiddenReasoning':
      return { key, kind: 'hiddenReasoning' };
    case 'toolCall': {
      // History rows carry no elapsed time; the cache of the tool/finished
      // events this client saw fills only what is provably known of THIS
      // call — a row of another session or before this client attached
      // simply stays without it.
      // `hasOwn` guards the null-prototype cache against ids like
      // "constructor": an inherited property is never a known fact.
      const elapsedMs =
        toolElapsedMs && Object.hasOwn(toolElapsedMs, row.callId) && typeof toolElapsedMs[row.callId] === 'number'
          ? toolElapsedMs[row.callId]
          : undefined;
      const tool: ToolView = {
        callId: row.callId,
        name: row.name,
        argumentsPreview: preview(row.input),
        detail: JSON.stringify(row.input, null, 2),
        // A resultless row runs only with current-turn evidence: a row
        // of an earlier finished turn is an orphan — 未记录结果, never
        // revived by a later unrelated turn.
        running: !row.result && resultlessRuns,
        live: false,
        readOnly: READ_ONLY_TOOLS.has(row.name),
        ...(row.taskId ? { taskId: row.taskId } : {}),
        ...(row.result ? { result: row.result } : {}),
        ...(elapsedMs !== undefined ? { elapsedMs } : {}),
      };
      return row.taskId && DELEGATIONS.has(row.name) && !delegationFailed(tool)
        ? { key, kind: 'delegation', taskId: row.taskId, tool }
        : { key, kind: 'tool', tool };
    }
    case 'runtimeContinuation':
      return { key, kind: 'system', tone: 'info', text: t("运行时续写"), detail: row.text };
    case 'summary':
      return { key, kind: 'system', tone: 'info', text: t("摘要：{{v0}}", { v0: row.topic }), detail: row.summary };
    case 'compressionPoint':
      return {
        key,
        kind: 'system',
        tone: 'info',
        text: t("上下文压缩：{{v0}}（覆盖消息数：{{v1}}，模型看到的是摘要）", { v0: row.topic, v1: row.coveredMessages }),
        detail: row.summary,
      };
    case 'other':
      return { key, kind: 'system', tone: 'info', text: row.label, detail: JSON.stringify(row.content, null, 2) };
  }
}

function liveRow(key: string, item: LiveItem, inActiveTurn = true): DisplayRow {
  switch (item.kind) {
    case 'message':
      // Commentary is assistant text in history too (src/host/history.rs),
      // so it is shown the same way while it streams.
      if (item.messageKind === 'reasoning') return { key, kind: 'thinking', text: item.text, streaming: !item.complete };
      if (item.messageKind === 'refusal') return { key, kind: 'refusal', text: item.text };
      return { key, kind: 'assistant', text: item.text, streaming: !item.complete };
    case 'tool': {
      const tool: ToolView = {
        callId: item.callId,
        name: item.toolName,
        argumentsPreview: item.argumentsPreview + (item.argumentsTruncated ? '…' : ''),
        // A live row of a FINISHED tail whose finish event never arrived
        // is an orphan: the turn is over, nothing is running. Only the
        // active turn's unfinished rows spin.
        running: inActiveTurn && item.outcome === undefined,
        live: true,
        readOnly: READ_ONLY_TOOLS.has(item.toolName),
        ...(item.taskId ? { taskId: item.taskId } : {}),
        ...(item.outcome ? { outcome: item.outcome } : {}),
        ...(item.elapsedMs !== undefined ? { elapsedMs: item.elapsedMs } : {}),
        // The finish event's own output preview: the error itself for a
        // failed call (the persisted payload stays history's truth), the
        // output text for a success. Absent on old kernels/replays — an
        // absent preview is NOT an empty output.
        ...(liveResultDisplay(item) ? { result: liveResultDisplay(item) } : {}),
      };
      return item.taskId && DELEGATIONS.has(item.toolName) && !delegationFailed(tool)
        ? { key, kind: 'delegation', taskId: item.taskId, tool }
        : { key, kind: 'tool', tool };
    }
    case 'notice':
      return { key, kind: 'system', tone: item.tone, text: item.text };
  }
}

/// Consecutive read-only tool rows become one group. A reasoning model
/// thinks before each call; thinking between two read-only calls joins the
/// group instead of splitting it.
function groupTools(rows: DisplayRow[]): DisplayRow[] {
  const out: DisplayRow[] = [];
  let run: DisplayRow[] = [];
  let thinking: DisplayRow[] = [];
  const flush = () => {
    const tools = run.flatMap(r => (r.kind === 'tool' ? [r.tool] : []));
    const first = run[0];
    if (tools.length >= 2 && first) out.push({ key: `g:${first.key}`, kind: 'toolGroup', tools, rows: run });
    else out.push(...run);
    out.push(...thinking);
    run = [];
    thinking = [];
  };
  for (const row of rows) {
    if (row.kind === 'tool' && row.tool.readOnly) {
      run.push(...thinking, row);
      thinking = [];
      continue;
    }
    if ((row.kind === 'thinking' || row.kind === 'hiddenReasoning') && run.length > 0) {
      thinking.push(row);
      continue;
    }
    flush();
    out.push(row);
  }
  flush();
  return out;
}

/// Text rows of the running turn that history already shows (the turn was
/// rebuilt from a snapshot after history was read) are left out. Tool rows
/// are NOT filtered here: they merge with history by callId in displayRows
/// regardless of how the turn started — a focus refresh or an attach can
/// put the same call in history and live at once, and the live terminal
/// state of a resultless persisted call must land on the history row
/// instead of being dropped or duplicated.
/// Rows of the history that belong to the active turn: everything
/// beyond the message boundary the turn was claimed at. An unknown
/// boundary (kernels before the field) proves nothing — in that case
/// the input match falls back to the whole history, the pre-fix shape,
/// because guessing would silently drop independent repeated input.
function turnHistory(state: TimelineState, turn: LiveTurn): HistoryItem[] {
  if (turn.beforeMessageId === undefined) return state.history;
  // Rows carry `sort = messageId * SCALE + index` with index ≥ 1, so
  // the boundary message's own rows sort ABOVE `id * SCALE` — the
  // comparison must anchor at the NEXT message's start, or the
  // boundary row itself leaks into the turn.
  return state.history.filter(item => item.sort >= (turn.beforeMessageId! + 1) * SCALE);
}

function unseen(state: TimelineState, items: LiveItem[]): LiveItem[] {
  const turn = state.activeTurn;
  if (!turn?.fromSnapshot) return items;
  // Dedup by IDENTITY only: a completed live message carries the id of
  // the persisted message it displays (`sourceMessageId`, wire-verified
  // in stream-wire.json / paged-wire.json) — the same committed row in
  // any loaded page means the live copy merges away, even when the
  // turn's input scrolled out of the newest page. Everything else is
  // unmatchable BY CONSTRUCTION: a streaming message has no committed
  // identity yet, and text equality with a different committed message
  // (a same-text answer of the same turn, or of an earlier one) is a
  // different exchange that must show.
  const committed = new Set<number>();
  for (const item of state.history) {
    const messageId = (item.row as { messageId?: number }).messageId;
    if (typeof messageId === 'number') committed.add(messageId);
  }
  return items.filter(item => {
    if (item.kind !== 'message') return true;
    return !(item.complete && item.sourceMessageId !== undefined && committed.has(item.sourceMessageId));
  });
}

/// The newest live state of one tool call, overlaid on its history row.
/// The persisted result is terminal and always wins: a row that already
/// carries one keeps it and only gains the outcome facts. The call's own
/// arguments and detail always stay the history row's — the live preview
/// is truncated and cannot replace them.
function overlayLiveTool(
  base: ToolView,
  item: Extract<LiveItem, { kind: 'tool' }>,
  inActiveTurn: boolean,
): ToolView {
  const terminal = base.result !== undefined;
  const overlaid: ToolView = {
    ...base,
    ...(item.taskId && !base.taskId ? { taskId: item.taskId } : {}),
    ...(item.elapsedMs !== undefined && base.elapsedMs === undefined ? { elapsedMs: item.elapsedMs } : {}),
    ...(terminal
      ? {}
      : {
          // Only the ACTIVE turn's unfinished live evidence keeps the
          // row running; a tail is a finished turn — its unfinished
          // calls are orphans, not spinning rows.
          running: inActiveTurn && item.outcome === undefined,
          ...(item.outcome !== undefined ? { outcome: item.outcome } : {}),
          // A resultless history row whose finish event arrives while the
          // row is visible gains the live preview; the persisted result
          // stays terminal and is never painted over.
          ...(liveResultDisplay(item) ? { result: liveResultDisplay(item) } : {}),
        }),
  };
  return overlaid;
}

export function displayRows(state: TimelineState): DisplayRow[] {
  // Newest live state per tool call, from tails and the active turn (the
  // active turn is newer). History rows of the same call are overlaid
  // with it and the live rows merge away — one row per call, at the
  // history position, never keyed on any content text.
  const liveTools = new Map<string, { item: Extract<LiveItem, { kind: 'tool' }>; inActiveTurn: boolean }>();
  const note = (inActiveTurn: boolean) => (item: LiveItem) => {
    if (item.kind !== 'tool') return;
    const before = liveTools.get(item.callId);
    // The active turn is newer than any tail: its entry always wins;
    // within one source the entry WITH an outcome is the latest fact.
    if (!before || (inActiveTurn && !before.inActiveTurn) ||
        (inActiveTurn === before.inActiveTurn &&
         (item.outcome !== undefined || before.item.outcome === undefined))) {
      liveTools.set(item.callId, { item, inActiveTurn });
    }
  };
  for (const tail of state.tails) if (!tail.merged) tail.items.forEach(note(false));
  state.activeTurn?.items.forEach(note(true));
  const coveredByHistory = new Set<string>();
  for (const item of state.history) {
    if (item.row.kind === 'toolCall' && liveTools.has(item.row.callId)) coveredByHistory.add(item.row.callId);
  }

  type Entry = { sort: number; order: number; rows: DisplayRow[] };
  const turnNow = state.activeTurn;
  const turnBoundary = turnNow?.beforeMessageId ?? 0;
  const entries: Entry[] = state.history.map((item, order) => {
    // Running evidence for a resultless history row: it belongs to the
    // CURRENT turn (its id is beyond the boundary the turn claimed). An
    // UNKNOWN boundary (kernels before the field) proves nothing — never
    // an excuse to spin rows of earlier turns.
    const messageId = (item.row as { messageId?: number }).messageId;
    const inTurn =
      turnNow != null &&
      turnNow.beforeMessageId !== undefined &&
      typeof messageId === 'number' &&
      messageId > turnBoundary;
    const row = historyRow(item.key, item.row, state.toolElapsedMs, inTurn);
    if (item.row.kind === 'toolCall' && (row.kind === 'tool' || row.kind === 'delegation')) {
      const live = liveTools.get(item.row.callId);
      if (live) {
        const merged = overlayLiveTool(row.tool, live.item, live.inActiveTurn);
        return {
          sort: item.sort,
          order,
          rows: [
            row.kind === 'delegation' && merged.taskId && DELEGATIONS.has(merged.name) && !delegationFailed(merged)
              ? { key: row.key, kind: 'delegation', taskId: merged.taskId, tool: merged }
              : { key: row.key, kind: 'tool', tool: merged },
          ],
        };
      }
    }
    return { sort: item.sort, order, rows: [row] };
  });
  const dropLive = (item: LiveItem) => item.kind !== 'tool' || !coveredByHistory.has(item.callId);
  for (const tail of state.tails) {
    const rows: DisplayRow[] = [];
    if (!tail.merged) {
      if (tail.userText) {
        rows.push(
          tail.origin === 'runtime_continuation'
            ? { key: `t:${tail.turnId}:user`, kind: 'system', tone: 'info', text: t("运行时续写"), detail: tail.userText }
            : { key: `t:${tail.turnId}:user`, kind: 'user', text: tail.userText },
        );
      }
      tail.items.filter(dropLive).forEach((item, index) => rows.push(liveRow(`t:${tail.turnId}:${index}`, item, false)));
    }
    rows.push({ key: `t:${tail.turnId}:tail`, kind: 'tail', tail });
    entries.push({ sort: tail.anchor, order: entries.length, rows });
  }
  for (const notice of state.notices) {
    entries.push({
      sort: notice.anchor,
      order: entries.length,
      rows: [{ key: notice.key, kind: 'system', tone: notice.tone, text: notice.text }],
    });
  }
  entries.sort((a, b) => a.sort - b.sort || a.order - b.order);
  const rows = entries.flatMap(entry => entry.rows);
  const turn = state.activeTurn;
  if (turn) {
    // A scheduled turn's input is a runtime continuation, never a user
    // bubble (§3.2) — the same text the history row `runtimeContinuation`
    // carries, so a snapshot-plus-history view must not show it twice.
    const scheduled = turn.origin === 'runtime_continuation';
    // The input row counts only when it lies beyond the turn boundary:
    // an identical text of an EARLIER turn is a different exchange —
    // otherwise re-sending the same text in a later turn would swallow
    // the new input row into the old one's history.
    const inputShown =
      turn.fromSnapshot &&
      turnHistory(state, turn).some(item =>
        scheduled
          ? item.row.kind === 'runtimeContinuation' && item.row.text === turn.text
          : item.row.kind === 'user' && item.row.text === turn.text,
      );
    if (!inputShown) {
      rows.push(
        scheduled
          ? { key: `a:${turn.turnId}:user`, kind: 'system', tone: 'info', text: t("运行时续写"), detail: turn.text }
          : { key: `a:${turn.turnId}:user`, kind: 'user', text: turn.text },
      );
    }
    unseen(state, turn.items).filter(dropLive).forEach((item, index) => rows.push(liveRow(`a:${turn.turnId}:${index}`, item)));
    rows.push({ key: `a:${turn.turnId}:status`, kind: 'status', turnId: turn.turnId });
  } else if (state.undo) {
    // After the newest row, whether or not this client saw the turn run.
    rows.push({ key: 'undo', kind: 'undo' });
  }
  for (const worker of state.workers) {
    if (!worker.address) continue;
    for (const question of worker.pendingQuestions) {
      rows.push({
        key: `q:${worker.taskId}:${question.requestId}`,
        kind: 'question',
        taskId: worker.taskId,
        address: worker.address,
        question,
        since: state.questionSince[questionKey(worker.taskId, question.requestId)] ?? 0,
      });
    }
  }
  return groupTools(attributeDelegations(rows, state));
}

/// Live worker state of a task is shown on one row only when attribution
/// is proven — never borrowed on suspicion. The proof rests on the
/// server-side invariant (src/tool/work_agent.rs): Queued goes out only
/// after create_pending succeeded, and create_pending rejects every
/// reuse of an existing task id, so exactly ONE real worker entry can
/// ever exist per id in a session — even when a first call failed with
/// the same id the model retries (the failure row is a plain tool row,
/// never a worker entry). Attribution therefore needs only:
///
///   1. The row is still open (no per-call terminal result of its own).
///   2. It is the ONLY open delegation row of its task — concurrent open
///      calls of one id are ambiguous, whichever races is invisible.
///   3. The worker list holds at most one entry for the task id. The
///      invariant makes a second entry impossible; this check is the
///      defensive backstop against legacy or foreign events.
///
/// Failed plain tool rows of the same id no longer block attribution:
/// they are per-call evidence of a DEAD call, and the single worker
/// entry provably belongs to the still-open row.
function attributeDelegations(rows: DisplayRow[], state: TimelineState): DisplayRow[] {
  const openCounts = new Map<string, number>();
  for (const row of rows) {
    if (row.kind === 'delegation' && delegationOpen(row.tool)) {
      openCounts.set(row.taskId, (openCounts.get(row.taskId) ?? 0) + 1);
    }
  }
  const workerCounts = new Map<string, number>();
  for (const worker of state.workers) {
    workerCounts.set(worker.taskId, (workerCounts.get(worker.taskId) ?? 0) + 1);
  }
  return rows.map(row => {
    if (row.kind !== 'delegation' || !delegationOpen(row.tool)) return row;
    const unique = openCounts.get(row.taskId) === 1 && (workerCounts.get(row.taskId) ?? 0) <= 1;
    return unique ? { ...row, workerAttributed: true } : row;
  });
}

/// A worker's activity as transcript rows: each tool call is one line with
/// what it does (its output stays in the task's event log), thinking is
/// folded, runs of read-only calls group as in the main transcript.
export function workerRows(worker: LiveWorker): DisplayRow[] {
  const running = workerRunning(worker);
  const rows = worker.activity.map((entry, index): DisplayRow => {
    const key = `w:${worker.taskId}:${index}`;
    const streaming = running && index === worker.activity.length - 1;
    switch (entry.kind) {
      case 'text':
        return { key, kind: 'assistant', text: entry.text, streaming };
      case 'thinking':
        return { key, kind: 'thinking', text: entry.text, streaming };
      case 'notice':
        return { key, kind: 'system', tone: 'info', text: entry.text };
      case 'tool': {
        const { tool } = entry;
        const open = tool.status === 'pending' || tool.status === 'in_progress';
        // A call still open when the worker ended never finished.
        const outcome =
          tool.status === 'failed'
            ? 'executionFailed'
            : tool.status === 'cancelled'
              ? 'stopped'
              : open && !running
                ? 'unfinished'
                : undefined;
        return {
          key: `w:${worker.taskId}:tool:${tool.id}`,
          kind: 'tool',
          tool: {
            callId: tool.id,
            name: tool.title,
            argumentsPreview: '',
            detail: tool.title,
            running: open && running,
            live: false,
            readOnly: tool.readOnly,
            ...(outcome ? { outcome } : {}),
          },
        };
      }
    }
  });
  return groupTools(rows);
}

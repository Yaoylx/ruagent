// Worker events, by the rules of the kernel's snapshot projection
// (src/host/projection.rs `apply_worker`), so a fresh attach and the
// accumulated state agree; the extra fields are display data.
import type { SessionEventNotification } from '../../protocol/generated/SessionEventNotification';
import type { WorkerActivityEntry } from '../../protocol/generated/WorkerActivityEntry';
import type { WorkerAddress } from '../../protocol/generated/WorkerAddress';
import type { WorkerPhase } from '../../protocol/generated/WorkerPhase';
import { ACTIVITY_BYTES, type LiveWorker, type TimelineState } from './types';
import { t } from '../../l10n/t';

export const sameAddress = (a?: WorkerAddress, b?: WorkerAddress) =>
  !!a && !!b && a.taskId === b.taskId && a.generation === b.generation;

/// The one transition table, mirroring src/worker/activity.rs
/// `WorkerTrack` fact for fact: terminal rows never move again, an
/// accepted question promotes the row to working, and waiting derives
/// from open questions — never a stored string.
const terminal = (phase: WorkerPhase) => phase.kind === 'finished' || phase.kind === 'error';
const running = (phase: WorkerPhase) => !terminal(phase);
const waiting = (worker: Pick<LiveWorker, 'phase' | 'pendingQuestions'>) =>
  !terminal(worker.phase) && worker.pendingQuestions.length > 0;
export const workerWaiting = waiting;
export const workerRunning = (worker: LiveWorker) => running(worker.phase);

/// The display label derivation, the exact legacy text per phase —
/// the wire no longer carries display strings, every end derives them.
export const workerStateLabel = (worker: Pick<LiveWorker, 'phase' | 'pendingQuestions'>): string => {
  if (worker.phase.kind === 'finished') {
    return { completed: t("已完成"), failed: t("失败"), needsReview: t("需要审查") }[worker.phase.status];
  }
  if (worker.phase.kind === 'error') return t("出错");
  if (waiting(worker)) return t("等你回答");
  return { queued: t("排队中"), running: t("运行中"), working: t("运行中") }[worker.phase.kind];
};

/// The last line that says something (a `---` rule is not activity).
const lastLine = (text: string) =>
  text
    .trimEnd()
    .split('\n')
    .findLast(line => /[\p{L}\p{N}]/u.test(line)) ?? '';

/// What the worker is doing now: its latest tool call, thinking, message
/// line or notice.
export function latestActivity(worker: LiveWorker): string {
  const entry = worker.activity[worker.activity.length - 1];
  if (!entry) return '';
  switch (entry.kind) {
    case 'tool':
      return entry.tool.title;
    case 'thinking':
      return workerRunning(worker) ? t("思考中…") : t("思考");
    case 'text':
      return lastLine(entry.text);
    case 'notice':
      return entry.text;
  }
}

type ActivityEvent = Extract<
  SessionEventNotification,
  { kind: 'worker/activityDelta' | 'worker/thinkingDelta' | 'worker/tool' | 'worker/activity' }
>;

const entryLength = (entry: WorkerActivityEntry) => (entry.kind === 'tool' ? entry.tool.title : entry.text).length;

/// Keeps the newest ~64 KiB, like the kernel (src/worker/activity.rs
/// `WorkerActivity::bound`): it counts UTF-8 bytes, this counts UTF-16
/// units, so near the limit the oldest entries kept may differ until the
/// next attach.
function bound(entries: WorkerActivityEntry[]): WorkerActivityEntry[] {
  let total = entries.reduce((sum, entry) => sum + entryLength(entry), 0);
  let dropped = 0;
  while (total > ACTIVITY_BYTES && dropped + 1 < entries.length) {
    total -= entryLength(entries[dropped]!);
    dropped += 1;
  }
  const kept = dropped > 0 ? entries.slice(dropped) : entries;
  const first = kept[0];
  if (total > ACTIVITY_BYTES && first && first.kind !== 'tool') {
    return [{ ...first, text: first.text.slice(first.text.length - ACTIVITY_BYTES) }, ...kept.slice(1)];
  }
  return kept;
}

/// src/worker/activity.rs `WorkerActivity::apply`: message text and thinking
/// extend the last entry of their kind, a tool call replaces the entry of
/// the same id, a notice is a new entry.
export function applyActivity(entries: WorkerActivityEntry[], event: ActivityEvent): WorkerActivityEntry[] {
  const last = entries[entries.length - 1];
  const extended = (entry: WorkerActivityEntry) => bound([...entries.slice(0, -1), entry]);
  switch (event.kind) {
    case 'worker/activityDelta':
      return last?.kind === 'text'
        ? extended({ kind: 'text', text: last.text + event.payload.text })
        : bound([...entries, { kind: 'text', text: event.payload.text }]);
    case 'worker/thinkingDelta':
      return last?.kind === 'thinking'
        ? extended({ kind: 'thinking', text: last.text + event.payload.text })
        : bound([...entries, { kind: 'thinking', text: event.payload.text }]);
    case 'worker/tool': {
      const tool = event.payload.tool;
      const index = entries.findLastIndex(entry => entry.kind === 'tool' && entry.tool.id === tool.id);
      if (index < 0) return bound([...entries, { kind: 'tool', tool }]);
      const next = entries.slice();
      next[index] = { kind: 'tool', tool };
      return bound(next);
    }
    case 'worker/activity':
      return bound([...entries, { kind: 'notice', text: event.payload.text }]);
  }
}

export const questionKey = (taskId: string, requestId: string) => `${taskId} ${requestId}`;

function updateLast(workers: LiveWorker[], taskId: string, change: (worker: LiveWorker) => LiveWorker | null) {
  for (let index = workers.length - 1; index >= 0; index -= 1) {
    const worker = workers[index];
    if (worker && worker.taskId === taskId) {
      const changed = change(worker);
      if (!changed) return workers;
      const next = workers.slice();
      next[index] = changed;
      return next;
    }
  }
  return workers;
}

export function applyWorkerEvent(
  state: TimelineState,
  event: SessionEventNotification,
  now: number,
): TimelineState | null {
  const update = (taskId: string, change: (worker: LiveWorker) => LiveWorker | null): TimelineState => ({
    ...state,
    workers: updateLast(state.workers, taskId, change),
  });
  switch (event.kind) {
    case 'worker/queued': {
      const p = event.payload;
      const worker: LiveWorker = {
        taskId: p.taskId,
        phase: { kind: 'queued' },
        activity: [],
        pendingQuestions: [],
        delegationPrompt: p.delegationPrompt,
        controlResults: [],
        ...(p.resumedFrom ? { resumedFrom: p.resumedFrom } : {}),
      };
      return { ...state, workers: [...state.workers, worker] };
    }
    case 'worker/prompt': {
      const p = event.payload;
      return update(p.taskId, w => ({ ...w, prompt: p.prompt }));
    }
    case 'worker/started': {
      const p = event.payload;
      return update(p.taskId, w =>
        terminal(w.phase) ? null : { ...w, phase: { kind: 'running' }, workerSessionId: p.sessionId },
      );
    }
    case 'worker/candidate': {
      const p = event.payload;
      return update(p.taskId, w => ({ ...w, candidate: p.candidate }));
    }
    case 'worker/finished': {
      const p = event.payload;
      return update(p.taskId, w => ({
        ...w,
        phase: { kind: 'finished', status: p.result.status },
        pendingQuestions: [],
        result: p.result,
      }));
    }
    case 'worker/failed': {
      const p = event.payload;
      return update(p.taskId, w => ({
        ...w,
        phase: { kind: 'error' },
        pendingQuestions: [],
        error: p.error,
      }));
    }
    case 'worker/controlResult': {
      const p = event.payload;
      return update(p.taskId, w => ({ ...w, controlResults: [...w.controlResults, p.text] }));
    }
    case 'worker/controlReady': {
      const p = event.payload;
      // The generation change invalidates the old generation's
      // questions AND their clocks — one fact, one place.
      let dropped: string[] = [];
      const next = update(p.address.taskId, w => {
        // A generation change invalidates every question of the old
        // generation — they can never resolve at the new address, and
        // the shared table drops them here rather than pinning the
        // row waiting forever (kernel activity.rs ControlReady).
        const generationChanged =
          w.address !== undefined && w.address.generation !== p.address.generation;
        if (generationChanged) dropped = w.pendingQuestions.map(q => q.requestId);
        return {
          ...w,
          address: p.address,
          pendingQuestions: generationChanged ? [] : w.pendingQuestions,
        };
      });
      if (dropped.length === 0) return next;
      const questionSince = { ...next.questionSince };
      for (const requestId of dropped) delete questionSince[questionKey(p.address.taskId, requestId)];
      return { ...next, questionSince };
    }
    case 'worker/activityDelta':
    case 'worker/thinkingDelta':
    case 'worker/tool':
    case 'worker/activity':
      // Live activity proves work in progress — but never resurrects a
      // terminal state, and an unanswered question keeps the worker
      // waiting (host projection and the phone SyncEngine follow the
      // same rule).
      return update(event.payload.taskId, w => {
        // The table gates the phase; an open question never blocks the
        // phase change — waiting derives from the questions themselves.
        const phase = terminal(w.phase) ? w.phase : ({ kind: 'working' } as WorkerPhase);
        return { ...w, phase, activity: applyActivity(w.activity, event) };
      });
    case 'worker/inputRequested': {
      const p = event.payload;
      // The timing clock joins the table ONLY inside the acceptance
      // gate — a rejected request (foreign generation, terminal row,
      // no control address) never starts a countdown for a question
      // the user will never see (the shared table's exact rule).
      let accepted = false;
      const next = update(p.address.taskId, w => {
        if (!sameAddress(w.address, p.address) || terminal(w.phase)) return null;
        accepted = true;
        return {
          ...w,
          phase: { kind: 'working' } as WorkerPhase,
          pendingQuestions: [...w.pendingQuestions, p.question],
        };
      });
      if (!accepted) return next;
      const key = questionKey(p.address.taskId, p.question.requestId);
      return { ...next, questionSince: { ...next.questionSince, [key]: now } };
    }
    case 'worker/inputResolved': {
      const p = event.payload;
      // Same gate for the clock's removal: an answer of ANOTHER
      // generation must not erase the live question's timing, exactly
      // as it must not delete the question itself.
      let resolved = false;
      const next = update(p.address.taskId, w => {
        if (!sameAddress(w.address, p.address)) return null;
        // The phase never moves here: the acceptance already set
        // working, and waiting derives from the remaining questions.
        const pendingQuestions = w.pendingQuestions.filter(q => q.requestId !== p.requestId);
        resolved = pendingQuestions.length !== w.pendingQuestions.length;
        return { ...w, pendingQuestions };
      });
      if (!resolved) return next;
      const questionSince = { ...next.questionSince };
      delete questionSince[questionKey(p.address.taskId, p.requestId)];
      return { ...next, questionSince };
    }
    default:
      return null;
  }
}

/// The workers that accept controls now: have an address, not finished.
/// Several run at once when the main agent dispatches them together.
export function activeWorkers(state: TimelineState): LiveWorker[] {
  return state.workers.filter(w => w.address && running(w.phase));
}

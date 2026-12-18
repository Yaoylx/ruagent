// User actions. Each one returns or throws the kernel's own error; the
// component that started it shows the error in place.
import { open as openDialog } from '@tauri-apps/plugin-dialog';
import { deleteNoticesOf } from './deleteNotice';
import type { DraftModelSelection } from '../protocol/generated/DraftModelSelection';
import type { WorkerAddress } from '../protocol/generated/WorkerAddress';
import type { WorkerAnswer } from '../protocol/generated/WorkerAnswer';
import type { WorkerControlKind } from '../protocol/generated/WorkerControlKind';
import type { KernelSessionStatus } from '../protocol/generated/KernelSessionStatus';
import type { MemoryScope } from '../protocol/generated/MemoryScope';
import { kernelRunning, useConnection, type CloseState } from '../store/connections';
import { invalidateContextReport, planKey, useInspector } from '../store/inspector';
import { beginReport, finishReport, type ReportTicket } from '../store/context-reports';
import {
  acceptDetail,
  acceptOverview,
  acceptPage,
  beginDetail,
  beginOverview,
  beginPage,
  beginPendingPage,
  classifyError,
  detailKeyOf,
  failDetail,
  failOverview,
  failPage,
  closeDetailIfCurrent,
  noteStale,
  registerConvergence,
  releaseContextView,
  selectionSurvives,
  viewOf,
  type DetailTarget,
  type Selection,
} from '../store/context-view';
import { pieceOf } from '../ui/context/layout';
import type { ItemsCursor } from '../protocol/generated/ItemsCursor';
import type { ItemsRequest } from '../protocol/generated/ItemsRequest';
import type { ItemsScope } from '../protocol/generated/ItemsScope';
import { dispatch, projectByKey, summaryOf, timeline, useSessions } from '../store/sessions';
import { useWorkers } from '../store/workers';
import { sessionDeleteConfirmed, decideMemory, describeError, request, type MemoryAction } from './client';

// —— Navigation intent (one credential for every async navigation).
// `navEpoch` counts EVERY navigation fact: the view, the selection and
// the in-page project pick. An async navigation action captures the
// epoch synchronously at its start — before any dialog or request — and
// compares it when the reply lands: any navigation in between, including
// leaving AND coming back to the same place, invalidates the result.
// Comparing end values cannot see an ABA round trip; the counter can.
// Intents of every kind share ONE ordering — latest-STARTED-wins:
// opening the dream session and picking a project directory are
// competing claims on where the user is going, and `beginIntent`
// invalidates every older intent the moment the newer one STARTS, not
// when it lands. An older reply arriving while the newer navigation is
// still in flight therefore changes nothing — no selection, no
// composer, no subscription — and cancelling the newer dialog cannot
// resurrect the older intent either: its seq is already consumed.
// User navigation invalidates in-flight intents through `navEpoch`,
// which counts every store-level navigation (view, selection, in-page
// pick). Intent applications themselves never need suppressing: only
// the LATEST intent can ever apply, and applying it is what the user
// sees as their own action.
let navEpochValue = 0;
let navMarker = '';
useSessions.subscribe(state => {
  const marker = `${state.view}|${state.selection.kind}|${state.selection.kind === 'none' ? '' : state.selection.projectKey}:${state.selection.kind === 'session' ? state.selection.sessionId : ''}|${state.dreamTargetKey ?? ''}`;
  if (marker !== navMarker) {
    navMarker = marker;
    navEpochValue += 1;
  }
});
const navEpoch = () => navEpochValue;
let navIntentSeq = 0;
function beginIntent(): { valid: () => boolean } {
  navIntentSeq += 1;
  const seq = navIntentSeq;
  const epoch = navEpoch();
  return {
    valid: () => seq === navIntentSeq && navEpoch() === epoch,
  };
}
import { attach, managedIds, reconcileManaged, serializeManaged } from './managed';
import { beginCreate, endCreate } from './attach';
import { loadNewest, loadProjects, loadSessions, projectOf, refreshNewest } from './catalog';
import { t } from '../l10n/t';

export async function loadConfig(root: string, force = false) {
  const before = useSessions.getState().configs[root];
  if (!force && (before?.value || before?.loading)) return;
  useSessions.setState(state => ({ configs: { ...state.configs, [root]: { ...state.configs[root], loading: true } } }));
  try {
    const value = await request('kernel/config', { cwd: root });
    useSessions.setState(state => ({ configs: { ...state.configs, [root]: { value, loading: false } } }));
  } catch (error) {
    useSessions.setState(state => ({
      configs: { ...state.configs, [root]: { ...state.configs[root], loading: false, error: describeError(error) } },
    }));
  }
}

const setLoadError = (sessionId: string, message: string | null) =>
  useSessions.setState(state => {
    const loadErrors = { ...state.loadErrors };
    if (message === null) delete loadErrors[sessionId];
    else loadErrors[sessionId] = message;
    return { loadErrors };
  });

/// Hosts a session this kernel does not host yet: `session/open` takes the
/// lock, `attach` follows it, then the worker list loads. One call per
/// session at a time: selecting it and sending to it share the pending one.
/// On failure the session's `loadErrors` keeps the error next to its
/// history and the list is refreshed to the owner the kernel sees now.
const hosting = new Map<string, Promise<void>>();

/// Whether a `session/open`+attach round is currently in flight for the
/// session. The sidebar's delete button consults this: a deletion racing
/// an open would either fail with SESSION_OWNED or delete underneath a
/// half-hosted session, so it is disabled instead.
export function isHosting(sessionId: string): boolean {
  return !!useSessions.getState().hostingIds[sessionId];
}

export function hostSession(projectKey: string, sessionId: string): Promise<void> {
  const pending = hosting.get(sessionId);
  if (pending) return pending;
  const task = (async () => {
    // A daemon-managed session's open+attach is the coordinator's
    // subscribe flow itself (§5): it attaches while viewed, opens first
    // when the daemon does not host the session yet, and everything is
    // serialized against navigation, catalogs and resyncs. Triggering
    // it here joins the same chain instead of running a second path.
    if (managedIds.has(sessionId)) {
      reconcileManaged(sessionId);
      await serializeManaged(sessionId, async () => undefined);
      if (timeline(sessionId)?.attached) void loadWorkerList(sessionId);
      return;
    }
    try {
      await request('session/open', { projectKey, sessionId });
    } finally {
      void loadSessions(projectKey);
    }
    await attach(sessionId);
    void loadWorkerList(sessionId);
  })();
  hosting.set(sessionId, task);
  useSessions.setState(state => ({ hostingIds: { ...state.hostingIds, [sessionId]: true } }));
  const clear = () => {
    if (hosting.get(sessionId) === task) hosting.delete(sessionId);
    useSessions.setState(state => {
      const hostingIds = { ...state.hostingIds };
      delete hostingIds[sessionId];
      return { hostingIds };
    });
  };
  task.then(clear, clear);
  task.catch(error => setLoadError(sessionId, describeError(error)));
  return task;
}

/// History shows without a lock; a free session (stopped, or its terminal
/// died with the lock) is hosted at once so it can be used right away. A
/// session a live terminal or another host holds stays read-only.
export async function selectSession(projectKey: string, sessionId: string) {
  await selectSessionImpl(projectKey, sessionId);
}

async function selectSessionImpl(projectKey: string, sessionId: string, withSelection?: Partial<import('../store/sessions').SessionsState>) {
  if (!kernelRunning(useConnection.getState())) return;
  projectOf.set(sessionId, projectKey);
  useSessions.setState({ selection: { kind: 'session', projectKey, sessionId }, view: 'main', ...withSelection });
  setLoadError(sessionId, null);
  const root = projectByKey(useSessions.getState(), projectKey)?.root;
  if (root) void loadConfig(root);
  const state = timeline(sessionId);
  const owner = summaryOf(projectKey, sessionId)?.owner;
  if (owner?.kind === 'thisServer' && !state?.attached) {
    try {
      await attach(sessionId);
    } catch (error) {
      setLoadError(sessionId, describeError(error));
    }
  } else if ((owner?.kind === 'none' || owner?.kind === 'stale') && !state?.attached) {
    void hostSession(projectKey, sessionId);
  }
  try {
    if (!timeline(sessionId)?.historyLoaded || !timeline(sessionId)?.attached) await loadNewest(sessionId);
  } catch (error) {
    setLoadError(sessionId, describeError(error));
  }
  if (timeline(sessionId)?.attached) void loadWorkerList(sessionId);
}

/// Sends a message: creates the session (first message of a new one),
/// hosts a still unattached one (`session/open`, D1), or starts a turn.
/// Usually the selection already hosted it; this joins the same request.
export async function send(text: string): Promise<void> {
  const selection = useSessions.getState().selection;
  if (selection.kind === 'new') {
    await create(selection.root, text, selection.draftModel, selection.isolation);
    return;
  }
  if (selection.kind !== 'session') throw new Error(t("没有选中会话"));
  const { projectKey, sessionId } = selection;
  if (!timeline(sessionId)?.attached) await hostSession(projectKey, sessionId);
  await request('turn/start', { sessionId, text });
}

async function create(root: string, prompt: string, draftModel?: DraftModelSelection, isolation?: 'worktree') {
  beginCreate();
  let created: string | null = null;
  useSessions.setState({ createError: null });
  try {
    const result = await request('session/create', {
      cwd: root,
      prompt,
      ...(draftModel ? { model: draftModel } : {}),
      ...(isolation ? { isolation: 'worktree' as const } : {}),
    });
    created = result.sessionId;
    projectOf.set(created, result.projectKey);
    dispatch(created, { type: 'attached', snapshot: result.snapshot, now: Date.now() });
    // A new session had no messages before this turn; the turn's own rows
    // come from history when it finishes.
    dispatch(created, {
      type: 'history',
      page: { rows: [], hasMoreBefore: false, legacyFormat: false },
      mode: 'newest',
    });
    useSessions.setState({ selection: { kind: 'session', projectKey: result.projectKey, sessionId: created } });
  } catch (error) {
    useSessions.setState({ createError: { root, message: describeError(error) } });
    void loadConfig(root, true);
    throw error;
  } finally {
    endCreate(created);
  }
  void loadProjects();
  void loadWorkerList(created);
}

const setClosing = (sessionId: string, state: CloseState | null) =>
  useConnection.setState(s => {
    const closing = { ...s.closing };
    if (state === null) delete closing[sessionId];
    else closing[sessionId] = state;
    return { closing };
  });

/// Closes a session this kernel hosts (D10): the lock is released, the
/// session is stopped and a terminal can resume it. While a turn, a worker
/// or a question is open it asks first, like quitting. `recheck`: waiting
/// for the running work to end.
export async function closeSession(sessionId: string, recheck = false) {
  if (!recheck) setClosing(sessionId, { phase: 'checking' });
  try {
    const status = (await request('kernel/status', {})).find(s => s.sessionId === sessionId);
    const busy = status && (status.turnRunning || status.activeWorkers.length > 0 || status.pendingQuestions > 0);
    if (status && busy) {
      setClosing(sessionId, { phase: recheck ? 'waiting' : 'confirm', status });
      return;
    }
    await closeNow(sessionId, false);
  } catch (error) {
    setClosing(sessionId, { phase: 'error', message: describeError(error) });
  }
}

export async function closeNow(sessionId: string, cancelWorkers: boolean) {
  setClosing(sessionId, { phase: 'closing' });
  try {
    await request('session/close', { sessionId, cancelWorkers });
  } catch (error) {
    setClosing(sessionId, { phase: 'error', message: describeError(error) });
    return;
  }
  dispatch(sessionId, { type: 'detached' });
  setClosing(sessionId, null);
  const projectKey = projectOf.get(sessionId);
  if (projectKey) await loadSessions(projectKey);
  await refreshNewest(sessionId).catch(error => setLoadError(sessionId, describeError(error)));
}

export const waitThenClose = (sessionId: string, status: KernelSessionStatus) => setClosing(sessionId, { phase: 'waiting', status });
export const cancelClose = (sessionId: string) => setClosing(sessionId, null);

/// Goes back to before the latest turn; the kernel refuses with its reason
/// when it cannot. The message returns to the composer through `turn/undone`.
export const undoTurn = (sessionId: string, targetTurnId?: string) =>
  request('turn/undo', targetTurnId === undefined ? { sessionId } : { sessionId, targetTurnId });

/// Stop carries the identity of what it should stop (plan §8.2): the
/// turn's `turnId` from the attach snapshot + `turn/*` events, or the
/// running admin operation's `adminOpId` — a stale turnId can never land
/// on the next turn (the kernel answers TURN_MISMATCH, the UI retries).
export async function stop(sessionId: string) {
  const tl = timeline(sessionId);
  const target = tl?.activeTurn
    ? { turnId: tl.activeTurn.turnId }
    : tl?.adminRunning
      ? { adminOpId: tl.adminRunning.opId }
      : null;
  if (!target) throw new Error(t("会话还没有快照，不能定向停止"));
  return request('turn/stop', { sessionId, target });
}

export async function control(sessionId: string, address: WorkerAddress, kind: WorkerControlKind, text?: string) {
  return request('worker/control', { sessionId, address, kind, ...(text === undefined ? {} : { text }) });
}

export async function answer(sessionId: string, address: WorkerAddress, requestId: string, value: WorkerAnswer) {
  return request('worker/answer', { sessionId, address, requestId, answer: value });
}

export async function rename(projectKey: string, sessionId: string, title: string) {
  await request('session/rename', { projectKey, sessionId, title });
  await loadSessions(projectKey);
}

export const listModels = (sessionId: string) => request('model/list', { sessionId });
export const switchModel = (sessionId: string, providerId: string, modelId: string, confirmed: boolean) =>
  request('model/switch', { sessionId, providerId, modelId, confirmed });
export const setEffort = (sessionId: string, effort: string | null) => request('model/setEffort', { sessionId, effort });

export async function loadWorkerList(sessionId: string) {
  if (!timeline(sessionId)?.attached) return;
  useWorkers.setState(s => ({ lists: { ...s.lists, [sessionId]: { ...s.lists[sessionId], loading: true } } }));
  try {
    const value = await request('worker/list', { sessionId });
    useWorkers.setState(s => ({ lists: { ...s.lists, [sessionId]: { value, loading: false } } }));
  } catch (error) {
    useWorkers.setState(s => ({ lists: { ...s.lists, [sessionId]: { ...s.lists[sessionId], loading: false, error: describeError(error) } } }));
  }
}

export async function loadTaskDetail(sessionId: string, taskId: string) {
  useWorkers.setState(s => ({ details: { ...s.details, [taskId]: { ...s.details[taskId], loading: true } } }));
  try {
    const value = await request('worker/get', { sessionId, taskId });
    useWorkers.setState(s => ({ details: { ...s.details, [taskId]: { value, loading: false } } }));
  } catch (error) {
    useWorkers.setState(s => ({ details: { ...s.details, [taskId]: { ...s.details[taskId], loading: false, error: describeError(error) } } }));
  }
}

export const recover = (sessionId: string, taskId: string) => request('worker/recover', { sessionId, taskId });

export async function loadPlans(projectKey: string) {
  useInspector.setState(s => ({ plans: { ...s.plans, [projectKey]: { ...s.plans[projectKey], loading: true } } }));
  try {
    const value = await request('plans/list', { projectKey });
    useInspector.setState(s => ({ plans: { ...s.plans, [projectKey]: { value, loading: false } } }));
  } catch (error) {
    useInspector.setState(s => ({ plans: { ...s.plans, [projectKey]: { ...s.plans[projectKey], loading: false, error: describeError(error) } } }));
  }
}

export async function loadPlanText(projectKey: string, name: string) {
  const key = planKey(projectKey, name);
  useInspector.setState(s => ({ planTexts: { ...s.planTexts, [key]: { ...s.planTexts[key], loading: true } } }));
  try {
    const value = await request('plans/read', { projectKey, name });
    useInspector.setState(s => ({ planTexts: { ...s.planTexts, [key]: { value, loading: false } } }));
  } catch (error) {
    useInspector.setState(s => ({ planTexts: { ...s.planTexts, [key]: { ...s.planTexts[key], loading: false, error: describeError(error) } } }));
  }
}

export async function loadContextReport(sessionId: string) {
  if (!timeline(sessionId)?.attached) return;
  let ticket: ReportTicket | undefined;
  useInspector.setState(s => {
    const old = s.contextReports[sessionId];
    if (!old) return s;
    const next = beginReport(old);
    ticket = next.ticket;
    return { contextReports: { ...s.contextReports, [sessionId]: next.state } };
  });
  if (!ticket) return;
  const started = ticket;
  const finish = (result: Parameters<typeof finishReport>[2]) => useInspector.setState(s => {
    const old = s.contextReports[sessionId];
    if (!old) throw new Error('context/report state disappeared during request');
    return { contextReports: { ...s.contextReports,
      [sessionId]: finishReport(old, started, result) } };
  });
  try {
    finish({ value: await request('context/report', { sessionId, retryFailed: started.retryFailed }) });
  } catch (error) {
    finish({ error: describeError(error) });
  }
  const current = useInspector.getState().contextReports[sessionId];
  if (timeline(sessionId)?.attached && current?.needed && current.dirty) {
    await loadContextReport(sessionId);
  }
}

export async function refreshContextReport(sessionId: string) {
  const current = timeline(sessionId);
  if (!current?.attached) return;
  invalidateContextReport(sessionId, current.epoch, current.seq);
  useInspector.setState(s => ({ contextReports: { ...s.contextReports,
    [sessionId]: { ...s.contextReports[sessionId]!, retryFailed: true } } }));
  await loadContextReport(sessionId);
}

// ---- context projection: the page reads hosted state only, only while
// open. Overview fetches merge like the report's; pages and details carry
// the revision they are read at and are dropped wholesale when anything
// moved (ticket, epoch, selection or revision mismatch). Every transition
// ends in `afterViewChange`, so convergence never depends on which
// response landed last.

// Every invalidation converges through this hook — the store cannot
// import the actions layer, so it calls back through the registration.
registerConvergence(afterViewChange);

const PROJECTION_PAGE_LIMIT = 40;

export async function loadContextProjection(sessionId: string, epoch: string | null) {
  const started = beginOverview(sessionId, epoch);
  if (!started) return;
  try {
    const value = await request('context/projection', { sessionId });
    acceptOverview(sessionId, started.ticket, epoch, value);
  } catch (error) {
    failOverview(sessionId, started.ticket, epoch, classifyError(error));
  }
  afterViewChange(sessionId, epoch);
}

/// The consequences of every store transition: a dirty overview refetches
/// (the merge loop), a buffered revision completes its page before the
/// swap, and an expanded detail is re-requested at the revision it is
/// shown at.
export function afterViewChange(sessionId: string, epoch: string | null) {
  const view = viewOf(sessionId);
  if (!view || view.epoch !== epoch) return;
  if (view.overview.dirty && !view.overview.loading) {
    void loadContextProjection(sessionId, epoch);
    return;
  }
  if (
    view.pending?.overview &&
    view.selection &&
    selectionSurvives(view.pending.overview, view.selection) &&
    !view.pending.page &&
    !view.page.loading &&
    // One automatic attempt per revision: a failure is shown as the
    // page error instead of retrying forever.
    view.page.pendingAttemptedAt !== view.pending.overview.revision
  ) {
    const selection = view.selection;
    const started = beginPendingPage(sessionId, epoch);
    if (started) void fetchProjectionPage(sessionId, epoch, started.ticket, started.revision, selection);
  }
  if (
    view.detailTarget &&
    view.shown &&
    !view.detail.loading &&
    view.detail.value?.revision !== view.shown.overview.revision &&
    // One automatic attempt per revision: a failure is shown instead
    // of looping; the next swap re-arms exactly one re-request.
    view.detail.attemptedAt !== view.shown.overview.revision
  ) {
    const target = view.detailTarget;
    const started = beginDetail(sessionId, epoch, target);
    if (started) void fetchProjectionDetail(sessionId, epoch, started.ticket, started.revision, target);
  }
}

async function fetchProjectionPage(
  sessionId: string,
  epoch: string | null,
  ticket: number,
  revision: string,
  selection: Selection,
) {
  try {
    const result = await request('context/projectionItems', {
      sessionId,
      expectedRevision: revision,
      request: { kind: 'page', scope: selection.scope, cursor: selection.cursor, limit: PROJECTION_PAGE_LIMIT },
    });
    if (result.kind === 'stale') {
      noteStale(sessionId, epoch, ticket, result);
    } else if (result.kind === 'page') {
      acceptPage(sessionId, ticket, epoch, result);
    }
  } catch (error) {
    failPage(sessionId, ticket, epoch, classifyError(error));
  }
  afterViewChange(sessionId, epoch);
}

async function fetchProjectionDetail(
  sessionId: string,
  epoch: string | null,
  ticket: number,
  revision: string,
  target: DetailTarget,
) {
  try {
    const result = await request('context/projectionItems', {
      sessionId,
      expectedRevision: revision,
      request: target.request,
    });
    if (result.kind === 'stale') {
      noteStale(sessionId, epoch, ticket, result);
    } else if (result.kind === 'rows' || result.kind === 'summary') {
      acceptDetail(sessionId, ticket, epoch, result, target.key);
    }
  } catch (error) {
    const rpc = (error as { rpc?: { code?: number } })?.rpc;
    if (rpc?.code === -32602) {
      // The message/call/block does not exist at this revision — it
      // genuinely went away. The expansion closes ONLY when this answer
      // still owns the detail slot: a late invalid_params of an older
      // request must never close the detail the user opened afterwards.
      closeDetailIfCurrent(sessionId, ticket, epoch);
    } else {
      failDetail(sessionId, ticket, epoch, classifyError(error));
    }
  }
  afterViewChange(sessionId, epoch);
}

/// User navigation: select a scope and cursor within the displayed
/// revision. `pieceBlockId` is the covering block of the piece the
/// selection was made on — the cross-revision survival key.
export function selectProjectionPage(
  sessionId: string,
  epoch: string | null,
  scope: ItemsScope,
  cursor: ItemsCursor,
  pieceBlockId?: string | null,
  focusMessageId?: number,
) {
  const selection: Selection = { scope, cursor, pieceBlockId, ...(focusMessageId !== undefined ? { focusMessageId } : {}) };
  const started = beginPage(sessionId, epoch, selection);
  if (started) void fetchProjectionPage(sessionId, epoch, started.ticket, started.revision, selection);
}

export function openProjectionDetail(sessionId: string, epoch: string | null, request: ItemsRequest) {
  const target: DetailTarget = { key: detailKeyOf(request), request };
  const started = beginDetail(sessionId, epoch, target);
  if (started) void fetchProjectionDetail(sessionId, epoch, started.ticket, started.revision, target);
}

export function closeProjectionDetail(sessionId: string, epoch: string | null) {
  beginDetail(sessionId, epoch, undefined);
}

/// Jump a piece selection exactly onto a message: the piece is located by
/// binary search over the overview, the cursor centers the message — never
/// a blind walk through hundreds of entries.
export function jumpProjectionToMessage(sessionId: string, epoch: string | null, messageId: number) {
  const overview = viewOf(sessionId)?.shown?.overview;
  if (!overview) return;
  const index = pieceOf(overview, messageId);
  const piece = index !== undefined ? overview.pieces[index] : undefined;
  if (!piece) return;
  selectProjectionPage(
    sessionId,
    epoch,
    piece.blockId
      ? { kind: 'block', blockId: piece.blockId }
      : { kind: 'piece', startId: piece.startId, endId: piece.endId },
    { kind: 'around', id: messageId },
    piece.blockId,
    messageId,
  );
}

export { releaseContextView };

export async function loadMemory(sessionId: string) {
  useInspector.setState(s => ({ memory: { ...s.memory, [sessionId]: { ...s.memory[sessionId], loading: true } } }));
  try {
    const value = await request('memory/list', { sessionId });
    useInspector.setState(s => ({ memory: { ...s.memory, [sessionId]: { value, loading: false } } }));
  } catch (error) {
    useInspector.setState(s => ({ memory: { ...s.memory, [sessionId]: { ...s.memory[sessionId], loading: false, error: describeError(error) } } }));
  }
}

export async function searchMemory(sessionId: string, query: string) {
  useInspector.setState(s => ({ memorySearch: { ...s.memorySearch, [sessionId]: { query, result: { loading: true } } } }));
  try {
    const value = await request('memory/search', { sessionId, query });
    useInspector.setState(s => ({ memorySearch: { ...s.memorySearch, [sessionId]: { query, result: { value, loading: false } } } }));
  } catch (error) {
    useInspector.setState(s => ({
      memorySearch: { ...s.memorySearch, [sessionId]: { query, result: { loading: false, error: describeError(error) } } },
    }));
  }
}

/// Accept, reject or revoke through the shell's native dialog (D3).
export async function decide(sessionId: string, id: string, action: MemoryAction, scope?: MemoryScope) {
  const outcome = await decideMemory({ sessionId, id, action, ...(scope ? { scope } : {}) });
  if (!outcome.cancelled) await loadMemory(sessionId);
  return outcome;
}

/// The folder picker; a folder without sessions becomes a draft project.
/// The config reply is slow enough for the user to navigate elsewhere —
/// the draft and its config cache always land, but the SELECTION change
/// (which jumps the view back to main) is applied only when nothing else
/// was selected in the meantime: a late reply must never steal the view.
export async function pickProject(): Promise<string | null> {
  if (!kernelRunning(useConnection.getState())) return null;
  // The intent credential is captured BEFORE the dialog even opens:
  // leaving the page, picking another source in it or choosing any
  // session while the directory picker and the config request run
  // invalidates the outcome — including a round trip back to the exact
  // same view and selection, which value comparison cannot see.
  const intent = beginIntent();
  const picked = await openDialog({ directory: true, multiple: false, title: t("选择项目目录") });
  if (typeof picked !== 'string' || !kernelRunning(useConnection.getState())) return null;
  const config = await request('kernel/config', { cwd: picked });
  const valid = intent.valid();
  // The config and draft caches always land; the navigation only while
  // the intent is still the latest uncontested one — and only then does
  // it count as an application that supersedes older in-flight intents.
  const write = () =>
    useSessions.setState(state => {
      const known = state.projects.value?.some(p => p.key === config.projectKey) || state.drafts.some(d => d.key === config.projectKey);
      return {
        configs: { ...state.configs, [config.projectRoot]: { value: config, loading: false } },
        drafts: known
          ? state.drafts
          : [...state.drafts, { key: config.projectKey, root: config.projectRoot, displayName: config.projectDisplayName }],
        ...(valid
          ? {
              selection: { kind: 'new' as const, projectKey: config.projectKey, root: config.projectRoot },
              view: 'main' as const,
            }
          : {}),
        createError: null,
      };
    });
  write();
  return config.projectKey;
}

/// Tail fork of a session: `session/fork`, then refresh the list and select
/// the stopped child. `isolation` forks into a new isolated checkout —
/// only committed content of the current checkout travels.
export async function forkSession(projectKey: string, sessionId: string, isolation?: 'worktree') {
  const result = await request('session/fork', {
    projectKey,
    sessionId,
    ...(isolation ? { isolation: 'worktree' as const } : {}),
  });
  await loadSessions(projectKey);
  await selectSession(projectKey, result.sessionId);
}

/// Opens the continuous dream session of a source project (§5): the
/// dreaming workspace is a project of its own (never in `project/list`),
/// so its session list is pulled explicitly, then the normal selection
/// path takes over — attach when this kernel already hosts it,
/// `session/open` otherwise, same interaction as any session. Returning
/// to the dreaming page restores `dreamSourceProjectKey`.
///
/// The session is daemon-managed BY CONSTRUCTION, so it is registered
/// before anything async happens — otherwise a cold open would slip down
/// the ordinary path and could subscribe after the user navigated away.
/// The selection is applied only if the user has not navigated elsewhere
/// while the list was loading: a late reply must never steal navigation.
export async function viewDreamSession(sourceProjectKey: string, dreamingKey: string, sessionId: string) {
  managedIds.add(sessionId);
  projectOf.set(sessionId, dreamingKey);
  // The intent credential covers every way out: leaving or re-entering
  // the page (ABA included), picking another source in it, selecting a
  // session or a draft, and a newer click on 打开做梦会话 itself. The
  // source project is NOT recorded up front — a cancelled open must not
  // leave the next session's source behind: `dreamSourceProjectKey`
  // only ever exists for the session that is ACTUALLY selected, set in
  // the same store write as the selection itself.
  const intent = beginIntent();
  await loadSessions(dreamingKey);
  if (!intent.valid()) return;
  // The selection and the source project land in ONE store write: the
  // source only ever exists for the dream session actually being
  // selected, so ⌘N and the page's return target always follow the
  // session the user is really looking at. The application supersedes
  // every older in-flight intent of any kind — a newer confirmed one
  // has not applied yet, or this intent would have been invalid.
  await selectSessionImpl(dreamingKey, sessionId, { dreamSourceProjectKey: sourceProjectKey });
}

/// Deletes a session through the shell's native confirmation dialog. Only
/// when the selection is still this session afterwards is it cleared; the
/// timeline cache of the id is dropped and the list refreshed either way.
/// Retained branches and leftover directories surface as dismissable
/// notices that outlive the session.
export async function deleteSession(projectKey: string, sessionId: string) {
  const answer = await sessionDeleteConfirmed(projectKey, sessionId);
  if (answer.cancelled) return;
  const result = answer.result;
  useSessions.setState(state => {
    const timelines = { ...state.timelines };
    delete timelines[sessionId];
    const deleteNotices = { ...state.deleteNotices };
    // The command must be runnable as copied: the real project root,
    // shell-quoted, never a placeholder. Every fact of the outcome is
    // surfaced — a retained branch, the leftover and the warnings can
    // coexist and none may be dropped.
    const projectRoot = state.projects.value?.find(p => p.key === projectKey)?.root;
    const notices = deleteNoticesOf(result, projectRoot);
    if (notices.length > 0) deleteNotices[sessionId] = notices;
    const selection = state.selection;
    const clearSelection =
      selection.kind === 'session' && selection.sessionId === sessionId
        ? ({ kind: 'none' } as const)
        : selection;
    return { timelines, deleteNotices, selection: clearSelection };
  });
  await loadSessions(projectKey);
}

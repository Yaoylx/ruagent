// What follows applied events and shell messages: merging finished turns
// from history, refreshing lists, the quit flow. System notifications are
// NOT posted here (plan stop-notifications): the daemon delivers them
// through the desktop bundle's own poster, whether this window is open or
// not — a client-side banner would duplicate them.
import type { SessionEventNotification } from '../protocol/generated/SessionEventNotification';
import { kernelRunning, reportError, useConnection } from '../store/connections';
import { invalidateContextView, undoContextView } from '../store/context-view';
import { useInspector } from '../store/inspector';
import { dispatch, timeline, useSessions } from '../store/sessions';
import { questionKey } from '../store/timeline';
import { useWorkers } from '../store/workers';
import { closeSession, loadConfig, loadPlans, loadTaskDetail, loadWorkerList, pickProject, selectSession } from './actions';
import { projectByKey } from '../store/sessions';
import { describeError, quitConfirmed, request } from './client';
import { loadNewest, loadProjects, loadSessions, projectOf, refreshNewest } from './catalog';
import { resync } from './managed';

const merging = new Set<string>();

/// Replaces a finished turn's event-built rows with its history rows; the
/// range is paged backwards from `to` until `from` is covered.
async function mergeTurn(sessionId: string, turnId: string) {
  const key = `${sessionId} ${turnId}`;
  const tail = timeline(sessionId)?.tails.find(t => t.turnId === turnId);
  const projectKey = projectOf.get(sessionId);
  if (merging.has(key) || !tail?.messageIds || !projectKey) return;
  merging.add(key);
  const { from, to } = tail.messageIds;
  try {
    let before = to + 1;
    while (before > from) {
      const limit = Math.min(100, before - from);
      const page = await request('session/history', { projectKey, sessionId, beforeMessageId: before, limit });
      dispatch(sessionId, { type: 'history', page, mode: 'range' });
      if (page.firstMessageId === undefined || !page.hasMoreBefore) break;
      before = page.firstMessageId;
    }
    dispatch(sessionId, { type: 'turnMerged', turnId });
    if (timeline(sessionId)?.needsHistoryReload) await loadNewest(sessionId);
  } catch (error) {
    dispatch(sessionId, { type: 'mergeFailed', turnId, error: describeError(error) });
  } finally {
    merging.delete(key);
  }
  for (const taskId of tail.taskIds) void loadTaskDetail(sessionId, taskId);
}

const WORKER_KINDS = new Set(['worker/queued', 'worker/started', 'worker/finished', 'worker/failed', 'worker/candidate']);
const listTimers = new Map<string, ReturnType<typeof setTimeout>>();

function refreshWorkersSoon(sessionId: string) {
  const timer = listTimers.get(sessionId);
  if (timer) clearTimeout(timer);
  listTimers.set(
    sessionId,
    setTimeout(() => {
      listTimers.delete(sessionId);
      void loadWorkerList(sessionId);
    }, 250),
  );
}

export function afterEvents(sessionId: string, events: SessionEventNotification[]) {
  const state = timeline(sessionId);
  if (!state) return;
  if (state.needsResync) void resync(sessionId);
  for (const turnId of state.pendingMerges) void mergeTurn(sessionId, turnId);
  let workers = false;
  let sessions = false;
  for (const event of events) {
    if (WORKER_KINDS.has(event.kind)) workers = true;
    if (event.kind === 'turn/finished' || event.kind === 'host/status') sessions = true;
    // A finished turn's committed writes invalidate the projection page's
    // overview — one merged re-read, not one per step.
    if (event.kind === 'turn/finished') invalidateContextView(sessionId, state.epoch);
    // The undone turn's rows are gone; read what the context holds now.
    if (event.kind === 'turn/undone') {
      void loadNewest(sessionId);
      // Undo moves content backwards: selection, page and detail of the
      // old era are meaningless even where ids repeat.
      undoContextView(sessionId, state.epoch);
    }
    if (event.kind === 'worker/finished' || event.kind === 'worker/failed') {
      const taskId = event.payload.taskId;
      if (useWorkers.getState().details[taskId]) void loadTaskDetail(sessionId, taskId);
      const projectKey = projectOf.get(sessionId);
      // Refresh the plans list when it was read, and when the plans tab
      // of this session is open (it may have been read before the plan).
      const open = useInspector.getState().bySession[sessionId]?.tab === 'plans';
      if (projectKey && (open || useInspector.getState().plans[projectKey])) void loadPlans(projectKey);
    }
  }
  if (workers) refreshWorkersSoon(sessionId);
  const projectKey = projectOf.get(sessionId);
  if (sessions && projectKey) void loadSessions(projectKey);
  const changed = sessions || workers || events.some(e => e.kind === 'worker/inputResolved');
  const quit = useConnection.getState().quit;
  if (quit.phase === 'waiting' && changed) void requestQuit(true);
  if (useConnection.getState().closing[sessionId]?.phase === 'waiting' && changed) void closeSession(sessionId, true);
}

/// The oldest open question of any session: select it and scroll to it.
export function jumpToQuestion() {
  if (!kernelRunning(useConnection.getState())) return;
  let oldest: { sessionId: string; key: string; since: number } | null = null;
  for (const state of Object.values(useSessions.getState().timelines)) {
    for (const worker of state.workers) {
      for (const question of worker.pendingQuestions) {
        const since = state.questionSince[questionKey(worker.taskId, question.requestId)] ?? 0;
        if (!oldest || since < oldest.since) {
          oldest = { sessionId: state.sessionId, key: `q:${worker.taskId}:${question.requestId}`, since };
        }
      }
    }
  }
  if (!oldest) return;
  const projectKey = projectOf.get(oldest.sessionId);
  if (!projectKey) return;
  void selectSession(projectKey, oldest.sessionId);
  useSessions.setState({ scrollTo: { sessionId: oldest.sessionId, key: oldest.key } });
}

export async function onFocusRefresh() {
  const connection = useConnection.getState();
  if (!kernelRunning(connection) || connection.restoring || useSessions.getState().projects.loading) return;
  await loadProjects();
  if (!kernelRunning(useConnection.getState())) return;
  const selection = useSessions.getState().selection;
  if (selection.kind === 'none') return;
  const projectKey = selection.projectKey;
  const root = selection.kind === 'new' ? selection.root : projectByKey(useSessions.getState(), projectKey)?.root;
  if (root) void loadConfig(root, true);
  if (useInspector.getState().plans[projectKey]) void loadPlans(projectKey);
  if (selection.kind === 'session' && !timeline(selection.sessionId)?.attached) {
    await refreshNewest(selection.sessionId).catch(error =>
      useSessions.setState(state => ({ loadErrors: { ...state.loadErrors, [selection.sessionId]: describeError(error) } })),
    );
  }
}

/// Cmd+Q (plan §8.2). `recheck`: waiting for running work to end.
export async function requestQuit(recheck = false) {
  const connection = useConnection.getState();
  if (!kernelRunning(connection)) {
    await quitConfirmed();
    return;
  }
  if (!recheck) useConnection.setState({ quit: { phase: 'checking' } });
  try {
    const status = await request('kernel/status', {});
    // Daemon-managed dream sessions are the daemon's own business (§5):
    // quitting neither waits for them nor offers to close them.
    const busy = status.filter(s => !s.daemonManaged && (s.turnRunning || s.activeWorkers.length > 0 || s.pendingQuestions > 0));
    if (busy.length === 0) {
      useConnection.setState({ quit: { phase: 'closing', status: [] } });
      await quitConfirmed();
    } else {
      useConnection.setState({ quit: { phase: recheck ? 'waiting' : 'confirm', status: busy } });
    }
  } catch (error) {
    useConnection.setState({ quit: { phase: 'error', message: describeError(error) } });
  }
}

export function newSession() {
  if (!kernelRunning(useConnection.getState())) return;
  const state = useSessions.getState();
  const selection = state.selection;
  let projectKey = selection.kind !== 'none' ? selection.projectKey : (state.projects.value?.[0]?.key ?? state.drafts[0]?.key);
  // ⌘N while looking at the dream session must not draft a session in
  // the hidden dreaming workspace — it is the daemon's own project, not
  // a user project, and sessions created there are orphans. The dream
  // session's source project is the meaningful context instead.
  if (projectKey && projectKey === state.dreamingProject?.key) {
    projectKey = state.dreamSourceProjectKey ?? state.projects.value?.[0]?.key ?? state.drafts[0]?.key;
  }
  if (!projectKey) {
    void pickProject().catch(error => reportError(describeError(error)));
    return;
  }
  const root = projectByKey(state, projectKey)?.root ?? state.drafts.find(d => d.key === projectKey)?.root;
  if (!root) return;
  useSessions.setState({ selection: { kind: 'new', projectKey, root }, view: 'main', createError: null });
  void loadConfig(root);
}

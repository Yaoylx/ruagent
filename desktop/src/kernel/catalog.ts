// The project/session catalog: which project each session belongs to,
// the newest-history reads and the project/session list loads. Leaf
// module of the kernel — it depends only on the client and the stores,
// never on another kernel module. The notification-click revalidation
// that the loads used to trigger is owned by the orchestrator (sync.ts)
// and follows the same store writes through its subscription there.
import { dispatch, timeline, useSessions } from '../store/sessions';
import { describeError, request } from './client';
import { t } from '../l10n/t';

/// Which project each known session belongs to.
export const projectOf = new Map<string, string>();

export async function loadNewest(sessionId: string) {
  const projectKey = projectOf.get(sessionId);
  if (!projectKey) throw new Error(t("会话 {{v0}} 的项目未知", { v0: sessionId }));
  const page = await request('session/history', { projectKey, sessionId, limit: 100 });
  dispatch(sessionId, { type: 'history', page, mode: 'newest' });
}

/// New messages of a session this kernel does not host (a terminal may be
/// writing it): the newest page merged into the loaded rows, so pages the
/// user scrolled back to stay.
export async function refreshNewest(sessionId: string) {
  const projectKey = projectOf.get(sessionId);
  if (!projectKey) throw new Error(t("会话 {{v0}} 的项目未知", { v0: sessionId }));
  const page = await request('session/history', { projectKey, sessionId, limit: 100 });
  dispatch(sessionId, { type: 'history', page, mode: 'refresh' });
  if (timeline(sessionId)?.needsHistoryReload) await loadNewest(sessionId);
}

export async function loadProjects() {
  useSessions.setState(state => ({ projects: { ...state.projects, loading: true } }));
  try {
    const projects = await request('project/list', {});
    useSessions.setState(state => ({
      projects: { value: projects, loading: false },
      drafts: state.drafts.filter(d => !projects.some(p => p.key === d.key)),
    }));
    await Promise.all(projects.map(project => loadSessions(project.key)));
  } catch (error) {
    useSessions.setState(state => ({ projects: { ...state.projects, loading: false, error: describeError(error) } }));
  }
}

export async function loadSessions(projectKey: string) {
  useSessions.setState(state => ({
    sessions: { ...state.sessions, [projectKey]: { ...state.sessions[projectKey], loading: true } },
  }));
  try {
    const list = await request('session/list', { projectKey });
    for (const summary of list) projectOf.set(summary.id, projectKey);
    useSessions.setState(state => ({ sessions: { ...state.sessions, [projectKey]: { value: list, loading: false } } }));
  } catch (error) {
    useSessions.setState(state => ({
      sessions: { ...state.sessions, [projectKey]: { ...state.sessions[projectKey], loading: false, error: describeError(error) } },
    }));
  }
}

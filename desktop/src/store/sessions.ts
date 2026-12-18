import { create } from 'zustand';
import { invalidateContextView } from './context-view';
import { invalidateContextReport } from './inspector';
import type { DraftModelSelection } from '../protocol/generated/DraftModelSelection';
import type { KernelConfig } from '../protocol/generated/KernelConfig';
import type { DreamStatusResult } from '../protocol/generated/DreamStatusResult';
import type { DreamingProjectInfo } from '../protocol/generated/DreamingProjectInfo';
import type { ProjectSummary } from '../protocol/generated/ProjectSummary';
import type { SessionSummary } from '../protocol/generated/SessionSummary';
import { emptyTimeline, reduce, reduceEvents, type TimelineAction, type TimelineState } from './timeline';
import type { SessionEventNotification } from '../protocol/generated/SessionEventNotification';

/// A folder picked in the desktop that has no session yet; it becomes a
/// project when its first session is created (nothing is written before).
export type DraftProject = { key: string; root: string; displayName: string };

export type Selection =
  | { kind: 'none' }
  /// A draft: `draftModel` is its pre-first-message model pick, sent with
  /// `session/create`; absent means the project's configured default. It
  /// lives on the selection itself, so every new draft starts unset and
  /// picks never leak across projects.
  | { kind: 'new'; projectKey: string; root: string; draftModel?: DraftModelSelection; isolation?: 'worktree' }
  | { kind: 'session'; projectKey: string; sessionId: string };

export type Loadable<T> = { value?: T; error?: string; loading: boolean };

export type SessionsState = {
  projects: Loadable<ProjectSummary[]>;
  drafts: DraftProject[];
  sessions: Record<string, Loadable<SessionSummary[]>>;
  selection: Selection;
  view: 'main' | 'settings' | 'dreaming';
  /// Identity of the one dreaming workspace project, learned from
  /// `dream/status` (§5): `project/list` never carries it, so the pieces
  /// that resolve a session's project (root, name, isGit) fall back to
  /// this entry through `projectByKey`.
  dreamingProject?: DreamingProjectInfo;
  /// The source project the dreaming page was showing when the user
  /// opened the dream session — returning to the page restores it.
  dreamSourceProjectKey?: string;
  /// The project explicitly picked inside the dreaming page's picker.
  dreamTargetKey?: string;
  /// `dream/status` by source project key.
  dreamStatuses: Record<string, Loadable<DreamStatusResult>>;
  timelines: Record<string, TimelineState>;
  /// Opening a session (history, attach) failed; shown in its transcript.
  loadErrors: Record<string, string>;
  /// `session/create` failed for the draft of this project root.
  createError: { root: string; message: string } | null;
  /// Sessions with an open+attach round in flight (kernel/actions
  /// `hostSession`): the sidebar delete button is disabled for them.
  hostingIds: Record<string, boolean>;
  configs: Record<string, Loadable<KernelConfig>>;
  /// A row the transcript scrolls to once (the oldest open question).
  scrollTo: { sessionId: string; key: string } | null;
  /// Deletion follow-ups that stay visible after the session is gone:
  /// a retained branch (with the OID-conditional removal command), a
  /// leftover directory or a warning — all of them, they can coexist in
  /// one outcome. Dismissable per session id.
  deleteNotices: Record<string, import('../kernel/deleteNotice').DeleteNotice[]>;
};

export const useSessions = create<SessionsState>(() => ({
  projects: { loading: false },
  drafts: [],
  sessions: {},
  selection: { kind: 'none' },
  view: 'main',
  dreamStatuses: {},
  timelines: {},
  loadErrors: {},
  createError: null,
  hostingIds: {},
  configs: {},
  scrollTo: null,
  deleteNotices: {},
}));

export function dispatch(sessionId: string, action: TimelineAction): TimelineState {
  const previous = useSessions.getState().timelines[sessionId];
  let next: TimelineState | undefined;
  useSessions.setState(state => {
    next = reduce(state.timelines[sessionId] ?? emptyTimeline(sessionId), action);
    return { timelines: { ...state.timelines, [sessionId]: next } };
  });
  const current = next as TimelineState;
  if (action.type === 'attached' || action.type === 'detached'
      || previous?.context !== current.context || previous?.model !== current.model) {
    invalidateContextReport(sessionId, current.epoch, current.seq);
    invalidateContextView(sessionId, current.epoch);
  }
  return current;
}

/// Dispatches a batch of session events and returns exactly the ACCEPTED
/// ones (M2 D2): effects belong to them alone — duplicates the snapshot
/// already contained and events that only prove a gap are state-internal
/// and must never trigger history reloads or list refreshes.
export function dispatchEvents(sessionId: string, events: SessionEventNotification[], now: number): SessionEventNotification[] {
  const previous = useSessions.getState().timelines[sessionId];
  let accepted: SessionEventNotification[] = [];
  let next: TimelineState | undefined;
  useSessions.setState(state => {
    const outcome = reduceEvents(state.timelines[sessionId] ?? emptyTimeline(sessionId), events, now);
    accepted = outcome.accepted;
    next = outcome.state;
    return { timelines: { ...state.timelines, [sessionId]: outcome.state } };
  });
  const current = next as TimelineState;
  if (previous?.context !== current.context || previous?.model !== current.model) {
    invalidateContextReport(sessionId, current.epoch, current.seq);
  }
  return accepted;
}

export function timeline(sessionId: string): TimelineState | undefined {
  return useSessions.getState().timelines[sessionId];
}

export function summaryOf(projectKey: string, sessionId: string): SessionSummary | undefined {
  return useSessions.getState().sessions[projectKey]?.value?.find(s => s.id === sessionId);
}

export function projectRoot(projectKey: string): string | undefined {
  const state = useSessions.getState();
  return (
    projectByKey(state, projectKey)?.root ?? state.drafts.find(d => d.key === projectKey)?.root
  );
}

/// Resolves a project by key: registered projects first, then the one
/// dreaming workspace (§5) — it is never in `project/list`, but the
/// dream session's views need its root, name and isGit like any project.
export function projectByKey(
  state: Pick<SessionsState, 'projects' | 'dreamingProject'>,
  key: string,
): { key: string; root?: string; displayName: string; isGit?: boolean } | undefined {
  const registered = state.projects.value?.find(p => p.key === key);
  if (registered) return registered;
  if (state.dreamingProject?.key === key) return state.dreamingProject;
  return undefined;
}

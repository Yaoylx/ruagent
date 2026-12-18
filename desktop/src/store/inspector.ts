import { create } from 'zustand';
import type { MemoryListResult } from '../protocol/generated/MemoryListResult';
import type { MemorySearchResult } from '../protocol/generated/MemorySearchResult';
import type { PlanFile } from '../protocol/generated/PlanFile';
import type { PlanText } from '../protocol/generated/PlanText';
import type { Loadable } from './sessions';
import { invalidateReport, needReport, type ContextReport } from './context-reports';

export type InspectorTab = 'workers' | 'plans' | 'context' | 'memory';

/// Each session keeps its own tab and selected task (plan §9 rule); results
/// never open or switch the inspector.
export type InspectorState = {
  bySession: Record<string, { tab: InspectorTab; taskId?: string; plan?: string }>;
  plans: Record<string, Loadable<PlanFile[]>>;
  planTexts: Record<string, Loadable<PlanText>>;
  contextReports: Record<string, ContextReport>;
  memory: Record<string, Loadable<MemoryListResult>>;
  memorySearch: Record<string, { query: string; result: Loadable<MemorySearchResult> }>;
};

export const useInspector = create<InspectorState>(() => ({
  bySession: {},
  plans: {},
  planTexts: {},
  contextReports: {},
  memory: {},
  memorySearch: {},
}));

export function inspectorOf(sessionId: string) {
  return useInspector.getState().bySession[sessionId] ?? { tab: 'workers' as InspectorTab };
}

export function setInspector(sessionId: string, change: Partial<{ tab: InspectorTab; taskId: string; plan: string }>) {
  useInspector.setState(state => ({
    bySession: { ...state.bySession, [sessionId]: { ...inspectorOf(sessionId), ...change } },
  }));
}

export function invalidateContextReport(sessionId: string, epoch: string | null, seq: number) {
  useInspector.setState(s => ({ contextReports: { ...s.contextReports,
    [sessionId]: invalidateReport(s.contextReports[sessionId], epoch, seq) } }));
}
export function needContextReport(sessionId: string, needed: boolean, epoch: string | null, seq: number) {
  useInspector.setState(s => ({ contextReports: { ...s.contextReports,
    [sessionId]: needReport(s.contextReports[sessionId], needed, epoch, seq) } }));
}

export const planKey = (projectKey: string, name: string) => `${projectKey} ${name}`;

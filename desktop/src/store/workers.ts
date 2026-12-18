import { create } from 'zustand';
import type { TaskDetail } from '../protocol/generated/TaskDetail';
import type { TaskSummary } from '../protocol/generated/TaskSummary';
import type { Loadable } from './sessions';

/// Task records of the hosted sessions: `worker/list` and `worker/get`.
export type WorkersState = {
  lists: Record<string, Loadable<TaskSummary[]>>;
  details: Record<string, Loadable<TaskDetail>>;
};

export const useWorkers = create<WorkersState>(() => ({ lists: {}, details: {} }));

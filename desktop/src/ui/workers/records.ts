// Reading the backend's own task record (opaque JSON in ruagent's internal
// format: src/worker/backend/claude.rs ClaudeTaskRecord, src/worker/backend/codex.rs
// CodexTaskRecord, src/worker/backend/pi.rs
// PiTaskRecord, src/worker/observation.rs GitObservation).
import type { BackendRecord } from '../../protocol/generated/BackendRecord';
import type { JsonValue } from '../../protocol/generated/serde_json/JsonValue';
import type { KernelConfig } from '../../protocol/generated/KernelConfig';
import type { TaskStatus } from '../../protocol/generated/TaskStatus';

export type Json = { [key: string]: JsonValue | undefined };

export function recordOf(backend: BackendRecord | undefined): Json | null {
  if (!backend || backend.backend === 'none') return null;
  const record = backend.record;
  return record && typeof record === 'object' && !Array.isArray(record) ? (record as Json) : null;
}

export function field(value: unknown, ...path: string[]): JsonValue | undefined {
  let current = value as JsonValue | undefined;
  for (const key of path) {
    if (!current || typeof current !== 'object' || Array.isArray(current)) return undefined;
    current = (current as Json)[key];
  }
  return current;
}

export const text = (value: JsonValue | undefined) => (typeof value === 'string' ? value : undefined);

/// `git diff --stat` before and after the run, as observed (not exclusive
/// attribution to the worker).
export function diffStats(record: Json | null): { before?: string; after?: string; attribution?: string } {
  if (!record) return {};
  const before = text(field(record.before, 'diff_stat', 'text'));
  const after = text(field(record.after, 'diff_stat', 'text'));
  const attribution = text(field(record.after, 'attribution'));
  return {
    ...(before !== undefined ? { before } : {}),
    ...(after !== undefined ? { after } : {}),
    ...(attribution ? { attribution } : {}),
  };
}

/// `git status --porcelain` lines present after the run and not before:
/// what the checkout shows as changed, new files included (diff --stat
/// leaves untracked files out). Observed, not attributed to the worker.
export function statusChanges(record: Json | null): string[] | null {
  const before = text(field(record?.before, 'status', 'text'));
  const after = text(field(record?.after, 'status', 'text'));
  if (after === undefined) return null;
  const old = new Set((before ?? '').split('\n').filter(Boolean));
  return after.split('\n').filter(line => line && !old.has(line));
}

/// Values are the Chinese source keys; consumers resolve them through
/// t() at render time — the module-level table itself never evaluates.
export const TASK_STATUS: Record<TaskStatus, string> = {
  pending: "等待",
  running: "运行中",
  completed: "已完成",
  failed: "失败",
  needsReview: "需要审查",
  interrupted: "已中断",
  unknown: "结果未知",
  abandoned: "已放弃",
};

/// The backend of a configured profile (src/config/workers.rs `profile`).
export function backendOf(config: KernelConfig | undefined, profile: string | undefined): string | undefined {
  if (!profile) return undefined;
  return config?.effective?.workerProfiles.find(p => p.name === profile)?.backend;
}

/// Steering and follow-up: only Pi has native queues for them. GenericAgent
/// registers without queues (src/worker/runtime.rs `send`), Claude Code
/// answers "does not accept steering or follow-up", and so does Grok
/// (src/worker/backend/grok.rs `control`).
export const steerable = (backend: string | undefined) => backend === 'pi';

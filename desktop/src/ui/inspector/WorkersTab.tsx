import { NotHosted } from './NotHosted';
import { ArrowLeft } from 'lucide-react';
import { useEffect } from 'react';
import { loadWorkerList } from '../../kernel/actions';
import type { TaskStatus } from '../../protocol/generated/TaskStatus';
import { setInspector, useInspector } from '../../store/inspector';
import { useSessions } from '../../store/sessions';
import { NO_WORKERS, workerStateLabel } from '../../store/timeline';
import { useWorkers } from '../../store/workers';
import { cx, EmptyState, ErrorText, IconButton, relativeTime, Spinner, useNow } from '../common/ui';
import { TASK_STATUS } from '../workers/records';
import { TaskDetailView } from './TaskDetail';
import { t, useT } from '../../l10n/t';

type Row = { taskId: string; profile?: string; status: string; active: boolean; failed: boolean; updatedAtMs?: number; prompt: string };
const ACTIVE: TaskStatus[] = ['pending', 'running'];

/// The session's tasks, active first (plan §9 Workers).
export function WorkersTab({ projectKey, sessionId }: { projectKey: string; sessionId: string }) {
  useT();
  const attached = useSessions(s => !!s.timelines[sessionId]?.attached);
  const live = useSessions(s => s.timelines[sessionId]?.workers ?? NO_WORKERS);
  const list = useWorkers(s => s.lists[sessionId]);
  const taskId = useInspector(s => s.bySession[sessionId]?.taskId);
  const now = useNow(60_000);
  useEffect(() => {
    if (attached && !list) void loadWorkerList(sessionId);
  }, [attached, list, sessionId]);
  if (taskId) {
    return (
      <div className="flex h-full flex-col">
        <div className="flex h-9 shrink-0 items-center gap-1 px-2">
          <IconButton label={t("返回任务列表")} onClick={() => setInspector(sessionId, { taskId: '' })}>
            <ArrowLeft size={15} />
          </IconButton>
          <span className="truncate font-mono text-xs text-ink-3">{taskId}</span>
        </div>
        <TaskDetailView projectKey={projectKey} sessionId={sessionId} taskId={taskId} />
      </div>
    );
  }
  if (!attached) {
    return <NotHosted what={t("worker 记录")} />;
  }
  const rows: Row[] = (list?.value ?? []).map(task => {
    const worker = live.findLast(w => w.taskId === task.taskId);
    return {
      taskId: task.taskId,
      ...(task.profile ? { profile: task.profile } : {}),
      status: worker ? workerStateLabel(worker) : t(TASK_STATUS[task.status]),
      active: ACTIVE.includes(task.status),
      failed: task.status === 'failed',
      updatedAtMs: task.updatedAtMs,
      prompt: task.prompt,
    };
  });
  for (const worker of live) {
    if (rows.some(r => r.taskId === worker.taskId)) continue;
    rows.push({ taskId: worker.taskId, status: workerStateLabel(worker), active: true, failed: false, prompt: worker.delegationPrompt ?? '' });
  }
  rows.sort((a, b) => Number(b.active) - Number(a.active) || (b.updatedAtMs ?? Infinity) - (a.updatedAtMs ?? Infinity));
  return (
    <div className="scroll h-full px-2 pb-3">
      {list?.error && <ErrorText className="px-2 py-2 text-xs">{t("worker 列表读取失败：{{v0}}", { v0: list.error })}</ErrorText>}
      {list?.loading && !list.value && (
        <div className="px-2 py-3">
          <Spinner label={t("读取任务")} />
        </div>
      )}
      {list?.value && rows.length === 0 && <EmptyState title={t("还没有 worker 任务")}>{t("主 agent 委派任务后显示在这里。")}</EmptyState>}
      {rows.map(row => (
        <button
          key={row.taskId}
          type="button"
          onClick={() => setInspector(sessionId, { taskId: row.taskId })}
          className="flex w-full flex-col gap-0.5 rounded-sm px-2.5 py-2 text-start hover:bg-tile-hover"
        >
          <div className="flex w-full items-center gap-2 text-sm">
            <span className={cx('size-1.5 shrink-0 rounded-full', row.active ? 'bg-success pulse' : row.failed ? 'bg-error' : 'bg-ink-4')} />
            <span className="font-medium text-ink">{row.profile ?? 'worker'}</span>
            <span className="min-w-0 truncate font-mono text-2xs text-ink-4">{row.taskId}</span>
            <div className="flex-1" />
            <span className={cx('text-xs', row.failed ? 'text-error' : 'text-ink-3')}>{row.status}</span>
          </div>
          <div className="flex w-full items-center gap-2 ps-3.5">
            <span className="min-w-0 flex-1 truncate text-xs text-ink-3">{row.prompt.split('\n')[0]}</span>
            {row.updatedAtMs !== undefined && <span className="shrink-0 text-2xs text-ink-4">{relativeTime(row.updatedAtMs, now)}</span>}
          </div>
        </button>
      ))}
    </div>
  );
}

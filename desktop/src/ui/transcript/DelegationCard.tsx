import { Bot, ChevronRight, LoaderCircle } from 'lucide-react';
import { setInspector } from '../../store/inspector';
import { usePrefs } from '../../store/prefs';
import { useSessions } from '../../store/sessions';
import { workerStateLabel } from '../../store/timeline';
import { delegationArguments, delegationResultStatus, type ToolView } from '../../store/timeline/rows';
import { latestActivity } from '../../store/timeline/workers';
import { useWorkers } from '../../store/workers';
import { cx, duration, useNow } from '../common/ui';

// Values are the Chinese source keys; t() resolves them at render time.
const WORKER_STATUS: Record<string, string> = {
  completed: "worker 已完成",
  needsReview: "需要审查",
  failed: "worker 失败",
};

import { workerRunning as workerIsRunning } from '../../store/timeline/workers';
import { t, useT } from '../../l10n/t';

/// The ticking clock mounts only while there is something to count: the
/// worker is running AND the task record's creation time is known.
function RunningClock({ createdAtMs }: { createdAtMs: number }) {
  useT();
  const now = useNow(1000);
  return <span className="text-xs text-ink-4">{duration(Math.max(0, now - createdAtMs))}</span>;
}

/// `work_agent` / `resume_work_agent`: the call's own profile, task, state
/// and time; live activity and open questions only with proven unique
/// attribution. A click opens the Workers inspector on this task.
///
/// Evidence discipline (night1127-toolcards, main review): everything on
/// the card is per-call — terminal state decodes from the call's own
/// complete result body (worker completed/needs review/failed), and a
/// succeeded call whose body is not fully available says 调用已返回.
/// The profile falls back to the task record's `worker/list` summary
/// (the live arguments preview is often truncated and resume calls carry
/// no worker_profile at all). An open row without attribution is simply
/// 运行中 — the call itself is still running, which is a fact.
export function DelegationCard({
  sessionId,
  taskId,
  tool,
  workerAttributed,
}: {
  sessionId: string;
  taskId: string;
  tool: ToolView;
  workerAttributed: boolean;
}) {
  useT();
  const live = useSessions(s => {
    const timeline = s.timelines[sessionId];
    // A detached host revokes every live fact it carried: the worker
    // entries survive as rows to look at, but they are NOT running
    // evidence — nothing is executing without a host. Re-attaching
    // restores the truth from the authoritative snapshot.
    if (!workerAttributed || timeline?.attached !== true) return undefined;
    return timeline.workers.findLast(w => w.taskId === taskId);
  });
  const summary = useWorkers(s => s.lists[sessionId]?.value?.find(t => t.taskId === taskId));
  const workerRunning = live ? workerIsRunning(live) : false;
  const terminal = tool.outcome !== undefined || tool.result !== undefined;
  // Per-row truth only: `tool.running` is computed in rows.ts from
  // current-turn evidence (the active turn's live items or the turn
  // boundary) — never from the session being busy with ANOTHER turn.
  const callActive = tool.running || workerRunning;
  const args = delegationArguments(tool);
  // Live fields exist only while the worker itself is live; a terminal
  // entry is previous evidence, never the open call's state.
  const activity = workerRunning && live ? latestActivity(live) : '';
  const questions = workerRunning ? (live?.pendingQuestions.length ?? 0) : 0;
  const resultStatus = delegationResultStatus(tool);
  const state = terminal
    ? resultStatus
      ? (WORKER_STATUS[resultStatus] ? t(WORKER_STATUS[resultStatus]!) : undefined)
      : t("调用已返回")
    : !callActive
      ? t("未记录结果")
      : workerAttributed && live && workerRunning
        ? workerStateLabel(live)
        : t("运行中");
  const failed = resultStatus === 'failed';
  const open = () => {
    usePrefs.setState({ inspectorOpen: true });
    setInspector(sessionId, { tab: 'workers', taskId });
  };
  return (
    <div className="py-1.5">
      <button
        type="button"
        onClick={open}
        className="group flex w-full flex-col gap-1.5 rounded-md bg-tile px-3.5 py-2.5 text-start hover:bg-tile-hover"
      >
        <div className="flex w-full items-center gap-2 text-sm">
          <Bot size={14} className="shrink-0 text-ink-3" />
          <span className="font-medium text-ink">{tool.name === 'resume_work_agent' ? t("继续") : t("委派给")} {args.profile ?? summary?.profile ?? 'worker'}</span>
          <span className="truncate font-mono text-xs text-ink-4">{taskId}</span>
          <div className="flex-1" />
          {!terminal && callActive && <LoaderCircle size={13} className="animate-spin text-ink-3" />}
          <span className={cx('text-xs', failed ? 'text-error' : questions > 0 ? 'text-warning' : 'text-ink-3')}>
            {state}
          </span>
          {!terminal && callActive && workerRunning && summary?.createdAtMs !== undefined ? (
            <RunningClock createdAtMs={summary.createdAtMs} />
          ) : (
            tool.elapsedMs !== undefined && <span className="text-xs text-ink-4">{duration(tool.elapsedMs)}</span>
          )}
          <ChevronRight size={13} className="text-ink-4 group-hover:text-ink-2" />
        </div>
        {args.prompt && <div className="truncate text-sm text-ink-2">{args.prompt.trim().split('\n')[0]}</div>}
        {activity && (
          <div className="truncate font-mono text-xs text-ink-3">
            {activity}
          </div>
        )}
        {questions > 0 && <div className="text-xs font-medium text-warning">{t("等你回答的问题数：{{v0}}（见下方）", { v0: questions })}</div>}
      </button>
    </div>
  );
}

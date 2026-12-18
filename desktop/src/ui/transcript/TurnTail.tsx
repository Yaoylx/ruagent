import { FileDiff, Undo2 } from 'lucide-react';
import { useEffect, useState } from 'react';
import { loadTaskDetail, undoTurn } from '../../kernel/actions';
import { describeError } from '../../kernel/client';
import { useSessions } from '../../store/sessions';
import { outcomeLabel, type TurnTail as Tail } from '../../store/timeline';
import { useWorkers } from '../../store/workers';
import { cx, Disclosure, duration, ErrorText, Pre } from '../common/ui';
import { diffStats, recordOf, statusChanges } from '../workers/records';
import { undoConfirming, undoConfirmStep } from './undoConfirm';
import type { UndoOffer } from '../../protocol/generated/UndoOffer';
import { t, useT } from '../../l10n/t';

/// Changed files and before/after `git diff --stat` of one task of the turn.
function TaskChanges({ sessionId, taskId }: { sessionId: string; taskId: string }) {
  useT();
  const detail = useWorkers(s => s.details[taskId]);
  useEffect(() => {
    if (!detail) void loadTaskDetail(sessionId, taskId);
  }, [detail, sessionId, taskId]);
  if (detail?.error) return <ErrorText className="text-xs">{t("任务 {{v0}} 的记录读取失败：{{v1}}", { v0: taskId, v1: detail.error })}</ErrorText>;
  const task = detail?.value;
  if (!task) return <div className="text-xs text-ink-4">{t("读取任务 {{v0}}…", { v0: taskId })}</div>;
  const reported = task.summary.result?.changedFiles;
  const record = recordOf(task.backend);
  const observed = statusChanges(record);
  const stats = diffStats(record);
  // The checkout path equals the working directory unless the task ran in a
  // worktree of its own.
  const checkout = task.summary.result?.worktreePath ?? task.worktreePath;
  const where = checkout && checkout !== task.cwd ? checkout : undefined;
  const headline =
    reported && reported.length > 0
      ? t("worker 报告改动文件数：{{v0}}", { v0: reported.length })
      : observed && observed.length > 0
        ? t("检出目录变化数：{{v0}}", { v0: observed.length })
        : reported
          ? t("worker 报告没有改动文件")
          : t("没有改动记录");
  return (
    <div className="text-sm">
      <div className="flex min-w-0 items-center gap-2 text-ink-2">
        <FileDiff size={13} className="shrink-0 text-ink-3" />
        <span className="shrink-0 font-mono text-xs whitespace-nowrap text-ink-3">{taskId}</span>
        <span className="shrink-0 whitespace-nowrap">{headline}</span>
      </div>
      {where && (
        <div className="selectable mt-0.5 ms-5 truncate font-mono text-2xs text-ink-4" title={where}>
          worktree {where}
        </div>
      )}
      {reported && reported.length > 0 && (
        <ul className="selectable mt-1 ms-5 font-mono text-xs text-ink-2">
          {reported.map(file => (
            <li key={file}>{file}</li>
          ))}
        </ul>
      )}
      {observed && observed.length > 0 && (
        <div className="mt-1 ms-5">
          {reported && reported.length > 0 && <div className="text-xs text-ink-4">{t("git status 观察到的变化")}</div>}
          <ul className="selectable font-mono text-xs text-ink-2">
            {observed.map(line => (
              <li key={line} className="whitespace-pre">
                {line}
              </li>
            ))}
          </ul>
        </div>
      )}
      {(stats.before !== undefined || stats.after !== undefined) && (
        <Disclosure summary={t("diff 统计（开始前 / 结束后）")} className="mt-1 ms-5">
          <div className="flex flex-col gap-1.5">
            <div className="text-xs text-ink-4">{t("开始前")}</div>
            <Pre>{stats.before?.trim() || t("（工作区干净）")}</Pre>
            <div className="text-xs text-ink-4">{t("结束后")}</div>
            <Pre>{stats.after?.trim() || t("（工作区干净）")}</Pre>
            {stats.attribution && <div className="text-xs text-ink-4">{stats.attribution}</div>}
          </div>
        </Disclosure>
      )}
    </div>
  );
}

/// Undo of the latest turn. Whether it can be undone is the kernel's
/// verdict; a turn that simply completed shows nothing.
export function UndoControl({ sessionId }: { sessionId: string }) {
  useT();
  const offer = useSessions(s => s.timelines[sessionId]?.undo);
  const [busy, setBusy] = useState(false);
  // The armed offer OBJECT of the first click: identity-bound, so any
  // offer rebuild — another turn anywhere, a disappearance and return —
  // invalidates it without depending on effect timing. See undoConfirm.ts.
  const [pending, setPending] = useState<UndoOffer | null>(null);
  const [error, setError] = useState<string | null>(null);
  if (!offer) return null;
  const verdict = offer.verdict;
  if (verdict.state === 'refused') {
    if (verdict.reason === 'completed' || verdict.reason === 'nothingToUndo') return null;
    return <div className="text-xs text-ink-4">{verdict.message}</div>;
  }
  const undo = async (targetTurnId: string) => {
    setBusy(true);
    setError(null);
    try {
      await undoTurn(sessionId, targetTurnId);
    } catch (e) {
      setError(describeError(e));
    } finally {
      setBusy(false);
    }
  };
  const click = () => {
    // The live store read, not the render's closure: a store update that
    // has not yet rendered must already disarm or re-arm — the race
    // window is zero, there is no effect to wait for.
    const liveOffer = useSessions.getState().timelines[sessionId]?.undo;
    const step = undoConfirmStep(pending, liveOffer);
    switch (step.action) {
      case 'none':
        setPending(null);
        return;
      case 'arm':
        setPending(step.pending);
        return;
      case 'submit':
        setPending(null);
        void undo(step.targetTurnId);
        return;
    }
  };
  const confirming = undoConfirming(pending, offer);
  return (
    <div className="flex items-center gap-2 text-xs">
      <button
        type="button"
        onClick={click}
        disabled={busy}
        className={cx(
          'flex h-6 items-center gap-1 rounded-2xs px-2 hover:bg-tile-hover disabled:opacity-50',
          confirming ? 'font-medium text-warning' : 'text-ink-2',
        )}
      >
        <Undo2 size={12} />
        {confirming ? t("确认撤回这条消息？") : t("撤回这条消息")}
      </button>
      {error && <ErrorText className="text-xs">{error}</ErrorText>}
    </div>
  );
}

/// Outcome, steps and time of a finished turn, and what its workers changed.
export function TurnTail({ sessionId, tail }: { sessionId: string; tail: Tail }) {
  useT();
  const completed = tail.outcome === 'completed';
  const facts = [
    tail.stepsUsed !== undefined ? t("步数：{{v0}}", { v0: tail.stepsUsed }) : null,
    tail.elapsedMs !== undefined ? duration(tail.elapsedMs) : null,
  ].filter(Boolean);
  return (
    <div className="my-2 flex flex-col gap-2 border-t border-line pt-2">
      <div className="flex items-center gap-2 text-xs">
        <span className={cx('font-medium', completed ? 'text-ink-3' : tail.outcome === 'stoppedByUser' ? 'text-warning' : 'text-error')}>
          {outcomeLabel(tail.outcome)}
        </span>
        {facts.length > 0 && <span className="text-ink-4">{facts.join(t(" · "))}</span>}
      </div>
      {tail.error && <ErrorText>{tail.error}</ErrorText>}
      {tail.traceError && <ErrorText className="text-xs">{t("trace 写入失败：{{v0}}", { v0: tail.traceError })}</ErrorText>}
      {tail.mergeError && <ErrorText className="text-xs">{t("本回合的历史没有读到，下面是实时事件拼出的内容：")}{tail.mergeError}</ErrorText>}
      {tail.taskIds.map(taskId => (
        <TaskChanges key={taskId} sessionId={sessionId} taskId={taskId} />
      ))}
    </div>
  );
}

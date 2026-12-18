import { deleteSession, selectSession } from '../../kernel/actions';
import { useState } from 'react';
import { Trash2 } from 'lucide-react';
import type { SessionSummary } from '../../protocol/generated/SessionSummary';
import { usePrefs } from '../../store/prefs';
import { useSessions } from '../../store/sessions';
import { kernelRunning, useConnection } from '../../store/connections';
import { cx, relativeTime, useNow } from '../common/ui';
import { t, useT } from '../../l10n/t';

type Status = { dot: string; label: string; detail?: string };

/// Status dot and words (plan §9): in a turn / waiting for you / in a
/// terminal (pid N) / held by another host / stopped.
function status(session: SessionSummary, turnRunning: boolean, questions: number, hosted: boolean): Status {
  const owner = session.owner;
  if (questions > 0) return { dot: 'bg-warning', label: t("等你回答") };
  if (hosted && turnRunning) return { dot: 'bg-success pulse', label: t("回合中") };
  switch (owner.kind) {
    case 'process':
      return { dot: 'bg-ink-3', label: t("终端托管"), detail: t("终端中（pid {{v0}}）", { v0: owner.pid }) };
    case 'otherHost':
      return { dot: 'bg-ink-3', label: t("其他主机"), detail: t("被主机 {{v0}} 占用", { v0: owner.hostname }) };
    case 'stale':
      return { dot: 'border border-ink-4', label: t("上次未正常退出"), detail: t("上次未正常退出（pid {{v0}}）", { v0: owner.pid }) };
    case 'thisServer':
      return { dot: 'bg-ink-2', label: t("本应用托管") };
    case 'heldByOther':
      return { dot: 'bg-ink-3', label: t("其他客户端"), detail: t("被另一台设备占用") };
    case 'none':
      return { dot: 'border border-ink-4', label: t("已停止") };
  }
}

/// The native-confirmed deletion entry. It is a sibling control of the row
/// button — never nested — so clicking it cannot select the session
/// (selecting would host it again). Disabled while this app hosts the
/// session or is opening it: close it first.
function DeleteButton({ projectKey, session }: { projectKey: string; session: SessionSummary }) {
  useT();
  const ready = useConnection(kernelRunning);
  const hostedHere = session.owner.kind === 'thisServer';
  const hosted = useSessions(s => !!s.timelines[session.id]?.attached);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  // Opening in flight: deleting now would race the host admission.
  const opening = useSessions(s => !!s.hostingIds[session.id]);
  const disabled = !ready || hostedHere || hosted || opening || busy;
  const title = opening
    ? t("正在打开会话，等打开结束或失败后再删除")
    : disabled
      ? t("先关闭会话再删除")
      : t("删除会话（原生确认）");
  const run = async () => {
    setBusy(true);
    setError(null);
    try {
      await deleteSession(projectKey, session.id);
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setBusy(false);
    }
  };
  return (
    <span className="relative flex shrink-0 items-center">
      <button
        type="button"
        aria-label={t("删除会话 {{v0}}", { v0: session.title })}
        title={error ?? title}
        disabled={disabled}
        onClick={event => {
          event.stopPropagation();
          void run();
        }}
        className={cx(
          'rounded-2xs p-1 transition-opacity hover:bg-error/10 hover:text-error focus-visible:opacity-100 group-hover:opacity-100 disabled:hover:bg-transparent',
          error
            ? // A failure must stay visible on its own: the button is
              // otherwise hover-only, and the error would be invisible
              // exactly when it matters.
              'text-error opacity-100 disabled:opacity-100'
            : 'text-ink-4 opacity-0 disabled:opacity-30 disabled:hover:text-ink-4',
        )}
      >
        <Trash2 size={13} />
      </button>
    </span>
  );
}

export function SessionRow({ projectKey, session }: { projectKey: string; session: SessionSummary }) {
  useT();
  const ready = useConnection(kernelRunning);
  const now = useNow(60_000);
  const narrow = usePrefs(s => s.sidebarNarrow);
  const selected = useSessions(
    s => s.selection.kind === 'session' && s.selection.sessionId === session.id && s.view === 'main',
  );
  const turnRunning = useSessions(s => !!s.timelines[session.id]?.activeTurn);
  const hosted = useSessions(s => !!s.timelines[session.id]?.attached);
  const questions = useSessions(s =>
    (s.timelines[session.id]?.workers ?? []).reduce((n, w) => n + w.pendingQuestions.length, 0),
  );
  const state = status(session, turnRunning, questions, hosted);
  if (narrow) {
    // Half-collapsed row: status dot, truncated title, question badge; the
    // relative time and the second detail line are dropped.
    return (
      <div className="group flex w-full items-center">
        <button
          type="button"
          onClick={() => void selectSession(projectKey, session.id)}
          disabled={!ready}
          title={`${session.title || t("未命名会话")} · ${state.label}`}
          className={cx(
            'flex h-7 min-w-0 flex-1 items-center gap-1.5 rounded-sm pe-1.5 ps-3 text-start',
            selected ? 'bg-tile-active' : 'hover:bg-tile-hover',
          )}
        >
          <span className={cx('size-1.5 shrink-0 rounded-full', state.dot)} title={state.label} aria-label={state.label} />
          <span className={cx('min-w-0 flex-1 truncate text-sm', selected ? 'text-ink' : 'text-ink-2')}>
            {session.title || t("未命名会话")}
          </span>
          {session.isolation && (
            <span className="shrink-0 rounded-2xs bg-tile px-1 text-2xs text-ink-3" title={t("隔离检出 {{v0}}", { v0: session.isolation.branch })}>
              {t("隔离")}
            </span>
          )}
          {questions > 0 && (
            <span className="rounded-full bg-warning/15 px-1.5 text-2xs font-medium text-warning" title={t("等你回答的问题数：{{v0}}", { v0: questions })}>
              {questions}
            </span>
          )}
        </button>
        <DeleteButton projectKey={projectKey} session={session} />
      </div>
    );
  }
  return (
    <div className="group flex w-full items-start">
      <button
        type="button"
        onClick={() => void selectSession(projectKey, session.id)}
        disabled={!ready}
        className={cx(
          'flex min-w-0 flex-1 flex-col rounded-sm py-1.5 pe-2 ps-7 text-start',
          selected ? 'bg-tile-active' : 'hover:bg-tile-hover',
        )}
      >
        <div className="flex w-full items-center gap-2">
          <span className={cx('size-1.5 shrink-0 rounded-full', state.dot)} title={state.label} aria-label={state.label} />
          <span className={cx('min-w-0 flex-1 truncate text-sm', selected ? 'text-ink' : 'text-ink-2')}>
            {session.title || t("未命名会话")}
          </span>
          {session.isolation && (
            <span className="shrink-0 rounded-2xs bg-tile px-1 text-2xs text-ink-3" title={t("隔离检出 {{v0}}", { v0: session.isolation.branch })}>
              {t("隔离")}
            </span>
          )}
          {questions > 0 ? (
            <span className="rounded-full bg-warning/15 px-1.5 text-2xs font-medium text-warning" title={t("等你回答的问题数：{{v0}}", { v0: questions })}>
              {questions}
            </span>
          ) : (
            <span className="shrink-0 text-2xs text-ink-4">{relativeTime(Date.parse(session.updatedAt), now)}</span>
          )}
        </div>
        {state.detail && <span className="mt-0.5 truncate ps-3.5 text-2xs text-ink-3">{state.detail}</span>}
      </button>
      <div className="pt-2">
        <DeleteButton projectKey={projectKey} session={session} />
      </div>
    </div>
  );
}

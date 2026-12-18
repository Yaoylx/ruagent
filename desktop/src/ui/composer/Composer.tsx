import { ArrowUp, Square } from 'lucide-react';
import { useEffect, useRef, useState, type RefObject } from 'react';
import { control, loadConfig, selectSession, send, stop } from '../../kernel/actions';
import { describeError } from '../../kernel/client';
import type { WorkerCancel } from '../../protocol/generated/WorkerCancel';
import { kernelRunning, useConnection } from '../../store/connections';
import { dispatch, useSessions } from '../../store/sessions';
import { activeWorkers } from '../../store/timeline';
import { useWorkers } from '../../store/workers';
import { cx, ErrorText } from '../common/ui';
import { backendOf, steerable } from '../workers/records';
import { ConfigError } from '../main/ConfigError';
import { DraftModelPicker, ModelPicker } from '../main/ModelPicker';
import { DraftIsolationToggle } from '../main/DraftIsolation';
import { ReadOnlyNotice } from './ReadOnlyNotice';
import { t, useT } from '../../l10n/t';

type Target = 'main' | 'steer' | 'followUp';

/// What the stop did to each active worker that needs saying.
function cancelText(cancels: WorkerCancel[]): string | null {
  const lines = cancels.flatMap(cancel => {
    switch (cancel.kind) {
      case 'failed':
        return [t("给 worker {{v0}} 发取消失败：{{v1}}", { v0: cancel.address.taskId, v1: cancel.error })];
      case 'alreadySent':
        return [t("已经给 worker {{v0}} 发过取消", { v0: cancel.address.taskId })];
      default:
        return [];
    }
  });
  return lines.length > 0 ? lines.join('；') : null;
}

/// Enter sends, Shift+Enter is a newline. During a turn the button stops it;
/// with an active worker that has native queues, text can go to the worker
/// as steering or a follow-up (plan §9). No `/` commands (D7).
export function Composer({
  projectKey,
  sessionId,
  root,
  onOpenContext,
  entryRef,
}: {
  projectKey: string;
  sessionId: string | null;
  root: string;
  /// Hosts only, and only in the session view: opens the context
  /// projection overlay. `entryRef` sits on that button so closing the
  /// overlay returns focus exactly where the user opened it.
  onOpenContext?: () => void;
  entryRef?: RefObject<HTMLButtonElement | null>;
}) {
  useT();
  const [text, setText] = useState('');
  const [target, setTarget] = useState<Target>('main');
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [continued, setContinued] = useState(false);
  /// After a steer/follow-up: the worker's own replies (`worker/controlResult`)
  /// tell whether it took the text; "sent" only means it is on the channel.
  const [sentControl, setSentControl] = useState<{ taskId: string; seen: number } | null>(null);
  const area = useRef<HTMLTextAreaElement>(null);
  const running = useConnection(kernelRunning);
  const tl = useSessions(s => (sessionId ? s.timelines[sessionId] : undefined));
  const summary = useSessions(s => (sessionId ? s.sessions[projectKey]?.value?.find(x => x.id === sessionId) : undefined));
  const owner = summary?.owner;
  const config = useSessions(s => s.configs[root]?.value);
  const tasks = useWorkers(s => (sessionId ? s.lists[sessionId]?.value : undefined));
  const backendFor = (taskId: string) => backendOf(config, tasks?.find(t => t.taskId === taskId)?.profile);
  // Several workers may run at once; steering goes to the one with native
  // queues, the others only show that a worker runs.
  const activeNow = tl ? activeWorkers(tl) : [];
  const worker = activeNow.find(w => steerable(backendFor(w.taskId))) ?? activeNow[0];
  const backend = worker ? backendFor(worker.taskId) : undefined;
  const canSteer = !!worker && steerable(backend);
  const turn = !!tl?.activeTurn;
  const controlled = sentControl ? tl?.workers.findLast(w => w.taskId === sentControl.taskId) : undefined;
  const replies = sentControl && controlled ? controlled.controlResults.slice(sentControl.seen) : [];

  useEffect(() => {
    if (!worker && target !== 'main') setTarget('main');
  }, [worker, target]);
  useEffect(() => {
    const el = area.current;
    if (!el) return;
    el.style.height = 'auto';
    el.style.height = `${Math.min(el.scrollHeight, 240)}px`;
  }, [text]);
  // An undone message goes back in front of what is being typed.
  const restored = tl?.restoredText;
  useEffect(() => {
    if (restored == null || !sessionId) return;
    setText(current => (current ? `${restored}\n${current}` : restored));
    dispatch(sessionId, { type: 'restoredTaken' });
    area.current?.focus();
  }, [restored, sessionId]);
  useEffect(() => {
    setContinued(false);
    setSentControl(null);
    setNotice(null);
  }, [sessionId]);

  const hosted = !!tl?.attached;
  const readOnly = !hosted && !continued && (owner?.kind === 'process' || owner?.kind === 'otherHost');
  if (readOnly && sessionId && owner) {
    return (
      <ReadOnlyNotice
        projectKey={projectKey}
        sessionId={sessionId}
        owner={owner}
        onFree={() => {
          setContinued(true);
          // The lock is free now: host it at once instead of waiting for
          // the first message.
          void selectSession(projectKey, sessionId);
        }}
      />
    );
  }
  const failed = tl?.status?.state === 'failed' ? tl.status.message : null;
  const toWorker = target !== 'main' && worker;
  const blocked = !running || !!failed || (turn && !toWorker) || busy;

  const submit = async () => {
    const value = text.trim();
    if (!value || blocked) return;
    setBusy(true);
    setError(null);
    setNotice(null);
    try {
      if (toWorker && worker.address && sessionId) {
        setSentControl({ taskId: worker.taskId, seen: worker.controlResults.length });
        await control(sessionId, worker.address, target, value);
        setNotice(target === 'steer' ? t("引导已放进 worker 的控制通道") : t("后续已放进 worker 的控制通道"));
      } else {
        await send(value);
      }
      setText('');
    } catch (e) {
      // A failed creation is shown with the config paths above (ConfigError).
      if (sessionId) {
        setError(describeError(e));
        if (describeError(e).includes('[application configuration]')) void loadConfig(root, true);
      }
    } finally {
      setBusy(false);
    }
  };
  const stopTurn = async () => {
    if (!sessionId) return;
    setError(null);
    try {
      const result = await stop(sessionId);
      setNotice(cancelText(result.workerCancels));
    } catch (e) {
      setError(describeError(e));
    }
  };
  const placeholder = !running
    ? t("内核没有运行")
    : failed
      ? t("会话宿主失败，不能再发消息")
      : toWorker
        ? target === 'steer'
          ? t("引导：worker 在当前工具调用之后读到")
          : t("后续：worker 做完当前这轮之后接着处理")
        : turn && tl?.activeTurn?.stopRequested
          ? t("正在停止回合")
          : turn
          ? canSteer
            ? t("回合进行中；可以停止，或切到“引导 worker / 后续”发给 worker")
            : t("回合进行中；可以停止")
          : sessionId && !hosted
            ? t("正在接入这个会话…")
            : t("描述要做的事");
  return (
    <div className="shrink-0 px-6 pb-4">
      <div className="mx-auto w-full max-w-[var(--ds-column)]">
        {error &&
          (error.includes('[application configuration]') ? (
            <div className="mb-3">
              <ConfigError message={error} config={config} />
            </div>
          ) : (
            <ErrorText className="mb-2 px-1">{error}</ErrorText>
          ))}
        {notice && <div className="mb-2 px-1 text-xs text-ink-3">{notice}</div>}
        {replies.map((reply, index) => (
          <div key={index} className="mb-2 px-1 text-xs text-ink-2">
            worker：{reply}
          </div>
        ))}
        <div className="rounded-xl bg-composer px-3 pt-2.5 pb-2 shadow-composer ring-1 ring-line">
          <textarea
            ref={area}
            value={text}
            onChange={e => setText(e.target.value)}
            onKeyDown={e => {
              if (e.key === 'Enter' && !e.shiftKey && !e.nativeEvent.isComposing) {
                e.preventDefault();
                void submit();
              }
            }}
            rows={1}
            placeholder={placeholder}
            disabled={!running || !!failed}
            className="selectable block max-h-60 min-h-6 w-full resize-none rounded-xs bg-transparent px-1 text-base leading-body text-ink outline-none placeholder:text-ink-4"
          />
          <div className="mt-1.5 flex items-center gap-2">
            {worker && (
              <div className="flex rounded-xs bg-tile p-0.5 text-xs" role="radiogroup" aria-label={t("发给谁")}>
                {(['main', 'steer', 'followUp'] as const).map(value => (
                  <button
                    key={value}
                    type="button"
                    role="radio"
                    aria-checked={target === value}
                    disabled={value !== 'main' && !canSteer}
                    title={value !== 'main' && !canSteer ? t("这个 worker（{{v0}}）没有可靠的引导/后续队列", { v0: backend ?? t("未知后端") }) : undefined}
                    onClick={() => setTarget(value)}
                    className={cx(
                      'h-6 rounded-2xs px-2 disabled:opacity-40',
                      target === value ? 'bg-raised text-ink shadow-raised' : 'text-ink-3 hover:text-ink',
                    )}
                  >
                    {value === 'main' ? t("主 agent") : value === 'steer' ? t("引导 worker") : t("后续")}
                  </button>
                ))}
              </div>
            )}
            <div className="flex-1" />
            {sessionId && hosted && onOpenContext && (
              <button
                type="button"
                ref={entryRef}
                aria-label={t("查看上下文")}
                onClick={onOpenContext}
                className="inline-flex h-7 shrink-0 items-center justify-center rounded-xs px-1.5 text-sm text-ink-3 transition-colors hover:bg-tile-hover hover:text-ink"
              >
                {"context"}
              </button>
            )}
            {sessionId && hosted && tl?.model ? (
              <ModelPicker sessionId={sessionId} identity={tl.model} disabled={!!tl.activeTurn || !!tl.adminRunning} />
            ) : !sessionId ? (
              <>
                <DraftIsolationToggle projectKey={projectKey} />
                <DraftModelPicker projectKey={projectKey} root={root} />
              </>
            ) : (
              summary?.model && <span className="px-2 text-sm text-ink-3">{summary.model}</span>
            )}
            {turn && (
              <button
                type="button"
                onClick={() => void stopTurn()}
                disabled={tl?.activeTurn?.stopRequested}
                className="flex h-7 items-center gap-1.5 rounded-full bg-tile-hover px-3 text-sm text-ink hover:bg-tile-active disabled:opacity-50"
              >
                <Square size={11} fill="currentColor" />
                {tl?.activeTurn?.stopRequested ? t("正在停止") : t("停止")}
              </button>
            )}
            <button
              type="button"
              aria-label={t("发送")}
              onClick={() => void submit()}
              disabled={blocked || !text.trim()}
              className="flex size-7 items-center justify-center rounded-full bg-accent text-accent-ink disabled:opacity-30"
            >
              <ArrowUp size={15} strokeWidth={2.4} />
            </button>
          </div>
        </div>
      </div>
    </div>
  );
}

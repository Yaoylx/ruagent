import { useState } from 'react';
import { describeError, quitConfirmed, request } from '../kernel/client';
import { useConnection } from '../store/connections';
import { useSessions } from '../store/sessions';
import { Button, Dialog, ErrorText, Spinner } from './common/ui';
import { t, useT } from '../l10n/t';

const back = () => useConnection.setState({ quit: { phase: 'idle' } });

const busySessions = () => {
  const quit = useConnection.getState().quit;
  return quit.phase === 'confirm' || quit.phase === 'waiting' || quit.phase === 'error'
    ? (quit.status ?? [])
    : [];
};

/// The default exit (plan §10.1): just close this window's link. Every
/// session keeps running inside the daemon; the next attach picks it up.
const detach = () => {
  void quitConfirmed();
};

/// "全部关闭并退出": each session gets `session/close {cancelWorkers:true}`
/// — the daemon cancels its workers, waits for their verified exits, then
/// closes it. Only when EVERY close succeeds does the app exit; a failed
/// session stays hosted and listed (there is no per-session force-quit:
/// a stuck close is escaped through the daemon-level exit, plan §9.3).
const close = () => {
  // Dream sessions are daemon-managed (§5): “全部关闭” never includes
  // them — they keep living in the daemon regardless of the desktop.
  const status = busySessions().filter(s => !s.daemonManaged);
  useConnection.setState({ quit: { phase: 'closing', status } });
  void (async () => {
    const results = await Promise.allSettled(
      status.map(s =>
        request('session/close', { sessionId: s.sessionId, cancelWorkers: true }),
      ),
    );
    // Only the sessions whose close was rejected stay on the error
    // list — a successful close already detached its host, so keeping
    // it would re-send it a not-hosted `session/close` on retry.
    const failures = status
      .map((s, index) =>
        results[index]?.status === 'rejected'
          ? `${s.sessionId}: ${describeError((results[index] as PromiseRejectedResult).reason)}`
          : undefined,
      )
      .filter((line): line is string => line !== undefined);
    if (failures.length === 0) {
      await quitConfirmed();
      return;
    }
    const failed = status.filter((_, index) => results[index]?.status === 'rejected');
    // Do not quit: these sessions are still hosted and their workers
    // may still run. Report, keep the link, offer the daemon-level exit.
    useConnection.setState({
      quit: {
        phase: 'error',
        message: t("这些会话未能正常关闭：{{v0}}", { v0: failures.join(t(" · ")) }),
        status: failed,
      },
    });
  })();
};

/// Daemon-level escape (plan §9.3): `daemon/forceExit` kills the daemon's
/// process with a 10s deadline — every client disconnects, hosted sessions
/// are interrupted, workers may be left unconfirmed, and nothing restarts
/// the daemon (launchctl reload). The reply may never arrive; the UI says
/// "结果未确认" rather than claiming success.
const forceDaemon = () => {
  useConnection.setState({ quit: { phase: 'closing', status: [] } });
  void (async () => {
    let result: unknown = null;
    try {
      result = await Promise.race([
        request('daemon/forceExit', {}),
        new Promise(resolve => setTimeout(() => resolve('timeout'), 12_000)),
      ]);
    } catch (error) {
      // A dropped connection mid-force-exit is expected: the daemon is
      // already exiting. Treat it as unconfirmed, not a failure.
      result = `unconfirmed: ${describeError(error)}`;
    }
    useConnection.setState({
      quit: {
        phase: 'error',
        message:
          result === 'timeout' || (typeof result === 'string' && result.startsWith('unconfirmed'))
            ? t("强退请求已发送，结果未确认（后台可能已退出）。请重新加载 LaunchAgent。")
            : t("后台已确认紧急退出；请重新加载 LaunchAgent 再使用。"),
        status: [],
      },
    });
  })();
};

/// Cmd+Q (plan §10.1): three keys — 仅退出（会话留在后台，默认）、
/// 全部关闭并退出（逐项 close）、取消。While something runs the middle
/// one lists what will close; there is no per-session force-quit — the
/// daemon-level emergency exit lives on the error path only.
export function QuitDialog() {
  useT();
  const quit = useConnection(s => s.quit);
  const titles = useSessions(s => s.sessions);
  const [confirmForce, setConfirmForce] = useState(false);
  if (quit.phase === 'idle' || quit.phase === 'checking') return null;
  if (quit.phase === 'closing') {
    return (
      <Dialog open onOpenChange={() => {}} title={t("正在退出")}>
        <Spinner label={t("正在停止回合、取消 worker、关闭会话")} />
        <div className="mt-4 flex justify-end gap-2">
          <Button onClick={detach}>{t("不等了，仅退出")}</Button>
          {confirmForce ? (
            <Button
              variant="danger"
              onClick={() => {
                setConfirmForce(false);
                forceDaemon();
              }}
            >
              {t("确认：强退整台后台")}
            </Button>
          ) : (
            <Button variant="danger" onClick={() => setConfirmForce(true)}>
              {t("强退整台后台…")}
            </Button>
          )}
        </div>
      </Dialog>
    );
  }
  if (quit.phase === 'error') {
    const status = quit.status ?? [];
    return (
      <Dialog open onOpenChange={open => !open && back()} title={t("不能确认是否有任务在运行")}>
        <ErrorText>{quit.message}</ErrorText>
        {status.length > 0 && (
          <ul className="mt-2 flex flex-col gap-1.5 text-sm">
            {status.map(s => (
              <li key={s.sessionId} className="rounded-xs bg-tile px-3 py-2">
                <div className="truncate font-medium text-ink">
                  {Object.values(titles)
                    .flatMap(list => list.value ?? [])
                    .find(session => session.id === s.sessionId)?.title ?? s.sessionId}
                </div>
              </li>
            ))}
          </ul>
        )}
        <div className="mt-4 flex justify-end gap-2">
          <Button onClick={back}>{t("返回")}</Button>
          <Button onClick={detach}>{t("仅退出（会话留在后台）")}</Button>
          {status.length > 0 && (
            <Button variant="danger" onClick={close}>
              {t("取消 worker 并退出")}
            </Button>
          )}
          {confirmForce ? (
            <Button
              variant="danger"
              onClick={() => {
                setConfirmForce(false);
                forceDaemon();
              }}
            >
              {t("确认：强退整台后台（将被打断的会话数：{{v0}}）", { v0: status.length })}
            </Button>
          ) : (
            <Button variant="danger" onClick={() => setConfirmForce(true)}>
              {t("强退整台后台…")}
            </Button>
          )}
        </div>
      </Dialog>
    );
  }
  const title = (sessionId: string) =>
    Object.values(titles)
      .flatMap(list => list.value ?? [])
      .find(s => s.id === sessionId)?.title ?? sessionId;
  const waiting = quit.phase === 'waiting';
  return (
    <Dialog
      open
      onOpenChange={open => !open && back()}
      title={waiting ? t("等待任务结束后退出") : t("还有任务在运行")}
      description={waiting ? t("回合结束、worker 结束且没有待答问题后自动退出。") : t("「仅退出」把会话留给后台继续运行。")}
    >
      <ul className="flex flex-col gap-1.5 text-sm">
        {quit.status.map(s => (
          <li key={s.sessionId} className="rounded-xs bg-tile px-3 py-2">
            <div className="truncate font-medium text-ink">{title(s.sessionId)}</div>
            <div className="text-xs text-ink-3">
              {[s.turnRunning && t("回合进行中"), s.activeWorkers.length > 0 && t("worker {{v0}} 在运行", { v0: s.activeWorkers.join(t("、")) }), s.pendingQuestions > 0 && t("待答问题数：{{v0}}", { v0: s.pendingQuestions })]
                .filter(Boolean)
                .join(t(" · "))}
            </div>
          </li>
        ))}
      </ul>
      <div className="mt-4 flex justify-end gap-2">
        <Button onClick={back}>{t("取消")}</Button>
        <Button onClick={detach}>{t("退出（会话继续在后台运行）")}</Button>
        {!waiting && <Button onClick={() => useConnection.setState({ quit: { phase: 'waiting', status: quit.status } })}>{t("等它们结束后退出")}</Button>}
        <Button variant="danger" onClick={close}>
          {t("全部关闭并退出")}
        </Button>
      </div>
    </Dialog>
  );
}

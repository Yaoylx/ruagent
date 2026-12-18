import { cancelClose, closeNow, closeSession, waitThenClose } from '../../kernel/actions';
import { useConnection } from '../../store/connections';
import { Button, Dialog, ErrorText, Spinner } from '../common/ui';
import { t, useT } from '../../l10n/t';

/// "关闭会话" (D10): stops hosting the session and releases its lock so the
/// terminal can resume it (`ruagent --session <prefix>`). Asks first while a
/// turn, a worker or a question is open, with the same choices as quitting.
export function CloseSessionButton({ sessionId }: { sessionId: string }) {
  useT();
  const state = useConnection(s => s.closing[sessionId]);
  return (
    <>
      <Button
        variant="ghost"
        busy={state?.phase === 'checking' || state?.phase === 'closing'}
        title={t("停止在本应用里托管，释放会话锁；之后终端可以用 ruagent --session 继续")}
        onClick={() => void closeSession(sessionId)}
      >
        {t("关闭会话")}
      </Button>
      <CloseDialog sessionId={sessionId} />
    </>
  );
}

function CloseDialog({ sessionId }: { sessionId: string }) {
  useT();
  const state = useConnection(s => s.closing[sessionId]);
  if (!state || state.phase === 'checking' || state.phase === 'closing') return null;
  const back = () => cancelClose(sessionId);
  if (state.phase === 'error') {
    return (
      <Dialog open onOpenChange={open => !open && back()} title={t("没能关闭会话")}>
        <ErrorText>{state.message}</ErrorText>
        <div className="mt-4 flex justify-end">
          <Button onClick={back}>{t("返回")}</Button>
        </div>
      </Dialog>
    );
  }
  const waiting = state.phase === 'waiting';
  const s = state.status;
  const facts = [s.turnRunning && t("回合进行中"), s.activeWorkers.length > 0 && t("worker {{v0}} 在运行", { v0: s.activeWorkers.join(t("、")) }), s.pendingQuestions > 0 && t("待答问题数：{{v0}}", { v0: s.pendingQuestions })]
    .filter(Boolean)
    .join(t(" · "));
  return (
    <Dialog
      open
      onOpenChange={open => !open && back()}
      title={waiting ? t("等待任务结束后关闭会话") : t("会话还有任务在运行")}
      description={waiting ? t("回合结束、worker 结束且没有待答问题后自动关闭。") : t("关闭会停止这个会话的托管。")}
    >
      <div className="rounded-xs bg-tile px-3 py-2 text-xs text-ink-3">
        {facts}
      </div>
      {waiting && (
        <div className="mt-3">
          <Spinner label={t("等待中")} />
        </div>
      )}
      <div className="mt-4 flex justify-end gap-2">
        <Button onClick={back}>{t("返回")}</Button>
        {!waiting && <Button onClick={() => waitThenClose(sessionId, s)}>{t("等它们结束后关闭")}</Button>}
        <Button variant="danger" onClick={() => void closeNow(sessionId, true)}>
          {t("取消 worker 并关闭")}
        </Button>
      </div>
    </Dialog>
  );
}

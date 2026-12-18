import { LoaderCircle, MessageCircleQuestion } from 'lucide-react';
import type { ModelState } from '../../protocol/generated/ModelState';
import { useSessions } from '../../store/sessions';
import { duration, useNow } from '../common/ui';
import { t, useT } from '../../l10n/t';

function modelText(status: ModelState | null, now: number): string {
  switch (status?.state) {
    case 'reasoning':
      return t("思考中");
    case 'toolCall':
      return t("调用 {{v0}}", { v0: status.name });
    case 'waiting':
      return t("等待模型响应 {{v0}} 秒", { v0: status.elapsedSecs });
    case 'compressionRequired':
      return t("压缩上下文");
    case 'responseFailed':
      return t("模型响应失败");
    case 'retrying': {
      const remaining = Math.max(0, Math.ceil((status.deadlineMs - now) / 1000));
      return t("第 {{v0}}/{{v1}} 次尝试，{{v2}} 秒后重发", { v0: status.attempt, v1: status.maxAttempts, v2: remaining });
    }
    case 'responseCompleted':
      // The response is in; its tool calls (or the next step) are running.
      return t("执行工具调用");
    default:
      return t("生成中");
  }
}

/// The running turn: what the model does, the step, the time; after Stop,
/// what the stop waits for (plan §7.5).
export function StatusLine({ sessionId }: { sessionId: string }) {
  useT();
  const turn = useSessions(s => s.timelines[sessionId]?.activeTurn);
  const status = useSessions(s => s.timelines[sessionId]?.modelStatus ?? null);
  const admin = useSessions(s => s.timelines[sessionId]?.adminRunning);
  // The same count as the sidebar row's question badge.
  const questions = useSessions(s => (s.timelines[sessionId]?.workers ?? []).reduce((n, w) => n + w.pendingQuestions.length, 0));
  const now = useNow(1000);
  if (!turn) return null;
  const facts = [turn.step !== undefined ? t("步序号：{{v0}}", { v0: turn.step }) : null, duration(Math.max(0, now - turn.startedAtMs))].filter(Boolean);
  return (
    <div className="flex items-center gap-2 py-2 text-sm text-ink-3">
      {questions > 0 && !turn.stopRequested ? (
        <MessageCircleQuestion size={14} className="text-warning" />
      ) : (
        <LoaderCircle size={14} className="animate-spin" />
      )}
      {turn.stopRequested ? (
        <span className="text-warning">
          {t("正在停止：等待当前模型响应或工具结束")}
        </span>
      ) : questions > 0 ? (
        <span className="text-warning">
          {t("等你回答（问题数：{{v0}}，见下方）", { v0: questions })}
        </span>
      ) : (
        <span>{modelText(status, now)}</span>
      )}
      <span className="text-ink-4">{facts.join(t(" · "))}</span>
      {admin && <span className="text-ink-4">{t("· worker 操作：{{v0}}", { v0: admin.label })}</span>}
    </div>
  );
}

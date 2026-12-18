import type { ContextStatus } from '../../protocol/generated/ContextStatus';
import { numeric, occupancyShare, percent } from './context_render';
import { t, useT } from '../../l10n/t';
export { calibrationLabel, occupancyShare, percent, predictionLabel, tokenCount } from './context_render';

/// Compact one-word reason for the capsule when no fresh prediction exists.
export function capsuleWaitLabel(status: ContextStatus): string | undefined {
  if (status.predictionStatus === 'ready') return undefined;
  switch (status.predictionStatus) {
    case 'waiting_for_tool_results': return t("等待工具结果");
    case 'failed': return t("预测失败");
    case 'dirty': return t("待刷新");
    case 'unavailable': return t("暂无预测");
    default: return t("未知状态");
  }
}

/// Top-bar capsule. 占用 is the next request's input estimate over the
/// effective capacity — the same figure the inspector panel's 输入预测
/// number divides by, so both surfaces always agree. Without budget data the
/// capsule shows its state word instead of a stale percentage. 缓存 is the
/// last sent request's cache read share of that request's input, as the
/// provider's usage reported it; independent of the prediction state, a real
/// 0.00% still shows.
export function ContextCapsule({ status }: { status: ContextStatus }) {
  useT();
  const share = occupancyShare(status.budget ?? undefined);
  const tone = share !== undefined && status.zone === 'high' ? 'text-error' : share !== undefined && status.zone === 'warning' ? 'text-warning' : 'text-ink';
  return <div className="flex h-6 shrink-0 items-center gap-1.5 rounded-full bg-tile px-2.5 text-xs whitespace-nowrap text-ink-3">
    <span className={tone}>{t("占用")}{' '}{share !== undefined ? percent(share) : (capsuleWaitLabel(status) ?? '—')}</span>
    {' · '}
    <span>{t("缓存")}{' '}{numeric(status.cacheReadRatio) === undefined ? '—' : percent(status.cacheReadRatio)}</span>
  </div>;
}

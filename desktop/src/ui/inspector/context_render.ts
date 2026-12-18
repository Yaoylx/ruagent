import { t, useLanguage } from '../../l10n/t';

const intlLocale = () => (useLanguage.getState().language === 'zh' ? 'zh-Hans' : 'en-US');
// Pure render-input computation for the context status surfaces: JSX-free
// so `node --test` can import this module directly.
export const numeric = (value: unknown): number | undefined =>
  typeof value === 'number' && Number.isFinite(value) && value >= 0 ? value : undefined;

/// The capsule's occupancy share: the next request's input estimate divided
/// by the effective capacity — the same quantity the inspector panel shows
/// as its big number over capacity. Undefined inputs (no budget, or a zero
/// capacity) yield undefined and the capsule falls back to its state word.
export function occupancyShare(budget: { estimate?: number | null; capacity?: number | null } | undefined): number | undefined {
  const estimate = numeric(budget?.estimate);
  const capacity = numeric(budget?.capacity);
  if (estimate === undefined || capacity === undefined || capacity === 0) return undefined;
  return estimate / capacity;
}

export const tokenCount = (value: unknown) => {
  const n = numeric(value);
  return n === undefined ? '—' : n.toLocaleString(intlLocale());
};
export const percent = (value: unknown) => {
  const n = numeric(value);
  // Intl handles the decimal separator and percent placement per locale —
  // toFixed would hard-code the ASCII dot and the trailing percent sign.
  return n === undefined ? '—' : new Intl.NumberFormat(intlLocale(), {
    style: 'percent', minimumFractionDigits: 2, maximumFractionDigits: 2,
  }).format(n);
};
export function calibrationLabel(value: unknown) {
  switch (value) {
    case 'disabled': return t("本地估算 · 校准已关闭");
    case 'pending': return t("本地估算 · 等待有效用量");
    case 'fixed': return t("按协议默认比例估算（仍为预测）");
    case 'calibrated': return t("已按上次有效输入校准（仍为预测）");
    default: return t("估算来源未知");
  }
}
export function predictionLabel(value: unknown) {
  switch (value) {
    case 'ready': return t("当前已知输入预测");
    case 'waiting_for_tool_results': return t("等待工具结果，暂不能预测完整发送");
    case 'dirty': return t("预测待刷新");
    case 'failed': return t("预测计算失败");
    case 'unavailable': return t("暂无可预测请求");
    default: return t("预测来源未知（旧快照）");
  }
}

import { ArrowLeft, FileText, RotateCw } from 'lucide-react';
import { useEffect } from 'react';
import { loadPlans, loadPlanText } from '../../kernel/actions';
import { planKey, setInspector, useInspector } from '../../store/inspector';
import { Markdown } from '../common/Markdown';
import { EmptyState, ErrorText, IconButton, relativeTime, Spinner, useNow } from '../common/ui';
import { t, useT } from '../../l10n/t';

const size = (bytes: number) => (bytes < 1024 ? `${bytes} B` : `${(bytes / 1024).toFixed(1)} KB`);

/// The project's shared plan directory (read-only). Refreshed when the tab
/// opens, when a worker finishes and when the window gets focus.
export function PlansTab({ projectKey, sessionId }: { projectKey: string; sessionId: string }) {
  useT();
  const plans = useInspector(s => s.plans[projectKey]);
  const open = useInspector(s => s.bySession[sessionId]?.plan);
  const text = useInspector(s => (open ? s.planTexts[planKey(projectKey, open)] : undefined));
  const now = useNow(60_000);
  useEffect(() => {
    void loadPlans(projectKey);
  }, [projectKey]);
  useEffect(() => {
    if (open) void loadPlanText(projectKey, open);
  }, [open, projectKey, plans?.value]);
  if (open) {
    return (
      <div className="flex h-full flex-col">
        <div className="flex h-9 shrink-0 items-center gap-1 px-2">
          <IconButton label={t("返回计划列表")} onClick={() => setInspector(sessionId, { plan: '' })}>
            <ArrowLeft size={15} />
          </IconButton>
          <span className="truncate text-sm text-ink-2">{open}</span>
        </div>
        <div className="scroll min-h-0 flex-1 px-4 pb-4">
          {text?.error && <ErrorText>{t("读取失败：")}{text.error}</ErrorText>}
          {text?.loading && !text.value && <Spinner label={t("读取计划")} />}
          {text?.value && <Markdown text={text.value.text} />}
        </div>
      </div>
    );
  }
  return (
    <div className="scroll h-full px-2 pb-3">
      <div className="flex h-8 items-center justify-between px-2 text-xs text-ink-4">
        {t("共享计划目录")}
        <IconButton label={t("刷新")} className="size-6" onClick={() => void loadPlans(projectKey)}>
          <RotateCw size={12} />
        </IconButton>
      </div>
      {plans?.error && <ErrorText className="px-2 text-xs">{t("计划列表读取失败：")}{plans.error}</ErrorText>}
      {plans?.loading && !plans.value && (
        <div className="px-2">
          <Spinner label={t("读取计划")} />
        </div>
      )}
      {plans?.value?.length === 0 && <EmptyState title={t("还没有计划")}>{t("worker 写进本项目共享计划目录的文档显示在这里。")}</EmptyState>}
      {plans?.value
        ?.slice()
        .sort((a, b) => b.modifiedMs - a.modifiedMs)
        .map(plan => (
        <button
          key={plan.name}
          type="button"
          onClick={() => setInspector(sessionId, { plan: plan.name })}
          className="flex w-full items-center gap-2 rounded-sm px-2.5 py-2 text-start text-sm hover:bg-tile-hover"
        >
          <FileText size={14} className="shrink-0 text-ink-3" />
          <span className="min-w-0 flex-1 truncate text-ink">{plan.name}</span>
          <span className="shrink-0 text-2xs text-ink-4">
            {size(plan.bytes)} · {relativeTime(plan.modifiedMs, now)}
          </span>
        </button>
        ))}
    </div>
  );
}

import { NotHosted } from './NotHosted';
import { RotateCw } from 'lucide-react';
import { useEffect, type ReactNode } from 'react';
import { loadContextReport, refreshContextReport } from '../../kernel/actions';
import { useContextPageOpen } from '../../store/context-page-open';
import { calibrationLabel, predictionLabel, tokenCount } from './ContextBudget';
import { ContextMap } from './ContextMap';
import { needContextReport, useInspector } from '../../store/inspector';
import { useSessions } from '../../store/sessions';
import { cx, Disclosure, ErrorText, IconButton, Pre, Spinner } from '../common/ui';
import { t, useT } from '../../l10n/t';


function Block({ title, children }: { title: string; children: ReactNode }) {
  useT();
  return (
    <section className="border-t border-line px-3 py-3 first:border-t-0">
      <h3 className="mb-2 text-xs font-medium text-ink-3">{title}</h3>
      {children}
    </section>
  );
}


/// `context/report` sections and the session's todos (plan §9).
export function ContextTab({ sessionId }: { sessionId: string }) {
  useT();
  const attached = useSessions(s => !!s.timelines[sessionId]?.attached);
  const working = useSessions(s => s.timelines[sessionId]?.workingState);
  const report = useInspector(s => s.contextReports[sessionId]);
  useEffect(() => {
    const tl = useSessions.getState().timelines[sessionId];
    needContextReport(sessionId, attached, tl?.epoch ?? null, tl?.seq ?? 0);
    return () => needContextReport(sessionId, false, tl?.epoch ?? null, tl?.seq ?? 0);
  }, [attached, sessionId]);
  useEffect(() => {
    if (attached) void loadContextReport(sessionId);
  }, [attached, sessionId, report?.generation]);
  if (!attached) return <NotHosted what={t("上下文报告")} />;
  const r = report?.value;
  const todos = working?.todos ?? [];
  return (
    <div className="scroll h-full pb-4">
      <div className="flex h-8 items-center justify-end gap-1 px-2">
        <button
          type="button"
          aria-label={t("查看上下文")}
          className="inline-flex h-6 items-center rounded-xs px-1.5 text-xs text-ink-3 transition-colors hover:bg-tile-hover hover:text-ink"
          onClick={() => useContextPageOpen.getState().setOpen(sessionId, true)}
        >
          {t("查看上下文")}
        </button>
        <IconButton label={t("刷新")} className="size-6" onClick={() => void refreshContextReport(sessionId)}>
          <RotateCw size={12} />
        </IconButton>
      </div>
      <Block title={t("待办（第 {{v0}} 版）", { v0: working?.revision ?? 0 })}>
        {todos.length === 0 ? (
          <div className="text-xs text-ink-4">{t("没有待办")}</div>
        ) : (
          <ul className="flex flex-col gap-1.5">
            {todos.map(todo => (
              <li key={todo.id} className="flex gap-2 text-sm">
                <span className={cx('mt-1.5 size-1.5 shrink-0 rounded-full', todo.status === 'open' ? 'bg-warning' : 'bg-ink-4')} />
                <span className={cx('selectable min-w-0 flex-1', todo.status !== 'open' ? 'text-ink-4 line-through' : 'text-ink-2')}>
                  {todo.body}
                  {todo.when && (
                    <span className="ms-1 text-xs text-ink-4">
                      （{todo.when.kind === 'beforeDelivery' ? t("交付前") : t("任务 {{v0}} 返回后", { v0: todo.when.taskId })}）
                    </span>
                  )}
                </span>
              </li>
            ))}
          </ul>
        )}
      </Block>
      {report?.error && <ErrorText className="px-3 text-xs">{t("上下文报告读取失败：")}{report.error}</ErrorText>}
      {report?.loading && !report.value && (
        <div className="px-3">
          <Spinner label={t("读取上下文报告")} />
        </div>
      )}
      {report?.value && r && (
        <>
          <Block title={t("上下文构成")}>
            {r.context_map ? <ContextMap view={r.context_map} /> : (
              <div className="text-xs text-ink-4">{predictionLabel(r.next_preview_status)} · {calibrationLabel(r.calibration_status)}</div>
            )}
          </Block>
          <Block title={t("最大的几项")}>
            {r.largest.length === 0 ? (
              <div className="text-xs text-ink-4">{t("没有")}</div>
            ) : (
              <ul className="flex flex-col gap-1 text-xs">
                {r.largest.map((item, index) => (
                  <li key={index} className="flex gap-2">
                    <span className="min-w-0 flex-1 truncate text-ink-2">{item.reference ?? item.name}</span>
                    <span className="shrink-0 text-ink-4">{tokenCount(item.estimated_tokens)}</span>
                  </li>
                ))}
              </ul>
            )}
          </Block>
          <Block title={t("警告")}>
            {r.warnings.length === 0 ? <div className="text-xs text-ink-4">{t("没有")}</div> : <Pre>{r.warnings.join('\n')}</Pre>}
          </Block>
          <Block title={t("意图提醒")}>{r.intent_reminders.length === 0 ? <div className="text-xs text-ink-4">{t("没有")}</div> : <Pre>{r.intent_reminders.join('\n')}</Pre>}</Block>
          <Block title={t("交付前意图")}>
            {r.before_delivery_intents.length === 0 ? <div className="text-xs text-ink-4">{t("没有")}</div> : <Pre>{JSON.stringify(r.before_delivery_intents, null, 2)}</Pre>}
          </Block>
          <div className="px-3 pt-2">
            <Disclosure summary={t("完整报告（JSON）")}>
              <Pre>{JSON.stringify(report.value, null, 2)}</Pre>
            </Disclosure>
          </div>
        </>
      )}
    </div>
  );
}

import { revealItemInDir } from '@tauri-apps/plugin-opener';
import { useEffect, useState, type ReactNode } from 'react';
import { control, loadTaskDetail, recover } from '../../kernel/actions';
import { describeError } from '../../kernel/client';
import type { WorkerControlKind } from '../../protocol/generated/WorkerControlKind';
import { projectByKey, useSessions } from '../../store/sessions';
import { workerStateLabel } from '../../store/timeline';
import { workerRows } from '../../store/timeline/rows';
import { useWorkers } from '../../store/workers';
import { Button, Disclosure, ErrorText, Pre, Spinner } from '../common/ui';
import { Markdown } from '../common/Markdown';
import { Row } from '../transcript/Transcript';
import { backendOf, diffStats, field, recordOf, steerable, TASK_STATUS, text } from '../workers/records';
import { CandidateSection } from './CandidateView';
import { t, useT } from '../../l10n/t';

/// Delegation, activity and result share the candidate section's inset
/// layout (CandidateView): the title stays above one bounded box that
/// scrolls its own content; no raised card, ring or shadow.
function Section({ title, children, footer }: { title: string; children: ReactNode; footer?: ReactNode }) {
  useT();
  return (
    <section className="border-t border-line px-3 py-3">
      <h3 className="mb-2 text-xs font-medium text-ink-3">{title}</h3>
      <div className="scroll max-h-48 rounded-xs bg-tile px-3 py-2">{children}</div>
      {footer}
    </section>
  );
}

const Fact = ({ label, children }: { label: string; children: ReactNode }) => (
  <div className="flex gap-2 text-xs">
    <span className="w-32 shrink-0 break-all text-ink-4">{label}</span>
    <span className="selectable min-w-0 flex-1 break-words text-ink-2">{children}</span>
  </div>
);

/// Grok's activity record (src/worker/backend/grok.rs `GrokActivity`), one line
/// per entry, with the dropped and unparsed counts.
function grokActivity(record: Record<string, unknown>): string {
  const lines = (record.activity as Record<string, unknown>[]).map(entry =>
    entry.kind === 'command'
      ? `#${String(entry.seq)} $ ${String(entry.command)} → exit ${entry.exit_code ?? '?'}${entry.timed_out ? ' (timed out)' : ''}  [${String(entry.current_dir)}]`
      : `#${String(entry.seq)} edit ${(entry.paths as string[]).join(', ')}`,
  );
  const dropped = Number(record.activity_dropped ?? 0);
  const unparsed = Number(record.activity_unparsed ?? 0);
  if (dropped > 0 || unparsed > 0) lines.push(t("（丢弃较早记录数：{{v0}}，无法解析数：{{v1}}，见事件日志）", { v0: dropped, v1: unparsed }));
  return lines.join('\n');
}

/// One task: delegation, execution, activity, result (the terminal's four
/// sections, src/tui/state.rs `WorkerTab`), candidate, controls.
export function TaskDetailView({ projectKey, sessionId, taskId }: { projectKey: string; sessionId: string; taskId: string }) {
  useT();
  const detail = useWorkers(s => s.details[taskId]);
  const live = useSessions(s => s.timelines[sessionId]?.workers.findLast(w => w.taskId === taskId));
  const root = useSessions(s => projectByKey(s, projectKey)?.root ?? '');
  const config = useSessions(s => s.configs[root]?.value);
  const liveState = live?.phase.kind;
  useEffect(() => {
    void loadTaskDetail(sessionId, taskId);
  }, [sessionId, taskId, liveState]);
  const task = detail?.value;
  const summary = task?.summary;
  const record = recordOf(task?.backend);
  const backend = task?.backend.backend;
  const profileBackend = backendOf(config, summary?.profile);
  const active = !!live?.address && live.phase.kind !== 'finished' && live.phase.kind !== 'error';
  const cleanupOpen =
    ((backend === 'claudeCode' || backend === 'codex' || backend === 'pi' || backend === 'grok' || backend === 'antigravity') && record?.cleanup_confirmed === false) ||
    (backend === 'genericAgent' && record?.idle_confirmed === false && record?.stop_confirmed !== true);
  const outcome = record ? field(record, 'outcome') : undefined;
  const stats = diffStats(record);
  return (
    <div className="scroll min-h-0 flex-1 pb-4">
      {detail?.error && <ErrorText className="px-3 py-2 text-xs">{t("任务记录读取失败：")}{detail.error}</ErrorText>}
      {!task && !detail?.error && (
        <div className="px-3 py-3">
          <Spinner label={t("读取任务记录")} />
        </div>
      )}
      <div className="flex flex-col gap-1 px-3 pb-3">
        <Fact label={t("状态")}>
          <span>
            {live ? workerStateLabel(live) : summary ? t(TASK_STATUS[summary.status]) : '…'}
          </span>
        </Fact>
        {summary?.profile && <Fact label="profile">{`${summary.profile}${profileBackend ? `（${profileBackend}）` : ''}`}</Fact>}
        {summary && <Fact label={t("第几次")}>{summary.attempt}</Fact>}
        {task?.cwd && <Fact label={t("目录")}>{task.worktreePath ?? task.cwd}</Fact>}
        {(task?.sessionId ?? live?.workerSessionId) && <Fact label={t("原生会话")}>{task?.sessionId ?? live?.workerSessionId}</Fact>}
        {backend === 'antigravity' && text(field(record ?? {}, 'binding', 'external_session_id')) && (
          <Fact label={t("agy 会话")}>{text(field(record ?? {}, 'binding', 'external_session_id'))}</Fact>
        )}
        {summary?.lastError && <ErrorText className="mt-1 text-xs">{summary.lastError}</ErrorText>}
      </div>
      <Controls
        sessionId={sessionId}
        taskId={taskId}
        active={active}
        canSteer={steerable(profileBackend)}
        cleanupOpen={cleanupOpen}
      />
      <Section title={t("委派")}>
        <Markdown text={live?.delegationPrompt ?? summary?.prompt ?? '…'} />
        {live?.resumedFrom && <div className="mt-1 text-xs text-ink-3">{t("继续自任务")}{live.resumedFrom}</div>}
        {live?.prompt ? (
          <Disclosure summary={t("worker 实际收到的提示词（字数：{{v0}}）", { v0: live.prompt.length })} className="mt-1">
            <Pre>{live.prompt}</Pre>
          </Disclosure>
        ) : (
          <div className="mt-1 text-xs text-ink-4">{t("worker 实际收到的提示词只在本应用启动它时可见，任务记录不保存")}</div>
        )}
      </Section>
      <Section title={t("活动")} footer={task?.eventLog ? <EventLog path={task.eventLog} /> : undefined}>
        {live && live.activity.length > 0 ? (
          <>
            {workerRows(live).map(row => (
              <Row key={row.key} row={row} sessionId={sessionId} />
            ))}
          </>
        ) : (
          <div className="text-xs text-ink-4">{t("没有本应用收到的活动；完整记录在事件日志里")}</div>
        )}
        {live?.controlResults.map((result, index) => (
          <div key={index} className="mt-1 text-xs text-ink-3">
            {t("控制结果：")}{result}
          </div>
        ))}
      </Section>
      <Section
        title={t("结果")}
        footer={
          summary?.result ? (
            <Disclosure summary={t("详情（改动文件、测试、用量、诊断）")} className="mt-2">
              <div className="mt-1 flex flex-col gap-1">
                {summary.result.changedFiles && (
                  <Fact label={t("改动文件")}>{summary.result.changedFiles.length ? summary.result.changedFiles.join('\n') : t("无")}</Fact>
                )}
                {summary.result.tests && (
                  <Fact label={t("测试")}>{summary.result.tests.map(test => `${test.command}：${test.status}`).join('\n') || t("无")}</Fact>
                )}
                {summary.result.remainingIssues.length > 0 && <Fact label={t("遗留问题")}>{summary.result.remainingIssues.join('\n')}</Fact>}
                {summary.result.usage && (
                  <Fact label={t("用量")}>
                    {t("输入 {{v0}} · 输出 {{v1}} · 缓存读 {{v2}}", { v0: summary.result.usage.inputTokens, v1: summary.result.usage.outputTokens, v2: summary.result.usage.cachedReadTokens })}
                  </Fact>
                )}
                {record && (backend === 'claudeCode' || backend === 'codex' || backend === 'pi' || backend === 'antigravity') && (
                  <>
                    <Fact label="termination">{text(field(outcome, 'termination')) ?? '—'}</Fact>
                    <Fact label="stop_reason">{text(field(outcome, 'stop_reason')) ?? '—'}</Fact>
                    <Fact label="cleanup_confirmed">{String(record.cleanup_confirmed ?? '—')}</Fact>
                    {(stats.before !== undefined || stats.after !== undefined) && (
                      <Disclosure summary={t("Git 观察（开始前 / 结束后）")} className="mt-1">
                        <Pre>{t("开始前\n{{v0}}\n\n结束后\n{{v1}}", { v0: stats.before?.trim() || t("（干净）"), v1: stats.after?.trim() || t("（干净）") })}</Pre>
                        {stats.attribution && <div className="mt-1 text-xs text-ink-4">{stats.attribution}</div>}
                      </Disclosure>
                    )}
                  </>
                )}
                {record && backend === 'grok' && (
                  <>
                    <Fact label="Grok">{text(record.agent_version) ?? '—'}</Fact>
                    <Fact label="termination">{text(field(outcome, 'termination')) ?? '—'}</Fact>
                    <Fact label="stop_reason">{text(field(outcome, 'stop_reason')) ?? '—'}</Fact>
                    <Fact label="cleanup_confirmed">{String(record.cleanup_confirmed ?? '—')}</Fact>
                    {Array.isArray(record.activity) && record.activity.length > 0 && (
                      <Disclosure summary={t("活动记录（条目数：{{v0}}）", { v0: record.activity.length })} className="mt-1">
                        <Pre>{grokActivity(record)}</Pre>
                      </Disclosure>
                    )}
                  </>
                )}
                {record && backend === 'genericAgent' && (
                  <>
                    <Fact label="termination">{text(record.termination) ?? '—'}</Fact>
                    <Fact label="idle_confirmed">{String(record.idle_confirmed ?? '—')}</Fact>
                    <Fact label="stop_confirmed">{String(record.stop_confirmed ?? '—')}</Fact>
                  </>
                )}
              </div>
            </Disclosure>
          ) : undefined
        }
      >
        {summary?.result ? (
          <Markdown text={summary.result.summary} />
        ) : (
          <div className="text-xs text-ink-4">{live?.error ?? (summary ? t("还没有结果") : '…')}</div>
        )}
      </Section>
      {summary && <CandidateSection candidate={summary.candidate} />}
    </div>
  );
}

function EventLog({ path }: { path: string }) {
  useT();
  const [error, setError] = useState<string | null>(null);
  return (
    <div className="mt-2 flex flex-col gap-1">
      <div className="selectable font-mono text-2xs break-all text-ink-4">{path}</div>
      <Button variant="ghost" className="self-start" onClick={() => revealItemInDir(path).catch(e => setError(String(e)))}>
        {t("在 Finder 中显示事件日志")}
      </Button>
      {error && <ErrorText className="text-xs">{error}</ErrorText>}
    </div>
  );
}

function Controls(props: { sessionId: string; taskId: string; active: boolean; canSteer: boolean; cleanupOpen: boolean }) {
  useT();
  const { sessionId, taskId, active, canSteer, cleanupOpen } = props;
  const live = useSessions(s => s.timelines[sessionId]?.workers.findLast(w => w.taskId === taskId));
  const [input, setInput] = useState<{ kind: WorkerControlKind; text: string } | null>(null);
  const [busy, setBusy] = useState(false);
  const [message, setMessage] = useState<{ error: boolean; text: string } | null>(null);
  const run = async (action: () => Promise<unknown>, done: string) => {
    setBusy(true);
    setMessage(null);
    try {
      const result = await action();
      setMessage({ error: false, text: result && typeof result === 'object' && !('taskId' in result) ? `${done}：${JSON.stringify(result)}` : done });
      setInput(null);
    } catch (e) {
      setMessage({ error: true, text: describeError(e) });
    } finally {
      setBusy(false);
    }
  };
  const address = live?.address;
  const send = (kind: WorkerControlKind, value?: string) =>
    address ? control(sessionId, address, kind, value) : Promise.reject(new Error(t("worker 没有控制通道")));
  if (!active && !cleanupOpen) return null;
  return (
    <div className="px-3 pb-3">
      <div className="flex flex-wrap gap-1.5">
        {active && (
          <Button variant="danger" busy={busy} onClick={() => void run(() => send('cancel'), t("已发送取消"))}>
            {t("取消")}
          </Button>
        )}
        {active && (
          <Button disabled={!canSteer} title={canSteer ? undefined : t("只有 Pi 支持引导和后续")} onClick={() => setInput({ kind: 'steer', text: '' })}>
            {t("引导")}
          </Button>
        )}
        {active && (
          <Button disabled={!canSteer} title={canSteer ? undefined : t("只有 Pi 支持引导和后续")} onClick={() => setInput({ kind: 'followUp', text: '' })}>
            {t("后续")}
          </Button>
        )}
        {cleanupOpen && !active && (
          <Button busy={busy} onClick={() => void run(() => recover(sessionId, taskId), t("已恢复"))}>
            {t("核对退出状态并恢复")}
          </Button>
        )}
      </div>
      {input && (
        <div className="mt-2 flex flex-col gap-1.5">
          <textarea
            autoFocus
            rows={2}
            value={input.text}
            onChange={e => setInput({ ...input, text: e.target.value })}
            placeholder={input.kind === 'steer' ? t("引导 worker 的话") : t("做完之后接着做什么")}
            className="selectable w-full resize-y rounded-xs bg-bg px-2 py-1.5 text-sm outline-none"
          />
          <div className="flex justify-end gap-1.5">
            <Button onClick={() => setInput(null)}>{t("取消")}</Button>
            <Button
              variant="primary"
              busy={busy}
              disabled={!input.text.trim()}
              onClick={() => void run(() => send(input.kind, input.text.trim()), t("已发送"))}
            >
              {t("发送")}
            </Button>
          </div>
        </div>
      )}
      {message && (message.error ? <ErrorText className="mt-1.5 text-xs">{message.text}</ErrorText> : <div className="mt-1.5 text-xs text-ink-3">{message.text}</div>)}
    </div>
  );
}

import { MessageCircleQuestion } from 'lucide-react';
import { useState, type ReactNode } from 'react';
import { answer } from '../../kernel/actions';
import { describeError } from '../../kernel/client';
import type { WorkerAddress } from '../../protocol/generated/WorkerAddress';
import type { WorkerAnswer } from '../../protocol/generated/WorkerAnswer';
import type { WorkerQuestion } from '../../protocol/generated/WorkerQuestion';
import { useSessions } from '../../store/sessions';
import { Button, duration, ErrorText, Pre, useNow } from '../common/ui';
import { field, text, type Json } from '../workers/records';
import { t, useT } from '../../l10n/t';

const MAX_TEXT = 1024 * 1024;
// Values are the Chinese source keys; t() resolves them at render time.
const KIND_LABELS: Record<string, string> = {
  allow_once: "允许一次",
  allow_always: "总是允许",
  reject_once: "拒绝一次",
  reject_always: "总是拒绝",
};
const SOURCES: Record<string, string> = {
  'session/request_permission': "请求权限",
  '_pi/input': "Pi 需要输入",
  '_ga/input': "GenericAgent 需要输入",
};

type Option = { optionId: string; name: string; kind?: string };
function options(details: unknown): Option[] {
  const list = field(details, 'options');
  if (!Array.isArray(list)) return [];
  return list.flatMap(item => {
    const optionId = text(field(item, 'optionId'));
    if (!optionId) return [];
    const kind = text(field(item, 'kind'));
    return [{ optionId, name: text(field(item, 'name')) ?? optionId, ...(kind ? { kind } : {}) }];
  });
}

/// The worker's replies after an answer was sent: a mismatched option or
/// "no longer pending", as notice entries or control results — the answer
/// rejection paths of the `WorkerControl::Answer` handlers in
/// src/worker/backend/claude.rs and src/worker/backend/pi.rs.
function useReplies(sessionId: string, taskId: string, since: { results: number; activity: number } | null): string[] {
  const worker = useSessions(s => s.timelines[sessionId]?.workers.findLast(w => w.taskId === taskId));
  if (!since || !worker) return [];
  const activity = worker.activity
    .slice(since.activity)
    .flatMap(entry => (entry.kind === 'notice' ? entry.text.split('\n') : []))
    .filter(Boolean);
  return [...worker.controlResults.slice(since.results), ...activity].filter(line => /pending|does not match|options|no longer/i.test(line));
}

export function QuestionCard({
  sessionId,
  taskId,
  address,
  question,
  since,
}: {
  sessionId: string;
  taskId: string;
  address: WorkerAddress;
  question: WorkerQuestion;
  since: number;
}) {
  useT();
  const now = useNow(1000);
  const [sent, setSent] = useState<{ results: number; activity: number } | null>(null);
  const [error, setError] = useState<string | null>(null);
  const replies = useReplies(sessionId, taskId, sent);
  const send = async (value: WorkerAnswer) => {
    const worker = useSessions.getState().timelines[sessionId]?.workers.findLast(w => w.taskId === taskId);
    setError(null);
    setSent({ results: worker?.controlResults.length ?? 0, activity: worker?.activity.length ?? 0 });
    try {
      await answer(sessionId, address, question.requestId, value);
    } catch (e) {
      setSent(null);
      setError(describeError(e));
    }
  };
  const busy = sent !== null && replies.length === 0;
  let body: ReactNode;
  if (question.method === 'session/request_permission') body = <Permission question={question} busy={busy} send={send} />;
  else if (question.method === '_pi/input') body = <PiInput question={question} busy={busy} send={send} />;
  else if (question.method === '_ga/input') body = <GaInput question={question} busy={busy} send={send} />;
  else
    body = (
      <>
        <Pre>{JSON.stringify(question.details, null, 2)}</Pre>
        <div className="mt-3 flex justify-end">
          <Button disabled={busy} onClick={() => void send({ kind: 'cancelled' })}>
            {t("忽略")}
          </Button>
        </div>
      </>
    );
  return (
    <div className="py-2">
      <div className="rounded-md bg-warning/7 px-4 py-3.5">
        <div className="mb-2 flex items-center gap-2 text-xs text-ink-3">
          <MessageCircleQuestion size={14} className="text-warning" />
          <span className="font-medium text-warning">{SOURCES[question.method] ? t(SOURCES[question.method]!) : question.method}</span>
          <span className="font-mono">{taskId}</span>
          <div className="flex-1" />
          {since > 0 && <span>{t("已等待")}{duration(now - since)}</span>}
        </div>
        {body}
        {sent && replies.length === 0 && <div className="mt-2 text-xs text-ink-3">{t("已提交，等待 worker 确认")}</div>}
        {replies.map(reply => (
          <div key={reply} className="mt-2 text-xs text-warning">
            worker：{reply}
          </div>
        ))}
        {error && <ErrorText className="mt-2">{error}</ErrorText>}
      </div>
    </div>
  );
}

type Props = { question: WorkerQuestion; busy: boolean; send: (value: WorkerAnswer) => Promise<void> };

function Permission({ question, busy, send }: Props) {
  useT();
  const details = question.details as Json;
  const title = text(field(details, 'toolCall', 'title')) ?? question.title;
  const kind = text(field(details, 'toolCall', 'kind'));
  const raw = field(details, 'toolCall', 'rawInput');
  const choices = options(details);
  return (
    <>
      <div className="selectable text-sm font-medium text-ink">{title}</div>
      {kind && <div className="mt-0.5 text-xs text-ink-3">{t("种类：")}{kind}</div>}
      {raw !== undefined && <Pre className="mt-2 max-h-48">{JSON.stringify(raw, null, 2)}</Pre>}
      <div className="mt-3 flex flex-wrap items-center gap-2">
        {choices.map(option => (
          <Button
            key={option.optionId}
            variant={option.kind === 'allow_once' ? 'primary' : 'secondary'}
            disabled={busy}
            title={option.name}
            onClick={() => void send({ kind: 'selected', optionId: option.optionId })}
          >
            {option.name ?? (KIND_LABELS[option.kind ?? ''] ? t(KIND_LABELS[option.kind ?? '']!) : undefined) ?? option.optionId}
          </Button>
        ))}
        <Button variant="ghost" disabled={busy} onClick={() => void send({ kind: 'cancelled' })}>
          {t("忽略")}
        </Button>
      </div>
      {choices.some(o => o.kind === 'allow_always') && (
        <div className="mt-2 text-xs text-ink-3">{t("“总是允许”类的选项由后端自己定义其作用范围，可能覆盖之后同类操作。")}</div>
      )}
    </>
  );
}

function PiInput({ question, busy, send }: Props) {
  useT();
  const [value, setValue] = useState(text(field(question.details, 'prefill')) ?? '');
  const placeholder = text(field(question.details, 'placeholder'));
  const tooLong = new TextEncoder().encode(value).length > MAX_TEXT;
  return (
    <>
      <div className="selectable text-sm font-medium text-ink">{question.title}</div>
      <textarea
        value={value}
        onChange={e => setValue(e.target.value)}
        placeholder={placeholder}
        rows={3}
        className="selectable mt-2 w-full resize-y rounded-xs bg-bg px-2.5 py-2 text-sm text-ink outline-none"
      />
      {tooLong && <ErrorText className="text-xs">{t("超过 1 MiB，worker 不接受")}</ErrorText>}
      <div className="mt-2 flex justify-end gap-2">
        <Button variant="ghost" disabled={busy} onClick={() => void send({ kind: 'cancelled' })}>
          {t("取消")}
        </Button>
        <Button variant="primary" disabled={busy || tooLong} onClick={() => void send({ kind: 'text', value })}>
          {t("提交")}
        </Button>
      </div>
    </>
  );
}

function GaInput({ question, busy, send }: Props) {
  useT();
  const [value, setValue] = useState('');
  const asked = text(field(question.details, 'question')) ?? question.title;
  return (
    <>
      <div className="selectable text-sm font-medium whitespace-pre-wrap text-ink">{asked}</div>
      <div className="mt-3 flex flex-wrap gap-2">
        {options(question.details).map(option => (
          <Button key={option.optionId} disabled={busy} onClick={() => void send({ kind: 'selected', optionId: option.optionId })}>
            {option.name}
          </Button>
        ))}
      </div>
      <div className="mt-2 flex gap-2">
        <input
          value={value}
          onChange={e => setValue(e.target.value)}
          placeholder={t("或者直接写回答")}
          className="selectable h-7 min-w-0 flex-1 rounded-xs bg-bg px-2.5 text-sm text-ink outline-none"
        />
        <Button variant="primary" disabled={busy || !value.trim()} onClick={() => void send({ kind: 'text', value })}>
          {t("提交")}
        </Button>
        <Button variant="ghost" disabled={busy} onClick={() => void send({ kind: 'cancelled' })}>
          {t("忽略")}
        </Button>
      </div>
    </>
  );
}

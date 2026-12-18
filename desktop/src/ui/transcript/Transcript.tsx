import { useEffect, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { VList, type VListHandle } from 'virtua';
import { selectSession } from '../../kernel/actions';
import { describeError } from '../../kernel/client';
import { loadOlder } from '../../kernel/sync';
import { useSessions } from '../../store/sessions';
import { displayRows, type DisplayRow } from '../../store/timeline/rows';
import { Button, ErrorText, Spinner } from '../common/ui';
import { DelegationCard } from './DelegationCard';
import { QuestionCard } from './QuestionCard';
import { AssistantRow, SystemRow, ThinkingRow, ToolGroup, ToolLine, UserRow } from './Rows';
import { StatusLine } from './StatusLine';
import { TurnTail, UndoControl } from './TurnTail';
import { useLanguage, t, useT } from '../../l10n/t';

export function Row({ row, sessionId }: { row: DisplayRow; sessionId: string }) {
  useT();
  switch (row.kind) {
    case 'user':
      return <UserRow text={row.text} />;
    case 'assistant':
      return <AssistantRow text={row.text} streaming={row.streaming} />;
    case 'thinking':
      return <ThinkingRow text={row.text} streaming={row.streaming} />;
    case 'hiddenReasoning':
      return <div className="py-1 text-xs text-ink-4">{t("（推理内容只以加密形式保存，无法显示）")}</div>;
    case 'refusal':
      return <div className="selectable py-2 text-base text-error">{t("模型拒绝：{{v0}}", { v0: row.text })}</div>;
    case 'tool':
      return <ToolLine tool={row.tool} />;
    case 'toolGroup':
      return <ToolGroup tools={row.tools} rows={row.rows} />;
    case 'delegation':
      return (
        <DelegationCard
          sessionId={sessionId}
          taskId={row.taskId}
          tool={row.tool}
          workerAttributed={row.workerAttributed === true}
        />
      );
    case 'system':
      return <SystemRow tone={row.tone} text={row.text} {...(row.detail ? { detail: row.detail } : {})} />;
    case 'tail':
      return <TurnTail sessionId={sessionId} tail={row.tail} />;
    case 'status':
      return <StatusLine sessionId={sessionId} />;
    case 'undo':
      return <UndoControl sessionId={sessionId} />;
    case 'question':
      return <QuestionCard sessionId={sessionId} taskId={row.taskId} address={row.address} question={row.question} since={row.since} />;
  }
}

const NEAR_END = 120;

/// The conversation of one session: virtualized (virtua), sticks to the
/// end while it grows, loads the previous history page at the top.
export function Transcript({ projectKey, sessionId }: { projectKey: string; sessionId: string }) {
  useT();
  const state = useSessions(s => s.timelines[sessionId]);
  const language = useLanguage(s => s.language);
  const loadError = useSessions(s => s.loadErrors[sessionId]);
  const scrollTo = useSessions(s => s.scrollTo);
  // `language` in the deps: historyRow() bakes translated chrome into the
  // rows, and state does not change when the user switches language — the
  // memo must, or the transcript keeps the old language until the next event.
  const rows = useMemo(() => (state ? displayRows(state) : []), [state, language]);
  const list = useRef<VListHandle>(null);
  const atEnd = useRef(true);
  const lastOffset = useRef(0);
  const firstKey = useRef<string | undefined>(undefined);
  const [shift, setShift] = useState(false);
  const [older, setOlder] = useState<{ loading: boolean; error?: string }>({ loading: false });

  // Prepending older rows keeps the position from the end (`shift`).
  useLayoutEffect(() => {
    const first = rows[0]?.key;
    setShift(firstKey.current !== undefined && first !== firstKey.current && rows.some(r => r.key === firstKey.current));
    firstKey.current = first;
  }, [rows]);

  const toEnd = () => {
    if (atEnd.current && rows.length > 0) list.current?.scrollToIndex(rows.length - 1, { align: 'end' });
  };
  useLayoutEffect(toEnd, [rows]);

  useEffect(() => {
    if (!scrollTo || scrollTo.sessionId !== sessionId) return;
    const index = rows.findIndex(r => r.key === scrollTo.key);
    if (index < 0) return;
    atEnd.current = false;
    list.current?.scrollToIndex(index, { align: 'center' });
    useSessions.setState({ scrollTo: null });
  }, [rows, scrollTo, sessionId]);

  // Only the user scrolling up leaves the end; rows growing or being
  // measured (the offset then trails the new size) do not.
  const onScroll = (offset: number) => {
    const handle = list.current;
    if (!handle) return;
    const near = offset + handle.viewportSize >= handle.scrollSize - NEAR_END;
    if (near) atEnd.current = true;
    else if (offset < lastOffset.current - 2) atEnd.current = false;
    lastOffset.current = offset;
    if (offset < 400 && state?.hasMoreBefore && !older.loading && !older.error) {
      setOlder({ loading: true });
      loadOlder(sessionId).then(
        () => setOlder({ loading: false }),
        error => setOlder({ loading: false, error: describeError(error) }),
      );
    }
  };

  if (loadError && !state?.historyLoaded) {
    return (
      <div className="flex flex-1 flex-col items-center justify-center gap-3 px-8">
        <ErrorText className="max-w-xl text-center">{t("会话读取失败：")}{loadError}</ErrorText>
        <Button onClick={() => void selectSession(projectKey, sessionId)}>{t("重试")}</Button>
      </div>
    );
  }
  if (!state?.historyLoaded) {
    return (
      <div className="mx-auto flex w-full max-w-[var(--ds-column)] flex-1 flex-col gap-4 px-6 pt-8">
        <div className="skeleton ms-auto h-9 w-2/5" />
        <div className="skeleton h-4 w-4/5" />
        <div className="skeleton h-4 w-3/5" />
        <div className="skeleton h-4 w-2/3" />
      </div>
    );
  }
  if (rows.length === 0) {
    return (
      <div className="flex flex-1 items-center justify-center text-sm text-ink-4">
        {t("这个会话还没有消息")}
      </div>
    );
  }
  return (
    <div className="relative min-h-0 flex-1">
      {loadError &&<ErrorText className="absolute top-2 end-6 start-6 z-10 rounded-xs bg-raised px-3 py-2 shadow-raised">{loadError}</ErrorText>}
      <VList ref={list} data={rows} shift={shift} onScroll={onScroll} onResize={toEnd} className="scroll h-full" style={{ height: '100%' }}>
        {(row, index) => (
          <div key={row.key} className="mx-auto w-full max-w-[var(--ds-column)] px-6">
            {index === 0 && (
              <div className="flex h-10 items-center justify-center text-xs text-ink-4">
                {older.loading ? (
                  <Spinner label={t("读取更早的消息")} />
                ) : older.error ? (
                  <span className="text-error">{t("更早的消息读取失败：")}{older.error}</span>
                ) : state.hasMoreBefore ? (
                  t("向上滚动读取更早的消息")
                ) : state.legacyFormat ? (
                  t("会话开始（旧格式：运行时续写显示为用户消息）")
                ) : (
                  t("会话开始")
                )}
              </div>
            )}
            <Row row={row} sessionId={sessionId} />
            {index === rows.length - 1 && <div className="h-6" />}
          </div>
        )}
      </VList>
    </div>
  );
}

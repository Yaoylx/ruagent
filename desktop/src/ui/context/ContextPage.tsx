// 上下文投影页：当前会话的上下文事实视图。静态页面 —— 快照随加载动作
// 更新，没有倒计时、轮询或后台动画；轨道的宽度、颜色与折叠全部来自
// 真实字节与真实提交回执，从不合成样式化数据。
//
// 版面：bg-bg 留白，分层靠色块（tile / raised）不靠边框；口径与免责
// 说明收进 (i) 的 title，画面上只留事实。一行片段索引（toolbar）是
// 键盘入口，检查区按选区显示范围头、详情与分页列表。
import { useEffect, useRef, type ReactNode } from 'react';
import { Info, LoaderCircle, RotateCw, X } from 'lucide-react';
import {
  closeProjectionDetail,
  jumpProjectionToMessage,
  loadContextProjection,
  openProjectionDetail,
  releaseContextView,
  selectProjectionPage,
} from '../../kernel/actions';
import { useSessions } from '../../store/sessions';
import { setInspector } from '../../store/inspector';
import { usePrefs } from '../../store/prefs';
import { invalidateContextView, useContextView, type DetailTarget, type PageState, type Selection } from '../../store/context-view';
import type { ContextProjection } from '../../protocol/generated/ContextProjection';
import type { ProjectionItem } from '../../protocol/generated/ProjectionItem';
import { cx, ErrorText, IconButton, Spinner } from '../common/ui';
import { tokenCount, predictionLabel } from '../inspector/context_render';
import { Row } from '../transcript/Transcript';
import { historyRow } from '../../store/timeline/rows';
import { Tracks, pieceLabel, type PieceSelection } from './Tracks';
import { t, useT } from '../../l10n/t';

const roleLabel = (role: string) =>
  role === 'user' ? t('用户') : role === 'assistant' ? t('助手') : role === 'tool' ? t('工具') : role === 'system' ? t('系统') : role;

/// One statistic of the top row; dt and dd must stay directly adjacent
/// in the markup — the tests assert the pair as one unit.
function Stat({ label, value, primary, title }: { label: string; value: string; primary?: boolean; title?: string }) {
  useT();
  return (
    <div title={title}>
      <dt className="text-xs text-ink-3">{label}</dt>
      <dd
        className={
          primary
            ? 'mt-1 text-[28px] leading-none font-semibold tracking-tight tabular-nums text-ink'
            : 'mt-1 text-xl leading-none font-medium tabular-nums text-ink-2'
        }
      >
        {value}
      </dd>
    </div>
  );
}

function stateBadge(item: ProjectionItem): { text: string; tone: string } | undefined {
  if (item.state.kind === 'hidden') return { text: t('隐藏'), tone: 'text-ink-4' };
  if (item.state.kind === 'kept') return { text: t('保留'), tone: 'text-ink-2' };
  return undefined;
}

const BADGE = 'shrink-0 rounded-3xs bg-tile-active px-1.5 text-[11px] leading-[18px]';

/// One small block-id chip (batch siblings, direct replacements) —
/// clicking opens the block's summary. The caller composes the content.
function BlockChip({
  blockId,
  topic,
  sessionId,
  epoch,
  children,
}: {
  blockId: string;
  topic: string;
  sessionId: string;
  epoch: string | null;
  children: ReactNode;
}) {
  useT();
  return (
    <button
      type="button"
      title={`${blockId}「${topic}」`}
      className="inline-flex h-6 items-center gap-1.5 rounded-2xs bg-tile-hover px-2 text-xs text-ink-2 hover:bg-tile-active hover:text-ink"
      onClick={() => openProjectionDetail(sessionId, epoch, { kind: 'summary', blockId })}
    >
      {children}
    </button>
  );
}

/// The scope header of the inspection area: the entity facts of the
/// selected block, or the plain facts of a selected piece.
function ScopeHeader({
  className,
  projection,
  selection,
  detailTarget,
  sessionId,
  epoch,
  onSelectPiece,
}: {
  className?: string;
  projection: ContextProjection;
  selection: Selection;
  detailTarget?: DetailTarget;
  sessionId: string;
  epoch: string | null;
  onSelectPiece: (index: number) => void;
}) {
  useT();
  const scope = selection.scope;
  if (scope.kind === 'block') {
    const block = projection.blocks.find(candidate => candidate.blockId === scope.blockId);
    if (!block) {
      return (
        <div className={className}>
          <span className="inline-flex h-6 items-center rounded-2xs px-2 text-xs font-medium tabular-nums text-bg" style={{ background: 'var(--ds-map-history)' }}>
            {scope.blockId}
          </span>
        </div>
      );
    }
    const showSummary = detailTarget?.key !== `summary:${block.blockId}`;
    return (
      <div className={className}>
        <div className="flex items-center gap-2.5">
          <span className="inline-flex h-6 items-center rounded-2xs px-2 text-xs font-medium tabular-nums text-bg" style={{ background: 'var(--ds-map-history)' }}>
            {block.blockId}
          </span>
          <h2 className="min-w-0 flex-1 truncate text-base font-semibold text-ink">{block.topic}</h2>
          {showSummary && (
            <button
              type="button"
              className="h-7 shrink-0 rounded-xs px-2.5 text-xs text-ink-3 hover:bg-tile-hover hover:text-ink"
              onClick={() => openProjectionDetail(sessionId, epoch, { kind: 'summary', blockId: block.blockId })}
            >
              {t("摘要")}
            </button>
          )}
        </div>
        <dl className="mt-3 flex flex-wrap gap-x-8 gap-y-2 text-xs">
          <div className="flex items-baseline gap-2" title={t("原始约 {{v0}} → 摘要约 {{v1}} tokens", { v0: tokenCount(block.rawTokens), v1: tokenCount(block.summaryTokens) })}>
            <dt className="text-ink-4">{t("压缩")}</dt>
            <dd className="text-ink-2 tabular-nums">{`${tokenCount(block.rawTokens)} → ${tokenCount(block.summaryTokens)}`}</dd>
          </div>
          <div className="flex items-baseline gap-2">
            <dt className="text-ink-4">{t("成员")}</dt>
            <dd className="text-ink-2 tabular-nums">
              {t("{{v0}} 条", { v0: block.messages })}
              {block.pieces.length > 1 ? t("，分 {{v0}} 段", { v0: block.pieces.length }) : ''}
            </dd>
          </div>
          {block.archivesUserOriginals ? (
            <div className="flex items-baseline gap-2" title={t("原文已归档，可按引用读回")}>
              <dt className="text-ink-4">{t("原文")}</dt>
              <dd className="text-ink-2 tabular-nums">{t("已归档")}</dd>
            </div>
          ) : (
            block.keptMessages > 0 && (
              <div className="flex items-baseline gap-2" title={t("随摘要原样发送，约 {{v0}} tokens", { v0: tokenCount(block.keptTokens) })}>
                <dt className="text-ink-4">{t("原文")}</dt>
                <dd className="text-ink-2 tabular-nums">{t("保留 {{v0}} 条原话", { v0: block.keptMessages })}</dd>
              </div>
            )
          )}
          <div className="flex items-baseline gap-2">
            <dt className="text-ink-4">{t("来源")}</dt>
            {block.commit ? (
              <dd className="text-ink-2 tabular-nums">
                <span className="inline-flex items-baseline gap-2">
                  <button
                    type="button"
                    title={t("提交调用 {{v0}}", { v0: block.commit.callId })}
                    className="text-ink-3 hover:text-ink"
                    onClick={() => {
                      jumpProjectionToMessage(sessionId, epoch, block.commit!.callMessageId);
                      openProjectionDetail(sessionId, epoch, { kind: 'call', callId: block.commit!.callId });
                    }}
                  >
                    {t("调用")}
                  </button>
                  <button
                    type="button"
                    className="text-ink-3 hover:text-ink"
                    onClick={() => jumpProjectionToMessage(sessionId, epoch, block.commit!.resultMessageId)}
                  >
                    {t("结果")}
                  </button>
                </span>
              </dd>
            ) : (
              <dd className="text-ink-2 tabular-nums" title={t("没有可核对的提交回执")}>{t("未知")}</dd>
            )}
          </div>
          {block.commit && block.commit.batch.length > 1 && (
            <div className="flex items-baseline gap-2">
              <dt className="text-ink-4">{t("同批")}</dt>
              <dd className="flex flex-wrap items-baseline gap-1.5 text-ink-2">
                {block.commit.batch
                  .filter(mark => mark.blockId !== block.blockId)
                  .map(mark => (
                    <BlockChip key={mark.blockId} blockId={mark.blockId} topic={mark.topic} sessionId={sessionId} epoch={epoch}>
                      {mark.blockId}
                      {!mark.active && <span className="text-ink-4">{t("已替换")}</span>}
                    </BlockChip>
                  ))}
              </dd>
            </div>
          )}
          {block.commit && block.commit.directReplaced.length > 0 && (
            <div className="flex items-baseline gap-2">
              <dt className="text-ink-4">{t("替换")}</dt>
              <dd className="flex flex-wrap items-baseline gap-1.5 text-ink-2">
                {block.commit.directReplaced.map(mark => (
                  <BlockChip key={mark.blockId} blockId={mark.blockId} topic={mark.topic} sessionId={sessionId} epoch={epoch}>
                    {mark.blockId}
                    <span className="max-w-40 truncate text-ink-3">{mark.topic}</span>
                  </BlockChip>
                ))}
              </dd>
            </div>
          )}
        </dl>
      </div>
    );
  }
  const piece = projection.pieces.find(candidate => candidate.startId === scope.startId && candidate.endId === scope.endId);
  if (!piece) return null;
  const pieceIndex = projection.pieces.indexOf(piece);
  const block = piece.blockId ? projection.blocks.find(candidate => candidate.blockId === piece.blockId) : undefined;
  const compressed = piece.blockId !== null;
  const protectionReasons = piece.protected.flatMap(entry => entry.reasons);
  return (
    <div className={className}>
      <div className="flex flex-wrap items-baseline gap-x-3 gap-y-1">
        <h2 className="text-base font-semibold tabular-nums text-ink">{pieceLabel(piece)}</h2>
        <span className="text-xs text-ink-3">
          {compressed ? `${tokenCount(piece.rawTokens)} → ${tokenCount(piece.projectedTokens)}` : `${tokenCount(piece.rawTokens)} tokens`}
        </span>
        {piece.blockId && block && (
          <button
            type="button"
            title={`${piece.blockId}「${block.topic}」`}
            className="inline-flex h-6 items-center gap-1.5 rounded-2xs bg-tile-hover px-2 text-xs text-ink-2 hover:bg-tile-active hover:text-ink"
            onClick={() => onSelectPiece(pieceIndex)}
          >
            {piece.blockId}
          </button>
        )}
        {protectionReasons.length > 0 && (
          <span className="text-xs text-ink-4" title={protectionReasons.join('；')}>{t("受保护")}</span>
        )}
        {piece.pendingCalls > 0 && <span className="text-xs text-ink-4">{t("{{v0}} 个调用进行中", { v0: piece.pendingCalls })}</span>}
      </div>
    </div>
  );
}

/// One item row of the page list.
function ItemRow({
  item,
  sessionId,
  epoch,
  focused,
}: {
  item: ProjectionItem;
  sessionId: string;
  epoch: string | null;
  focused: boolean;
}) {
  useT();
  const state = stateBadge(item);
  const rowRef = useRef<HTMLDivElement>(null);
  useEffect(() => {
    // A jump targets exactly this message: scroll it into view once.
    if (focused) rowRef.current?.scrollIntoView({ block: 'center' });
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [focused]);
  return (
    <div
      ref={rowRef}
      className={cx(
        'flex flex-col gap-1 px-4 py-2.5 text-xs',
        focused && 'bg-accent/10 ring-1 ring-accent ring-inset',
      )}
    >
      <div className="flex items-center gap-2">
        <span className="shrink-0 font-mono text-[11px] text-ink-3">{item.messageRef}</span>
        <span className="shrink-0 text-ink-4">{roleLabel(item.role)}</span>
        {state && <span className={cx(BADGE, state.tone)}>{state.text}</span>}
        {item.summaryBefore && <span className={cx(BADGE, 'text-ink-2')}>{t("摘要")}</span>}
        {item.protection.length > 0 && (
          <span className={cx(BADGE, 'text-ink-2')} title={item.protection.join('；')}>{t("保护")}</span>
        )}
        <span className="min-w-0 flex-1 truncate text-ink-2">{item.preview || t('（空）')}</span>
        <span className="shrink-0 whitespace-nowrap text-[11px] text-ink-3">
          {item.rawTokens === item.projectedTokens
            ? tokenCount(item.rawTokens)
            : `${tokenCount(item.rawTokens)} → ${tokenCount(item.projectedTokens)}`}
        </span>
        <button
          type="button"
          className="shrink-0 text-ink-3 hover:text-ink"
          onClick={() => {
            // The detail request is always the message itself. When the
            // item carries exactly one result, its call id goes along as
            // a HINT: the server reads the message's own history rows
            // first and falls back to the paired call only when those
            // rows are genuinely empty AND the hint is the message's one
            // ToolResult with an existing pairing. Mixed content (Opaque
            // thinking, own text) is never discarded by a shape guess.
            const hint = item.results.length === 1 ? item.results[0]?.callId : undefined;
            openProjectionDetail(sessionId, epoch, {
              kind: 'message',
              messageId: item.messageId,
              ...(hint !== undefined ? { fallbackCallId: hint } : {}),
            });
          }}
        >
          {t("展开")}
        </button>
      </div>
      {(item.calls.length > 0 || item.results.length > 0) && (
        <div className="flex flex-col gap-0.5 pl-14">
          {item.calls.map(call => (
            <div key={call.callId} className="flex items-center gap-1.5 text-[11px] text-ink-3">
              <span className="font-mono">{`→ ${call.name}`}</span>
              {call.inputOmitted && <span className={cx(BADGE, 'text-ink-4')}>{t("输入已省略")}</span>}
              {call.result.kind === 'pending' ? (
                <span className="text-warning">{t("进行中")}</span>
              ) : (
                <button
                  type="button"
                  className={cx(call.result.kind === 'returned' && call.result.isError ? 'text-error' : 'text-ink-3 hover:text-ink')}
                  onClick={() => jumpProjectionToMessage(sessionId, epoch, call.result.kind === 'returned' ? call.result.messageId : item.messageId)}
                >
                  {t("结果{{v0}}", { v0: call.result.kind === 'returned' && call.result.isError ? t('（错误）') : '' })}
                </button>
              )}
              <button
                type="button"
                className="text-ink-3 hover:text-ink"
                onClick={() => {
                  jumpProjectionToMessage(sessionId, epoch, item.messageId);
                  openProjectionDetail(sessionId, epoch, { kind: 'call', callId: call.callId });
                }}
              >
                {t("调用")}
              </button>
            </div>
          ))}
          {item.results.map(result => (
            <div key={result.callId} className="flex items-center gap-1.5 text-[11px] text-ink-3">
              <span className="font-mono">{t("← 结果 {{v0}}", { v0: result.callId })}</span>
              {result.isError && <span className="text-error">{t("错误")}</span>}
              {result.callMessageId !== null && (
                <button
                  type="button"
                  className="text-ink-3 hover:text-ink"
                  onClick={() => {
                    jumpProjectionToMessage(sessionId, epoch, result.callMessageId!);
                    openProjectionDetail(sessionId, epoch, { kind: 'call', callId: result.callId });
                  }}
                >
                  {t("调用")}
                </button>
              )}
            </div>
          ))}
        </div>
      )}
    </div>
  );
}

/// The paged item list with its 上一页/下一页 and total counter.
function PageList({
  className,
  page,
  selection,
  projection,
  sessionId,
  epoch,
  loading,
}: {
  className?: string;
  page?: PageState;
  selection?: Selection;
  projection: ContextProjection;
  sessionId: string;
  epoch: string | null;
  loading: boolean;
}) {
  useT();
  const scope = selection?.scope;
  const piece =
    scope?.kind === 'piece'
      ? projection.pieces.find(candidate => candidate.startId === scope.startId && candidate.endId === scope.endId)
      : undefined;
  const block = scope?.kind === 'block' ? projection.blocks.find(candidate => candidate.blockId === scope.blockId) : undefined;
  const isBlock = scope?.kind === 'block';
  const total = scope?.kind === 'piece' ? (piece?.messages ?? 0) : (block?.messages ?? 0);
  const navigate = (cursor: { kind: 'start' } | { kind: 'after'; id: number } | { kind: 'before'; id: number }) =>
    scope && selectProjectionPage(sessionId, epoch, scope, cursor, piece?.blockId ?? selection?.pieceBlockId);
  return (
    <section aria-label={isBlock ? t('成员消息') : t('消息')} className={cx('flex min-w-0 flex-col rounded-md bg-tile', className)}>
      <div className="flex h-10 items-center gap-2 px-4 text-xs">
        <span className="font-medium text-ink-2" title={isBlock ? t("只含块成员，不含块之间的未压缩消息") : undefined}>
          {isBlock ? t('成员消息') : t('消息')}
        </span>
        <span aria-label={t("共 {{v0}} 条", { v0: total })} className="tabular-nums text-ink-4">{total}</span>
        {loading && <Spinner label={undefined} />}
        <span className="flex-1" />
        {page && (page.hasBefore || page.hasAfter) && (
          <>
            <button
              type="button"
              disabled={!page.hasBefore || loading}
              className="text-ink-3 hover:text-ink disabled:pointer-events-none disabled:text-ink-4"
              onClick={() => {
                const first = page.items[0];
                if (first) navigate({ kind: 'before', id: first.messageId });
                else navigate({ kind: 'start' });
              }}
            >
              {t("上一页")}
            </button>
            <button
              type="button"
              disabled={!page.hasAfter || loading}
              className="text-ink-3 hover:text-ink disabled:pointer-events-none disabled:text-ink-4"
              onClick={() => {
                const last = page.items[page.items.length - 1];
                if (last) navigate({ kind: 'after', id: last.messageId });
              }}
            >
              {t("下一页")}
            </button>
          </>
        )}
      </div>
      {page ? (
        page.items.length > 0 ? (
          <div className="flex flex-col divide-y divide-line">
            {page.items.map(item => (
              <ItemRow
                key={item.messageId}
                item={item}
                sessionId={sessionId}
                epoch={epoch}
                focused={selection?.focusMessageId === item.messageId}
              />
            ))}
          </div>
        ) : (
          <div className="px-4 pb-4 text-center text-xs text-ink-4">{t("没有消息")}</div>
        )
      ) : (
        <div className="flex justify-center px-4 pb-4">
          <Spinner label={t("读取片段")} />
        </div>
      )}
    </section>
  );
}

/// The detail card: block summary or the exact rows of a message/call.
function DetailArea({ className, sessionId, epoch }: { className?: string; sessionId: string; epoch: string | null }) {
  useT();
  const view = useContextView(state => state.views[sessionId]);
  const target = view?.detailTarget;
  const rootRef = useRef<HTMLElement>(null);
  const focusRowRef = useRef<HTMLDivElement>(null);
  const targetKey = target?.key;
  useEffect(() => {
    if (targetKey) rootRef.current?.scrollIntoView({ block: 'nearest' });
  }, [targetKey]);
  useEffect(() => {
    focusRowRef.current?.scrollIntoView({ block: 'center' });
  });
  if (!target) return null;
  const detail = view?.detail;
  const focusCallId = detail?.value?.result.kind === 'rows' ? detail.value.result.focusCallId : null;
  const summaryBlock =
    detail?.value?.result.kind === 'summary'
      ? { blockId: detail.value.result.blockId, topic: detail.value.result.topic }
      : null;
  return (
    <section ref={rootRef} aria-label={t("详情")} className={cx('flex min-w-0 flex-col rounded-md bg-raised shadow-raised', className)}>
      <div className="flex h-10 items-center gap-2 ps-4 pe-1.5">
        <span className="min-w-0 flex-1 text-xs font-medium text-ink-3">
          {target.key.startsWith('summary:') ? t('摘要') : target.key.startsWith('call:') ? t('调用详情') : t('消息详情')}
        </span>
        <IconButton label={t("关闭详情")} onClick={() => closeProjectionDetail(sessionId, epoch)}>
          <X size={14} />
        </IconButton>
      </div>
      {detail?.loading && (
        <div className="flex justify-center px-4 pb-4">
          <Spinner label={t("读取详情")} />
        </div>
      )}
      {detail?.error && !detail.loading && <ErrorText className="px-4 pb-3">{detail.error.message}</ErrorText>}
      {detail?.value && !detail.loading && (
        <>
          {detail.value.result.kind === 'summary' ? (
            <div className="px-4 pb-4">
              <div className="flex flex-wrap items-center gap-x-2 gap-y-1">
                <span
                  className="inline-flex h-5 items-center rounded-2xs px-1.5 text-[11px] font-medium tabular-nums text-bg"
                  style={{ background: 'var(--ds-map-history)' }}
                >
                  {summaryBlock?.blockId}
                </span>
                <span className="text-sm font-medium text-ink">{summaryBlock?.topic}</span>
                <span className="text-xs text-ink-4">{t("{{v0}} 条消息", { v0: detail.value.result.coveredMessages })}</span>
                <span className="inline-flex h-5 items-center rounded-full bg-tile-hover px-2 text-[11px] text-ink-3">
                  {detail.value.result.active ? t('生效中') : t('已替换')}
                </span>
              </div>
              <pre className="selectable mt-2 font-sans text-sm leading-chat whitespace-pre-wrap text-ink-2">
                {detail.value.result.summary}
              </pre>
            </div>
          ) : (
            <div className="flex flex-col gap-1 px-3 pb-3">
              {detail.value.result.rows.length === 0 && (
                <div className="py-2 text-center text-xs text-ink-4" title={t("隐藏或仅原始载荷")}>{t("没有可显示的内容")}</div>
              )}
              {detail.value.result.rows.map((row, index) => {
                const display = historyRow(`detail-${detail.value!.revision}-${index}`, row);
                const focused =
                  focusCallId !== null &&
                  ((display.kind === 'tool' && display.tool.callId === focusCallId) ||
                    (display.kind === 'delegation' && display.tool.callId === focusCallId));
                return (
                  <div
                    key={index}
                    {...(focused ? { ref: focusRowRef } : {})}
                    className={cx(focused && 'rounded-xs bg-accent/10 ring-1 ring-accent ring-inset')}
                  >
                    <Row row={display} sessionId={sessionId} />
                  </div>
                );
              })}
            </div>
          )}
        </>
      )}
    </section>
  );
}

/// The static overlay page. Transcript and Composer stay mounted (and
/// inert) underneath; closing restores focus to the entry button.
export function ContextPage({
  projectKey,
  sessionId,
  onClose,
}: {
  projectKey: string;
  sessionId: string;
  onClose: () => void;
}) {
  useT();
  const timeline = useSessions(state => state.timelines[sessionId]);
  const view = useContextView(state => state.views[sessionId]);
  const rootRef = useRef<HTMLDivElement>(null);
  const closeRef = useRef<HTMLButtonElement>(null);
  const epoch = timeline?.epoch ?? null;
  void projectKey;

  useEffect(() => {
    // Only while open: the first load, and every invalidation converges
    // through the store's merge loop. Unmount releases the view state —
    // every in-flight answer of this session dies with it.
    void loadContextProjection(sessionId, epoch);
    return () => releaseContextView(sessionId);
  }, [sessionId, epoch]);

  useEffect(() => {
    closeRef.current?.focus();
  }, []);

  useEffect(() => {
    const onKey = (event: KeyboardEvent) => {
      if (event.key !== 'Escape') return;
      // Only when the focus is inside the overlay: the inspector stays
      // interactive while the page is open, and its own Escape handling
      // (menus, dialogs) is not ours to consume.
      if (!rootRef.current?.contains(event.target as Node)) return;
      // Esc unwinds one layer at a time: the detail first, then the page.
      event.stopPropagation();
      if (useContextView.getState().views[sessionId]?.detailTarget) {
        closeProjectionDetail(sessionId, epoch);
      } else {
        // Focus returns to the composer entry by SessionView's effect,
        // after the inert subtree is interactive again.
        onClose();
      }
    };
    window.addEventListener('keydown', onKey, { capture: true });
    return () => window.removeEventListener('keydown', onKey, { capture: true });
  }, [sessionId, epoch, onClose]);

  const attached = timeline?.attached === true;
  const projection = view?.shown?.overview;
  const page = view?.shown?.page;
  const updating = !!view?.pending || view?.overview.loading;
  const overviewError = view?.overview.error;

  const selectPiece = (index: number) => {
    const piece = projection?.pieces[index];
    if (!piece) return;
    if (piece.blockId) {
      // 选中块：块范围只含块成员（间隙从不混入），并同时打开它的摘要 —
      // the block IS the entity; its members and its summary arrive together.
      selectProjectionPage(sessionId, epoch, { kind: 'block', blockId: piece.blockId }, { kind: 'start' }, piece.blockId);
      openProjectionDetail(sessionId, epoch, { kind: 'summary', blockId: piece.blockId });
    } else {
      selectProjectionPage(sessionId, epoch, { kind: 'piece', startId: piece.startId, endId: piece.endId }, { kind: 'start' }, null);
    }
  };

  const selectedScope: PieceSelection | undefined = view?.selection
    ? { scope: view.selection.scope, pieceBlockId: view.selection.pieceBlockId ?? null }
    : undefined;

  const scopeNote =
    t('两条轨只含对话历史；完整请求还包括系统规则、工具定义、记忆和运行时封装，占用见顶栏。宽度按 token 估算作非线性映射，与请求 token 口径不同。') +
    (projection ? t("估算：{{v0}}", { v0: projection.method }) : '');

  const selection = view?.selection;
  const detailTarget = view?.detailTarget;

  return (
    <div
      ref={rootRef}
      role="dialog"
      aria-label={t("上下文投影")}
      className="@container absolute inset-0 z-20 flex flex-col bg-bg"
    >
      <header className="flex h-12 shrink-0 items-center gap-2 px-4 @min-[720px]:px-6">
        <span className="text-base font-semibold text-ink">{t("上下文")}</span>
        <span
          role="img"
          aria-label={scopeNote}
          title={scopeNote}
          className="inline-flex size-5 items-center justify-center text-ink-4 hover:text-ink-3"
        >
          <Info size={13} />
        </span>
        {updating && (
          <span className="inline-flex items-center gap-1 text-xs text-ink-4">
            <LoaderCircle size={12} className="animate-spin" />
            {t("更新中")}
          </span>
        )}
        <span className="flex-1" />
        <button
          type="button"
          className="inline-flex h-7 shrink-0 items-center rounded-xs px-2.5 text-xs text-ink-3 hover:bg-tile-hover hover:text-ink"
          onClick={() => {
            usePrefs.setState({ inspectorOpen: true });
            setInspector(sessionId, { tab: 'context' });
          }}
        >
          {t("查看上下文构成")}
        </button>
        <IconButton
          label={t("刷新上下文页")}
          onClick={() => {
            invalidateContextView(sessionId, epoch);
            void loadContextProjection(sessionId, epoch);
          }}
        >
          <RotateCw size={13} />
        </IconButton>
        <IconButton ref={closeRef} label={t("关闭上下文页")} onClick={onClose}>
          <X size={15} />
        </IconButton>
      </header>

      <div className="scroll min-h-0 flex-1 px-4 pb-10 @min-[720px]:px-6">
        <div className="mx-auto flex w-full max-w-[1120px] flex-col">
          {!attached && (
            <ErrorText>{t("此会话当前未连接，回到会话连接后再试。")}</ErrorText>
          )}
          {attached && overviewError?.kind === 'unsupported' && (
            <div className="flex flex-col items-center gap-2 py-16 text-center">
              <span className="text-sm font-medium text-ink">{t("需要更新的内核")}</span>
              <span className="max-w-md text-xs text-ink-3">
                {t("当前内核较旧，不支持上下文投影。升级后重试。")}
              </span>
              <ErrorText>{overviewError.message}</ErrorText>
            </div>
          )}
          {attached && overviewError?.kind === 'notHosted' && (
            <ErrorText>{t("此会话未由此内核托管：{{v0}}", { v0: overviewError.message })}</ErrorText>
          )}
          {attached && overviewError?.kind === 'error' && <ErrorText>{overviewError.message}</ErrorText>}
          {attached && !overviewError && !projection && (
            <div className="flex justify-center py-16">
              <Spinner label={t("读取上下文投影")} />
            </div>
          )}
          {attached && projection && (
            <>
              <dl className="flex flex-wrap items-end gap-x-10 gap-y-3 pt-2">
                <Stat label={t("投影历史")} value={tokenCount(projection.projectedTokens)} primary title={t("下一次请求携带的对话历史（本地估算）")} />
                <Stat label={t("原始历史")} value={tokenCount(projection.rawTokens)} title={t("规范存储的全部持久化消息（本地估算）")} />
                <Stat label={t("消息")} value={String(projection.rawMessages)} title={t("投影后 {{v0}} 条记录", { v0: projection.projectedRecords })} />
                <Stat label={t("压缩块")} value={String(projection.blocks.length)} />
                <div className="ms-auto flex items-center gap-2 self-center">
                  {projection.pendingCalls > 0 && (
                    <span
                      className="inline-flex h-6 items-center gap-1.5 rounded-full bg-warning/12 px-2.5 text-xs text-warning"
                      title={
                        t("工具结果返回前，下一轮请求暂时无法预测") +
                        (timeline?.context?.budget ? t("；顶栏占用是上次可预测时的值") : "")
                      }
                    >
                      <i className="size-1.5 rounded-full bg-warning" />
                      {t("等待 {{v0}} 个工具结果", { v0: projection.pendingCalls })}
                    </span>
                  )}
                  {projection.lastSentViewRevision !== null && projection.lastSentViewRevision !== projection.viewRevision && (
                    <span
                      className="inline-flex h-6 items-center rounded-full bg-tile-hover px-2.5 text-xs text-ink-3"
                      title={t("上次发送后又提交过压缩，下一次请求才会使用当前结构")}
                    >
                      {t("有未发送压缩")}
                    </span>
                  )}
                  {projection.pendingCalls === 0 &&
                    timeline?.context?.budget &&
                    timeline.context.budget.estimate != null &&
                    timeline.context.budget.capacity != null &&
                    timeline.context.budget.capacity > 0 && (
                      <span
                        className="inline-flex h-6 items-center rounded-full bg-tile-hover px-2.5 text-xs text-ink-3"
                        title={predictionLabel(timeline.context.predictionStatus)}
                      >
                        {t("请求 {{v0}} / {{v1}}", { v0: tokenCount(timeline.context.budget.estimate), v1: tokenCount(timeline.context.budget.capacity) })}
                      </span>
                    )}
                </div>
              </dl>
              <Tracks projection={projection} selected={selectedScope} onSelectPiece={selectPiece} />
              <div className="@container mt-8">
                {!selection && !detailTarget ? (
                  <p className="py-12 text-center text-sm text-ink-4">{t("选择一个片段查看消息")}</p>
                ) : (
                  <div className="grid items-start gap-x-6 gap-y-4 @min-[840px]:grid-cols-[minmax(0,1fr)_minmax(320px,400px)]">
                    {selection && (
                      <ScopeHeader
                        className="@min-[840px]:col-start-1 @min-[840px]:row-start-1"
                        projection={projection}
                        selection={selection}
                        detailTarget={detailTarget}
                        sessionId={sessionId}
                        epoch={epoch}
                        onSelectPiece={selectPiece}
                      />
                    )}
                    {detailTarget ? (
                      <DetailArea
                        className="@min-[840px]:col-start-2 @min-[840px]:row-span-2 @min-[840px]:row-start-1 @min-[840px]:sticky @min-[840px]:top-4 @min-[840px]:max-h-[calc(100vh-8rem)] @min-[840px]:overflow-y-auto"
                        sessionId={sessionId}
                        epoch={epoch}
                      />
                    ) : (
                      <div className="hidden h-40 items-center justify-center rounded-md bg-tile text-sm text-ink-4 @min-[840px]:col-start-2 @min-[840px]:row-start-1 @min-[840px]:flex">
                        {t("展开一条消息查看内容")}
                      </div>
                    )}
                    {selection && (
                      <PageList
                        className="@min-[840px]:col-start-1 @min-[840px]:row-start-2"
                        page={page}
                        selection={selection}
                        projection={projection}
                        sessionId={sessionId}
                        epoch={epoch}
                        loading={view?.page.loading ?? false}
                      />
                    )}
                  </div>
                )}
              </div>
            </>
          )}
        </div>
      </div>
    </div>
  );
}

// SSR render of the REAL ContextPage: what the user sees for a seeded
// projection state — the stats row with its pills, the (i) scope note
// carried in a title (never as page copy), the canvas legend/toolbar
// text, the paged message list with 展开 and the jump links, and the
// detail card. Effects never run in SSR (no fetches, no ResizeObserver),
// so this exercises exactly the static markup path.
// Run: node scripts/test-delegation.mjs tests/context_page.test.tsx
import test from 'node:test';
import assert from 'node:assert/strict';
import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';
import type { ContextProjection } from '../src/protocol/generated/ContextProjection';
import type { ProjectionPiece } from '../src/protocol/generated/ProjectionPiece';
import type { ProjectionItem } from '../src/protocol/generated/ProjectionItem';
import type { ItemsScope } from '../src/protocol/generated/ItemsScope';

(globalThis as unknown as { window: unknown }).window = {
  __TAURI_INTERNALS__: {
    invoke: () => Promise.reject({ code: -32603, message: 'no ipc in ssr tests' }),
    transformCallback: () => 0,
    unregisterCallback: () => {},
  },
};

const { seedStore } = await import('./ssr_seed.ts');
const { ContextPage } = await import('../src/ui/context/ContextPage.tsx');
const { useContextView } = await import('../src/store/context-view.ts');
const { useSessions } = await import('../src/store/sessions.ts');

const SID = 'sess-projection';

function piece(
  startId: number,
  endId: number,
  blockId: string | null,
  rawTokens: number,
  projectedTokens: number,
  over: Partial<ProjectionPiece> = {},
): ProjectionPiece {
  return {
    startId,
    endId,
    startRef: `m${String(startId).padStart(5, '0')}`,
    endRef: `m${String(endId).padStart(5, '0')}`,
    messages: endId - startId + 1,
    blockId,
    hasSummary: blockId === 'b00001' && startId === 2,
    rawTokens,
    projectedTokens,
    rawClasses: [
      { key: 'conversation', bytes: 300 },
      { key: 'results', bytes: 100 },
    ],
    projectedClasses: [{ key: 'history', bytes: 200 }],
    protected: [],
    pendingCalls: 0,
    ...over,
  };
}

function item(messageId: number, over: Partial<ProjectionItem> = {}): ProjectionItem {
  return {
    messageId,
    messageRef: `m${String(messageId).padStart(5, '0')}`,
    role: 'user',
    origin: 'user_input',
    blockId: null,
    summaryBefore: false,
    state: { kind: 'visible' },
    rawTokens: 42,
    projectedTokens: 42,
    rawClasses: [],
    projectedClasses: [],
    calls: [],
    results: [],
    protection: [],
    preview: `消息 ${messageId} 的正文`,
    ...over,
  };
}

function fixture(): ContextProjection {
  return {
    revision: 'r-1',
    viewRevision: 1,
    lastSentViewRevision: null,
    rawMessages: 6,
    projectedRecords: 5,
    rawTokens: 1200,
    projectedTokens: 480,
    pendingCalls: 1,
    method: 'utf8_json_bytes_div3_fixed_budget_v2',
    classes: [
      { key: 'conversation', label: '对话' },
      { key: 'history', label: '历史与摘要' },
      { key: 'results', label: '工具结果' },
    ],
    pieces: [
      piece(1, 1, null, 200, 200),
      piece(2, 4, 'b00001', 700, 180),
      piece(5, 6, null, 300, 100, { pendingCalls: 1 }),
    ],
    blocks: [
      {
        blockId: 'b00001',
        topic: '导出功能分析',
        messages: 3,
        pieces: [1],
        rawTokens: 700,
        summaryTokens: 180,
        keptMessages: 0,
        keptTokens: 0,
        // 单步协议的 true：原文已归档，仍可读取 — nothing is kept verbatim.
        archivesUserOriginals: true,
        commit: {
          callId: 'cc1',
          callMessageId: 5,
          resultMessageId: 6,
          batch: [
            { blockId: 'b00001', topic: '导出功能分析', active: true },
            { blockId: 'b00002', topic: '旧的整理', active: false },
          ],
          directReplaced: [{ blockId: 'b00002', topic: '旧的整理', active: false }],
        },
      },
      {
        // A block with NO receipt evidence — legacy-era, or its commit
        // result was never written; nothing distinguishes the cases and
        // nothing should pretend to.
        blockId: 'b00009',
        topic: '无回执的块',
        messages: 2,
        pieces: [],
        rawTokens: 120,
        summaryTokens: 40,
        keptMessages: 1,
        keptTokens: 55,
        archivesUserOriginals: false,
        commit: null,
      },
    ],
    pendingCalls: 1,
  } as ContextProjection;
}

type SeedOptions = {
  /// The selection of the view; defaults to the piece 2..4 of b00001.
  selection?: ItemsScope;
  /// Open the summary detail of b00001.
  detail?: boolean;
  /// Override the projection fixture.
  fixture?: ContextProjection;
  /// Page pagination flags.
  hasBefore?: boolean;
  hasAfter?: boolean;
};

function seed(options: SeedOptions = {}) {
  const projection = options.fixture ?? fixture();
  const scope: ItemsScope = options.selection ?? { kind: 'piece', startId: 2, endId: 4 };
  const pieceBlockId =
    scope.kind === 'block' ? scope.blockId : (projection.pieces.find(p => p.startId === scope.startId && p.endId === scope.endId)?.blockId ?? null);
  seedStore(useSessions, {
    timelines: {
      [SID]: { attached: true, epoch: 'e-1', context: undefined },
    },
  } as never);
  seedStore(useContextView, {
    views: {
      [SID]: {
        epoch: 'e-1',
        overview: { loading: false, dirty: false, ticket: 1 },
        shown: {
          overview: projection,
          page: {
            revision: 'r-1',
            scopeKey: JSON.stringify(scope),
            cursorKey: '{"kind":"start"}',
            items: [
              item(2, { summaryBefore: true, state: { kind: 'hidden' }, rawTokens: 300, projectedTokens: 0 }),
              item(3, {
                state: { kind: 'kept' },
                protection: ['最新用户消息'],
                calls: [
                  {
                    callId: 'cc1',
                    name: 'compress_context',
                    inputOmitted: true,
                    result: { kind: 'returned', messageId: 6, isError: true },
                  },
                ],
              }),
              item(4, { results: [{ callId: 'cc9', callMessageId: null, isError: true }] }),
            ],
            hasBefore: options.hasBefore ?? false,
            hasAfter: options.hasAfter ?? false,
          },
        },
        selection: { scope, cursor: { kind: 'start' }, pieceBlockId },
        page: { loading: false, ticket: 2 },
        detailTarget: options.detail
          ? { key: 'summary:b00001', request: { kind: 'summary', blockId: 'b00001' } }
          : undefined,
        detail: options.detail
          ? {
              loading: false,
              ticket: 3,
              value: {
                revision: 'r-1',
                key: 'summary:b00001',
                result: {
                  kind: 'summary',
                  revision: 'r-1',
                  blockId: 'b00001',
                  topic: '导出功能分析',
                  summary: '决定了导出走 CSV，格式细节见引用。',
                  coveredMessages: 3,
                  active: true,
                },
              },
            }
          : { loading: false, ticket: 3 },
      },
    },
  } as never);
}

function render() {
  return renderToStaticMarkup(
    createElement(ContextPage, { projectKey: 'p', sessionId: SID, onClose: () => {} }),
  );
}

test('the overview page shows the stats row, scope note and piece facts without disclaimer copy', () => {
  seed();
  const html = render();
  assert.match(html, /上下文/);
  // The scope note lives in the (i) title, never as a visible text node.
  assert.match(html, /title="两条轨只含对话历史[^"]*完整请求还包括系统规则、工具定义、记忆和运行时封装/);
  assert.doesNotMatch(html, />[^<]*两条轨只含对话历史/);
  assert.doesNotMatch(html, /模型实际收到/);
  assert.match(html, /查看上下文构成/);
  assert.match(html, /<dt[^>]*>投影历史<\/dt><dd[^>]*>480<\/dd>/);
  assert.match(html, /<dt[^>]*>原始历史<\/dt><dd[^>]*>1,200<\/dd>/);
  assert.match(html, /<dt[^>]*>压缩块<\/dt><dd[^>]*>2<\/dd>/);
  assert.match(html, /对话/);
  assert.match(html, /历史与摘要/);
  assert.match(html, /工具结果/);
  assert.match(html, /b00001「导出功能分析」/);
  assert.match(html, />等待 1 个工具结果</);
  assert.match(html, /title="工具结果返回前，下一轮请求暂时无法预测"/);
  // The width-mapping note rides the same (i) title, never a text node.
  assert.match(html, /title="[^"]*非线性映射/);
  assert.doesNotMatch(html, />[^<]*非线性映射/);
  assert.match(html, /1 个调用进行中/);
  // No fabricated width claims anywhere.
  assert.doesNotMatch(html, /按真实/);
  assert.doesNotMatch(html, /完全不示意/);
});

test('the block scope header shows commit evidence: batch siblings and direct replacements', () => {
  seed({ selection: { kind: 'block', blockId: 'b00001' } });
  const html = render();
  assert.match(html, /title="提交调用 cc1"/);
  assert.match(html, /<dt[^>]*>同批<\/dt>/);
  assert.match(html, />b00002</);
  assert.match(html, /已替换/);
  assert.match(html, /<dt[^>]*>替换<\/dt>/);
  assert.match(html, /title="b00002「旧的整理」"/);
  assert.match(html, />旧的整理</);
});

test('archivesUserOriginals directions render honestly: true archives, false keeps verbatim', () => {
  seed({ selection: { kind: 'block', blockId: 'b00001' } });
  const html = render();
  // b00001 is a modern single-step block: originals archived.
  assert.match(html, />已归档</);
  // The inverted legacy claim must never appear for it.
  assert.doesNotMatch(html, /历史协议：用户原文未归档/);
  // b00009 is legacy-style: one user original kept verbatim.
  seed({ selection: { kind: 'block', blockId: 'b00009' } });
  assert.match(render(), /保留 1 条原话/);
});

test('a receipt-backed block and a receipt-less block coexist correctly', () => {
  seed({ selection: { kind: 'block', blockId: 'b00009' } });
  const html = render();
  // b00009: honest unknown — never a guessed committer and never
  // mislabeled as pending or failed.
  assert.match(html, /无回执的块/);
  assert.match(html, /<dt[^>]*>来源<\/dt><dd[^>]*>未知<\/dd>/);
  assert.doesNotMatch(html, /压缩提交进行中/);
  // The unknown block is never called a failure.
  assert.doesNotMatch(html, /失败/);
  // b00001 carries the full commit evidence instead.
  seed({ selection: { kind: 'block', blockId: 'b00001' } });
  assert.match(render(), /title="提交调用 cc1"/);
});

test('the paged list renders states, pairing and jump affordances', () => {
  seed();
  const html = render();
  assert.match(html, /aria-label="共 3 条"/);
  assert.match(html, /隐藏/);
  assert.match(html, /保留/);
  assert.match(html, /保护/);
  assert.match(html, /输入已省略/);
  assert.match(html, /结果（错误）/);
  // 展开 on every row.
  assert.equal((html.match(/展开/g) ?? []).length >= 3, true);
  // Single-page seed: no pager at all.
  assert.doesNotMatch(html, /上一页/);
  assert.doesNotMatch(html, /下一页/);
  // A multi-page seed shows the pager.
  seed({ hasAfter: true });
  const paged = render();
  assert.match(paged, /上一页/);
  assert.match(paged, /下一页/);
});

test('the summary expansion renders the real summary text', () => {
  seed({ detail: true });
  const html = render();
  assert.match(html, /<section[^>]*aria-label="详情"[\s\S]*?>摘要</);
  assert.match(html, /决定了导出走 CSV，格式细节见引用。/);
  assert.match(html, /3 条消息/);
  assert.match(html, />生效中</);
});

test('no disclaimer small-print renders as visible text', () => {
  seed();
  const html = render();
  for (const s of [
    '两条轨只含对话历史',
    '估算方法',
    'utf8_json_bytes',
    '非线性映射',
    '横向滚动',
    '还没有发送过请求',
    '上次发送的请求使用',
    '间隙不计',
    '仍可读取',
  ]) {
    assert.doesNotMatch(html, new RegExp('>[^<]*' + s), `${s} must never be a text node`);
  }
});

test('the unsent-compression pill appears exactly when the sent revision lags', () => {
  const withLag = fixture();
  withLag.lastSentViewRevision = 0;
  seed({ fixture: withLag });
  assert.match(render(), />有未发送压缩</);
  const current = fixture();
  current.lastSentViewRevision = 1;
  seed({ fixture: current });
  assert.doesNotMatch(render(), /有未发送压缩/);
  seed();
  assert.doesNotMatch(render(), /有未发送压缩/);
});

test('a not-hosted session shows the honest state instead of empty tracks', () => {
  seed();
  seedStore(useSessions, { timelines: { [SID]: { attached: false, epoch: null } } } as never);
  const html = render();
  assert.match(html, /此会话当前未连接/);
});

test('an unsupported kernel shows the upgrade state, never a translation', () => {
  seed();
  seedStore(useContextView, {
    views: {
      [SID]: {
        ...useContextView.getState().views[SID]!,
        overview: { loading: false, dirty: false, ticket: 1, error: { kind: 'unsupported', message: 'method not found' } },
        shown: undefined,
      },
    },
  } as never);
  const html = render();
  assert.match(html, /需要更新的内核/);
  assert.match(html, /method not found/);
});

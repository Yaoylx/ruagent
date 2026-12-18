/**
 * The browser-harness fixture world (transport stub — the one allowed
 * fake). It serves the wire shapes EXACTLY as the generated types and
 * the backend tests document them: camelCase, explicit nulls, tagged
 * unions. Every revision-dependent answer goes through `revision` so
 * `bumpRevision()` simulating a commit/undo stays consistent.
 *
 * The message-detail logic mirrors the server's real rules over a
 * canonical-block model of the fixture history — never shape-guessed:
 * a paired ToolResult contributes NO row of its own (it displays inside
 * its call's row), every other block keeps its own row, and the
 * lone-result fallback answers the paired call's rows ONLY when the
 * message's own rows are genuinely empty AND the hint is exactly the
 * message's one result reference with an existing pairing.
 */

type Json = Record<string, unknown>;

export const SESSION_A = 'sess-a';
export const SESSION_B = 'sess-b';
export const PROJECT_KEY = 'fixture-project';

const REV_1 = 'fixture-revision-0000000000000000000000000000000000000000000001';
const REV_2 = 'fixture-revision-0000000000000000000000000000000000000000000002';

function cls(key: string, bytes: number) {
  return { key, bytes };
}

function piece(
  startId: number,
  endId: number,
  startRef: string,
  endRef: string,
  blockId: string | null,
  hasSummary: boolean,
  raw: Array<[string, number]>,
  proj: Array<[string, number]>,
  extras: { protected?: Json[]; pendingCalls?: number } = {},
): Json {
  return {
    startId,
    endId,
    startRef,
    endRef,
    messages: endId - startId + 1,
    blockId,
    hasSummary,
    rawTokens: Math.ceil(raw.reduce((sum, [, bytes]) => sum + bytes, 0) / 3),
    projectedTokens: Math.ceil(proj.reduce((sum, [, bytes]) => sum + bytes, 0) / 3),
    rawClasses: raw.map(([key, bytes]) => cls(key, bytes)),
    projectedClasses: proj.map(([key, bytes]) => cls(key, bytes)),
    protected: extras.protected ?? [],
    pendingCalls: extras.pendingCalls ?? 0,
  };
}

/** A projection with many small pieces: its honest content width
 * exceeds narrow viewports, so the horizontal-scroll affordance is
 * genuinely exercised instead of vacuously absent. */
export function wideOverview(revision: string): Json {
  const base = overview(revision);
  const pieces: Json[] = [];
  for (let i = 0; i < 28; i++) {
    const startId = 100 + i * 2;
    pieces.push(
      piece(
        startId,
        startId + 1,
        `W${i + 1}`,
        `w${i + 1}`,
        null,
        false,
        [['conversation', 500]],
        [['conversation', 500]],
      ),
    );
  }
  return {
    ...base,
    rawMessages: 80,
    pieces: [...(base.pieces as Json[]), ...pieces],
  };
}

export function overview(revision: string): Json {
  const rev2 = revision === REV_2;
  return {
    revision,
    viewRevision: 3,
    lastSentViewRevision: 2,
    rawMessages: 26,
    projectedRecords: 22,
    rawTokens: 4200,
    projectedTokens: rev2 ? 1750 : 2100,
    pendingCalls: rev2 ? 0 : 1,
    method: 'utf8_json_bytes_div3_fixed_budget_v2',
    classes: [
      { key: 'conversation', label: '对话' },
      { key: 'history', label: '历史与摘要' },
      { key: 'results', label: '工具结果' },
    ],
    pieces: [
      piece(1, 4, 'U1', 'A1', 'block-001', true, [['conversation', 2100], ['results', 900]], [['history', 700]]),
      piece(5, 8, 'U2', 'A2', 'block-001', false, [['conversation', 1500]], [['conversation', 1500]]),
      piece(9, 13, 'U3', 'A4', null, false, [['conversation', 1200], ['results', 200]], [['conversation', 1200], ['results', 200]], { pendingCalls: rev2 ? 0 : 1 }),
      piece(14, 17, 'U5', 'A5', 'block-002', true, [['conversation', 1300]], [['history', 600]]),
      piece(18, 21, 'U6', 'A6', 'block-002', false, [['conversation', 1300]], [['conversation', 1300]], {
        protected: [{ messageId: 18, messageRef: 'U6', reasons: ['最新用户消息'] }],
      }),
      piece(22, 25, 'U7', 'A7', null, false, [['conversation', 1600]], [['conversation', 1600]]),
    ],
    blocks: [
      {
        blockId: 'block-001',
        topic: 'fixture topic one',
        messages: 8,
        pieces: [0, 1],
        rawTokens: 2000,
        summaryTokens: 233,
        keptMessages: 0,
        keptTokens: 0,
        archivesUserOriginals: true,
        commit: {
          callId: 'cc-001',
          callMessageId: 10,
          resultMessageId: 12,
          batch: [
            { blockId: 'block-001', topic: 'fixture topic one', active: true },
            { blockId: 'block-000', topic: '更早的整理', active: false },
          ],
          directReplaced: [{ blockId: 'block-000', topic: '更早的整理', active: false }],
        },
      },
      {
        blockId: 'block-002',
        topic: 'fixture legacy topic',
        messages: 8,
        pieces: [3, 4],
        rawTokens: 1800,
        summaryTokens: 200,
        keptMessages: 2,
        keptTokens: 100,
        archivesUserOriginals: false,
        commit: null,
      },
    ],
  };
}

// ---------- the canonical-block model of the fixture history ----------
// The pieces the browser tests exercise are modeled as real blocks; the
// detail answers derive from them exactly the way the server derives
// rows from persisted messages. Message 10 carries a batch of calls
// (call-101 and call-102 answered, call-103 pending); 12 is the MIXED
// result message (its own thinking must survive); 13 the PURE result.

type FixtureBlock =
  | { type: 'text'; text: string }
  | { type: 'toolUse'; callId: string; name: string; input: Json }
  | { type: 'toolResult'; callId: string; content: unknown }
  | { type: 'opaqueThinking'; text: string };

type FixtureMessage = {
  role: 'user' | 'assistant' | 'tool';
  blocks: FixtureBlock[];
};

const MESSAGES: Record<number, FixtureMessage> = {
  9: { role: 'user', blocks: [{ type: 'text', text: '请帮我检查 fixture 的实现' }] },
  10: {
    role: 'assistant',
    blocks: [
      { type: 'text', text: '我先读取这个文件' },
      { type: 'toolUse', callId: 'call-101', name: 'read_text_file', input: { path: '/tmp/fixture.ts' } },
      { type: 'toolUse', callId: 'call-102', name: 'list_files', input: { path: '/tmp' } },
      { type: 'toolUse', callId: 'call-103', name: 'read_text_file', input: { path: '/tmp/pending.ts' } },
    ],
  },
  11: { role: 'assistant', blocks: [{ type: 'text', text: '读完一个文件了' }] },
  12: {
    role: 'tool',
    blocks: [
      { type: 'toolResult', callId: 'call-101', content: 'file body here' },
      { type: 'opaqueThinking', text: '结果比预期短，我需要再核对一遍路径' },
    ],
  },
  13: { role: 'tool', blocks: [{ type: 'toolResult', callId: 'call-102', content: 'a.ts b.ts c.ts' }] },
};

/// Every call id's owning message, and every result's — the fixture's
// equivalent of the server's tool_pair_index.
function pairing(): { calls: Map<string, number>; results: Map<string, number> } {
  const calls = new Map<string, number>();
  const results = new Map<string, number>();
  for (const [id, message] of Object.entries(MESSAGES)) {
    for (const block of message.blocks) {
      if (block.type === 'toolUse') calls.set(block.callId, Number(id));
      if (block.type === 'toolResult') results.set(block.callId, Number(id));
    }
  }
  return { calls, results };
}

function resultPreview(content: unknown): string {
  const text = typeof content === 'string' ? content : JSON.stringify(content);
  return text.length > 200 ? `${text.slice(0, 200)}…` : text;
}

/// The rows of exactly one message, mirroring host::history's real
/// projection rules: a paired ToolResult contributes NO row (it shows
/// inside its call), every other block keeps its own row.
function rowsFor(messageId: number): Json[] {
  const message = MESSAGES[messageId];
  if (!message) return [{ kind: 'user', messageId, text: `消息 ${messageId} 的正文` }];
  const { results } = pairing();
  const rows: Json[] = [];
  for (const block of message.blocks) {
    switch (block.type) {
      case 'text':
        rows.push({
          kind: message.role === 'user' ? 'user' : 'assistantText',
          messageId,
          text: block.text,
        });
        break;
      case 'toolUse': {
        const resultMessage = results.get(block.callId);
        const row: Json = {
          kind: 'toolCall',
          messageId,
          callId: block.callId,
          name: block.name,
          input: block.input,
        };
        if (resultMessage !== undefined) {
          const resultBlocks = MESSAGES[resultMessage]!.blocks.filter(
            candidate => candidate.type === 'toolResult' && candidate.callId === block.callId,
          );
          if (resultBlocks.length > 0) {
            row.result = {
              messageId: resultMessage,
              preview: resultPreview((resultBlocks[0] as { content: unknown }).content),
              truncated: false,
              isError: false,
            };
          }
        }
        rows.push(row);
        break;
      }
      case 'toolResult':
        // Shown with its call; only an unpaired result keeps a row.
        if (!pairing().calls.has(block.callId)) {
          rows.push({
            kind: 'other',
            messageId,
            label: `tool result without call ${block.callId}`,
            content: block.content,
          });
        }
        break;
      case 'opaqueThinking':
        rows.push({ kind: 'thinking', messageId, text: block.text });
        break;
    }
  }
  return rows;
}

function returned(messageId: number, isError = false) {
  return { kind: 'returned', messageId, isError };
}

function item(
  messageId: number,
  messageRef: string,
  role: string,
  origin: string,
  blockId: string | null,
  summaryBefore: boolean,
  state: string,
  preview: string,
  extras: Partial<{ calls: Json[]; results: Json[]; protection: string[] }> = {},
): Json {
  return {
    messageId,
    messageRef,
    role,
    origin,
    blockId,
    summaryBefore,
    state: { kind: state },
    rawTokens: 40,
    projectedTokens: state === 'hidden' ? 0 : 40,
    rawClasses: [cls('conversation', 120)],
    projectedClasses: state === 'hidden' ? [] : [cls('conversation', 120)],
    calls: extras.calls ?? [],
    results: extras.results ?? [],
    protection: extras.protection ?? [],
    preview,
  };
}

/** Page items of the uncompressed piece 9..13 — the piece the browser
 * test selects. Exactly one result per result message, so the UI passes
 * the lone-result hint for both 12 (mixed) and 13 (pure); the server's
 * row check is what tells them apart. */
const PIECE_ITEMS: Record<number, Json> = {
  9: item(9, 'U3', 'user', 'user_input', null, false, 'visible', '请帮我检查 fixture 的实现'),
  10: item(10, 'A3', 'assistant', 'model_output', null, false, 'visible', '我先读取这个文件', {
    calls: [
      { callId: 'call-101', name: 'read_text_file', inputOmitted: false, result: returned(12) },
      { callId: 'call-102', name: 'list_files', inputOmitted: false, result: returned(13) },
      { callId: 'call-103', name: 'read_text_file', inputOmitted: false, result: { kind: 'pending' } },
    ],
  }),
  11: item(11, 'A3b', 'assistant', 'model_output', null, false, 'visible', '读完一个文件了'),
  12: item(12, 'R1', 'tool', 'tool_output', null, false, 'visible', '结果 file body here · [thinking]', {
    results: [{ callId: 'call-101', callMessageId: 10, isError: false }],
  }),
  13: item(13, 'R2', 'tool', 'tool_output', null, false, 'visible', '结果 a.ts b.ts c.ts', {
    results: [{ callId: 'call-102', callMessageId: 10, isError: false }],
  }),
};

/** Members of block-001 (pieces 1..4 and 5..8), hidden/kept mix. */
const BLOCK_ITEMS: Record<number, Json> = {
  1: item(1, 'U1', 'user', 'user_input', 'block-001', true, 'hidden', '第一段对话的开始'),
  2: item(2, 'A1', 'assistant', 'model_output', 'block-001', false, 'hidden', '好的，我来处理'),
  3: item(3, 'U1', 'user', 'user_input', 'block-001', false, 'hidden', '补充一些细节'),
  4: item(4, 'A1', 'assistant', 'model_output', 'block-001', false, 'hidden', '完成了第一部分'),
  5: item(5, 'U2', 'user', 'user_input', 'block-001', false, 'hidden', '继续第二个问题'),
  6: item(6, 'A2', 'assistant', 'model_output', 'block-001', false, 'kept', '这里是保留的原话'),
  7: item(7, 'U2', 'user', 'user_input', 'block-001', false, 'kept', '这条也保留了'),
  8: item(8, 'A2', 'assistant', 'model_output', 'block-001', false, 'hidden', '第二段完成'),
};

/** The mutable fixture world. `bumpRevision()` moves every answer to
 * the next revision — the simulation of a commit/undo changing the
 * content underneath an open page. */
export class FixtureServer {
  revision = REV_1;
  /** When true, session A's overview is the wide many-piece variant. */
  wide = false;
  /** The last `message`-kind items request, exactly as received — the
   * tests assert the hint the UI did (not) send. */
  lastMessageRequest: { messageId: number; fallbackCallId?: string } | null = null;

  bumpRevision() {
    this.revision = REV_2;
  }

  overview(): Json {
    return this.wide ? wideOverview(this.revision) : overview(this.revision);
  }

  items(params: Json): Json {
    const expected = params.expectedRevision as string;
    if (expected !== this.revision) return { kind: 'stale', revision: this.revision };
    const request = params.request as Json;
    if (request.kind === 'page') {
      const scope = request.scope as Json;
      const source = scope.kind === 'piece' ? PIECE_ITEMS : BLOCK_ITEMS;
      const items = Object.keys(source).map(Number).sort((a, b) => a - b).map(id => source[id]);
      return { kind: 'page', revision: this.revision, items, hasBefore: false, hasAfter: false };
    }
    if (request.kind === 'message') {
      const messageId = request.messageId as number;
      this.lastMessageRequest = {
        messageId,
        ...(typeof request.fallbackCallId === 'string' ? { fallbackCallId: request.fallbackCallId as string } : {}),
      };
      // The server reads the message's OWN rows first. The lone-result
      // fallback answers the paired call's rows only when those rows are
      // genuinely empty AND the hint is exactly the message's one result
      // reference AND a call of that id exists — never a guess.
      const rows = rowsFor(messageId);
      const hint = typeof request.fallbackCallId === 'string' ? (request.fallbackCallId as string) : null;
      if (rows.length === 0 && hint !== null) {
        const message = MESSAGES[messageId];
        const resultRefs = message
          ? [...new Set(message.blocks.filter(block => block.type === 'toolResult').map(block => (block as { callId: string }).callId))]
          : [];
        const { calls } = pairing();
        if (resultRefs.length === 1 && resultRefs[0] === hint && calls.has(hint)) {
          return {
            kind: 'rows',
            revision: this.revision,
            messageId: calls.get(hint),
            focusCallId: hint,
            rows: rowsFor(calls.get(hint)!),
          };
        }
      }
      return { kind: 'rows', revision: this.revision, messageId, focusCallId: null, rows };
    }
    if (request.kind === 'call') {
      const callId = request.callId as string;
      const owner = pairing().calls.get(callId);
      if (owner === undefined) throw { code: -32602, message: `fixture: unknown tool call id ${callId}` };
      return { kind: 'rows', revision: this.revision, messageId: owner, focusCallId: callId, rows: rowsFor(owner) };
    }
    if (request.kind === 'summary') {
      const blockId = request.blockId as string;
      return {
        kind: 'summary',
        revision: this.revision,
        blockId,
        topic: blockId === 'block-001' ? 'fixture topic one' : 'fixture legacy topic',
        summary: `这是 ${blockId} 的摘要正文，描述被压缩的对话内容。`,
        coveredMessages: 8,
        active: true,
      };
    }
    throw new Error(`fixture: unknown items request kind ${String(request.kind)}`);
  }
}

/** Newest transcript page: thirty short user/assistant pairs so the
 * transcript is genuinely scrollable. */
export function transcriptRows(): Json[] {
  const rows: Json[] = [];
  for (let i = 1; i <= 30; i++) {
    rows.push({ kind: 'user', messageId: i * 2 - 1, text: `用户消息 ${i}：${'句'.repeat((i % 5) + 1)}` });
    rows.push({ kind: 'assistantText', messageId: i * 2, text: `助手回复 ${i}：${'答'.repeat((i % 3) + 1)}` });
  }
  return rows;
}

export function sessionHistoryResult(): Json {
  return {
    rows: transcriptRows(),
    firstMessageId: 1,
    lastMessageId: 60,
    hasMoreBefore: false,
    legacyFormat: false,
  };
}

/** Per-session `memory/list` answers — deliberately DIFFERENT active
 * and settled notes per session, so a fold state leaking across the
 * Inspector's session switch is observable at all: expanded rows of A
 * never share a title with rows of B, and each session's settled count
 * stays 2 throughout. */
function memoryEntries(sessionId: string): Json[] {
  const which = sessionId === SESSION_A ? 'A' : 'B';
  const note = (ref: string, status: string, title: string): Json => ({
    ref: `fixture-project:k:${ref}`,
    kind: 'note',
    title,
    status,
    updated: '2025-01-01T00:00:00Z',
  });
  return [
    { ref: 'fixture-project:k:u0001', kind: 'user_rule', title: `session ${which} fixture rule`, status: 'active', updated: '2025-01-01T00:00:00Z' },
    note('n0001', 'active', `session ${which} active note`),
    note('n0002', 'digested', `session ${which} digested note`),
    note('n0003', 'invalid', `session ${which} invalid note`),
  ];
}

export function memoryList(sessionId: string): Json {
  return { entries: memoryEntries(sessionId) };
}

export function snapshot(sessionId: string): Json {
  return {
    session: { id: sessionId, title: sessionId === SESSION_A ? '会话甲' : '会话乙', status: 'active', projectKey: PROJECT_KEY },
    host: { pid: 4242, runId: `run-${sessionId}` },
    status: { state: 'running' },
    model: { providerId: 'anthropic', modelId: 'fixture-model' },
    workers: [],
    context: {
      occupancy: 0.31,
      zone: 'normal',
      predictionStatus: 'ready',
      budget: { systemOverheadTokens: 1200, historyTokens: 2100, freeTokens: 14000, capacity: 20000 },
    },
    workingState: { revision: 1, todos: [] },
    epoch: `epoch-${sessionId}`,
    seq: 1,
  };
}

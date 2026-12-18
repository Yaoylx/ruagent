// Live tool-result rows (live-tool-result-1201): the finish event's own
// output preview lands on the row the moment its call completes —
// independent of the rest of the batch and of the turn's end — and the
// persisted history result always wins once it exists. Run:
//   node scripts/test-delegation.mjs tests/tool_result_rows_tests.ts
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { reduce, emptyTimeline, type TimelineState, type SessionEventNotification } from '../src/store/timeline/index';
import { displayRows, type DisplayRow, type ToolView } from '../src/store/timeline/rows';

const NOW = 1700000000000;

function ev(seq: number, kind: string, payload: unknown): SessionEventNotification {
  return { sessionId: 's', epoch: 'e', seq, kind, payload } as SessionEventNotification;
}

function apply(state: TimelineState, events: Array<[string, unknown]>): TimelineState {
  let seq = state.seq;
  return events.reduce((next, [kind, payload]) => {
    seq += 1;
    return reduce(next, { type: 'event', event: ev(seq, kind, payload), now: NOW });
  }, state);
}

function attached(): TimelineState {
  return { ...emptyTimeline('s'), epoch: 'e', attached: true, historyLoaded: true };
}

function startTurn(turnId = 'turn-1', text = '查'): Array<[string, unknown]> {
  return [['turn/started', { turnId, text, startedAtMs: NOW }]];
}

function propose(callId: string, toolName: string): [string, unknown] {
  return [
    'tool/proposed',
    { turnId: 'turn-1', step: 1, callId, toolName, argumentsPreview: '{"path":"x"}', argumentsTruncated: false },
  ];
}

function finish(
  callId: string,
  outcome: string,
  outputPreview?: { text: string; truncated: boolean },
): [string, unknown] {
  return [
    'tool/finished',
    {
      turnId: 'turn-1',
      callId,
      toolName: 'file_read',
      outcome,
      elapsedMs: 10,
      outputChars: 42,
      ...(outputPreview ? { outputPreview } : {}),
    },
  ];
}

function toolRows(rows: DisplayRow[]): Array<[string, ToolView]> {
  const found: Array<[string, ToolView]> = [];
  const walk = (list: DisplayRow[]) => {
    for (const row of list) {
      if (row.kind === 'tool') found.push([row.key, row.tool]);
      if (row.kind === 'toolGroup') walk(row.rows);
    }
  };
  walk(rows);
  return found;
}

function oneTool(state: TimelineState, callId: string): [string, ToolView] {
  const rows = toolRows(displayRows(state)).filter(([, tool]) => tool.callId === callId);
  assert.equal(rows.length, 1, `exactly one row for ${callId}`);
  return rows[0] as [string, ToolView];
}

test('a finished call shows its own result while the batch and the turn still run', () => {
  // Two proposed calls in one batch: only the FIRST finishes. The turn is
  // not finished, the second call is still running — the first row must
  // already carry its own result.
  let state = apply(attached(), [
    ...startTurn(),
    propose('c-a', 'file_read'),
    propose('c-b', 'list_files'),
    ['tool/started', { turnId: 'turn-1', callId: 'c-a', toolName: 'file_read' }],
    ['tool/started', { turnId: 'turn-1', callId: 'c-b', toolName: 'list_files' }],
    finish('c-a', 'succeeded', { text: 'first-output-body', truncated: false }),
  ]);
  const [keyA, a] = oneTool(state, 'c-a');
  assert.equal(a.running, false);
  assert.deepEqual(a.result, { preview: 'first-output-body', truncated: false, isError: false });
  const [, b] = oneTool(state, 'c-b');
  assert.equal(b.running, true);
  assert.equal(b.result, undefined);
  // The row key must not change when the call completes — the expansion
  // state of an open row survives the running → finished transition.
  state = apply(state, [finish('c-b', 'succeeded', { text: 'second-output', truncated: false })]);
  const [keyAAfter] = oneTool(state, 'c-a');
  assert.equal(keyAAfter, keyA, 'the finished row keeps its key');
});

test('an error finish shows the error itself, flagged as error', () => {
  const state = apply(attached(), [
    ...startTurn(),
    propose('c-err', 'file_read'),
    finish('c-err', 'executionFailed', { text: 'error: path is not a file', truncated: false }),
  ]);
  const [, tool] = oneTool(state, 'c-err');
  assert.equal(tool.running, false);
  assert.deepEqual(tool.result, { preview: 'error: path is not a file', truncated: false, isError: true });
});

test('a truncated long output keeps the truncation flag and the ellipsis shape', () => {
  // The wire fixture uses the production shape: 4000 chars plus the
  // trailing ellipsis the history view shows for the same output.
  const long = 'x'.repeat(4000) + '…';
  const state = apply(attached(), [
    ...startTurn(),
    propose('c-long', 'file_read'),
    finish('c-long', 'succeeded', { text: long, truncated: true }),
  ]);
  const [, tool] = oneTool(state, 'c-long');
  assert.equal(tool.result?.truncated, true);
  assert.equal(tool.result?.preview.length, 4001);
  assert.ok(tool.result?.preview.endsWith('…'));
});

test('a genuinely empty output is present-and-empty, not absent', () => {
  const state = apply(attached(), [
    ...startTurn(),
    propose('c-empty', 'file_read'),
    finish('c-empty', 'succeeded', { text: '', truncated: false }),
  ]);
  const [, tool] = oneTool(state, 'c-empty');
  assert.ok(tool.result !== undefined, 'a present preview with empty text is a real result');
  assert.equal(tool.result?.preview, '');
});

test('an old kernel event without the preview falls back, never fabricates', () => {
  const state = apply(attached(), [
    ...startTurn(),
    propose('c-old', 'file_read'),
    finish('c-old', 'succeeded'),
  ]);
  const [, tool] = oneTool(state, 'c-old');
  assert.equal(tool.running, false, 'the outcome still lands');
  assert.equal(tool.result, undefined, 'no preview: no fabricated result');
});

test('a resultless history row overlaid by a live finish gains the preview', () => {
  // History shows the call WITHOUT its result yet (it committed after
  // the page was read); the finish event arrives afterwards.
  let state = apply(attached(), [
    ...startTurn(),
    propose('c-h', 'file_read'),
  ]);
  state = reduce(state, {
    type: 'history',
    mode: 'newest',
    page: {
      rows: [
        { kind: 'toolCall', messageId: 5, callId: 'c-h', name: 'file_read', input: { path: 'x' } },
      ],
      firstMessageId: 5,
      lastMessageId: 5,
      hasMoreBefore: false,
      legacyFormat: false,
    } as never,
  });
  state = apply(state, [finish('c-h', 'succeeded', { text: 'late-output', truncated: false })]);
  const rows = toolRows(displayRows(state)).filter(([, tool]) => tool.callId === 'c-h');
  assert.equal(rows.length, 1, 'one row — the live finish merges into the history row');
  const [, tool] = rows[0] as [string, ToolView];
  assert.equal(tool.result?.preview, 'late-output');
  assert.equal(tool.running, false);
});

test('the persisted result always wins over any live preview', () => {
  // History already carries the persisted result; a live finish event of
  // the same call must not repaint it.
  let state = apply(attached(), [
    ...startTurn(),
    propose('c-w', 'file_read'),
    finish('c-w', 'succeeded', { text: 'live-error-shape', truncated: false }),
  ]);
  state = reduce(state, {
    type: 'history',
    mode: 'newest',
    page: {
      rows: [
        {
          kind: 'toolCall',
          messageId: 5,
          callId: 'c-w',
          name: 'file_read',
          input: { path: 'x' },
          result: { messageId: 6, preview: 'persisted-truth', truncated: false, isError: false },
        },
      ],
      firstMessageId: 5,
      lastMessageId: 6,
      hasMoreBefore: false,
      legacyFormat: false,
    } as never,
  });
  const rows = toolRows(displayRows(state)).filter(([, tool]) => tool.callId === 'c-w');
  assert.equal(rows.length, 1);
  const [, tool] = rows[0] as [string, ToolView];
  assert.equal(tool.result?.preview, 'persisted-truth', 'the persisted result is terminal');
});

test('a successful delegation stays a card; its finish does not make it a plain tool row', () => {
  const state = apply(attached(), [
    ...startTurn(),
    [
      'tool/proposed',
      {
        turnId: 'turn-1',
        step: 1,
        callId: 'c-del',
        toolName: 'work_agent',
        argumentsPreview: JSON.stringify({ task_id: 'task-1', prompt: 'do' }),
        argumentsTruncated: false,
        taskId: 'task-1',
      },
    ],
    [
      'tool/finished',
      {
        turnId: 'turn-1',
        callId: 'c-del',
        toolName: 'work_agent',
        outcome: 'succeeded',
        elapsedMs: 100,
        outputChars: 200,
        taskId: 'task-1',
        outputPreview: { text: JSON.stringify({ worker: { status: 'completed' } }), truncated: false },
      },
    ],
  ]);
  const rows = displayRows(state);
  const delegation = rows.find(row => row.kind === 'delegation');
  assert.ok(delegation, 'the successful work_agent call renders as its card');
  if (delegation.kind === 'delegation') {
    assert.equal(delegation.tool.result?.preview, JSON.stringify({ worker: { status: 'completed' } }));
    assert.equal(delegation.tool.result?.isError, false);
  }
});

test('a failed delegation renders as the error tool row with the error preview', () => {
  const state = apply(attached(), [
    ...startTurn(),
    [
      'tool/proposed',
      {
        turnId: 'turn-1',
        step: 1,
        callId: 'c-dfail',
        toolName: 'work_agent',
        argumentsPreview: JSON.stringify({ task_id: 'task-2', prompt: 'do' }),
        argumentsTruncated: false,
        taskId: 'task-2',
      },
    ],
    [
      'tool/finished',
      {
        turnId: 'turn-1',
        callId: 'c-dfail',
        toolName: 'work_agent',
        outcome: 'executionFailed',
        elapsedMs: 100,
        outputChars: 60,
        taskId: 'task-2',
        outputPreview: { text: 'error: profile missing', truncated: false },
      },
    ],
  ]);
  const rows = displayRows(state);
  assert.equal(rows.some(row => row.kind === 'delegation'), false, 'a failed delegation is never a card');
  const [, tool] = oneTool(state, 'c-dfail');
  assert.equal(tool.result?.isError, true);
  assert.equal(tool.result?.preview, 'error: profile missing');
});

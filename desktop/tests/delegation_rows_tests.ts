// Unit tests for the repeated-delegation card fix (night1127-toolcards,
// attribution revision): a failed work_agent call renders as its own
// error tool row; live worker fields show with proven attribution while
// the worker runs — the server invariant (Queued only after
// create_pending, ids never reused for real entries) makes the single
// open row of a task the owner of its at-most-one worker entry, even
// when a failed earlier call shares the id; a second worker entry
// (legacy/foreign) or two concurrent open rows still block attribution;
// and nothing is ever falsely ended. Run: node scripts/test-delegation.mjs tests/delegation_rows_tests.ts
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { reduce, emptyTimeline, type TimelineState, type SessionEventNotification } from '../src/store/timeline/index';
import { displayRows, delegationArguments, delegationResultStatus, type DisplayRow } from '../src/store/timeline/rows';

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
  return {
    ...emptyTimeline('s'),
    epoch: 'e',
    attached: true,
    historyLoaded: true,
  };
}

function startTurn(turnId = 'turn-1', text = '委派'): Array<[string, unknown]> {
  return [['turn/started', { turnId, text, startedAtMs: NOW }]];
}

function propose(callId: string, taskId: string, prompt: string): [string, unknown] {
  return [
    'tool/proposed',
    {
      turnId: 'turn-1',
      step: 1,
      callId,
      toolName: 'work_agent',
      argumentsPreview: JSON.stringify({ task_id: taskId, prompt }),
      argumentsTruncated: false,
      taskId,
    },
  ];
}

function finish(callId: string, outcome: string, elapsedMs = 100): [string, unknown] {
  return ['tool/finished', { turnId: 'turn-1', callId, toolName: 'work_agent', outcome, elapsedMs, outputChars: 0 }];
}

function delegations(rows: DisplayRow[]) {
  return rows.filter(row => row.kind === 'delegation');
}

function tools(rows: DisplayRow[]) {
  return rows.filter(row => row.kind === 'tool');
}

// The Failed-only failure shape (validation before Queued — an argument
// or environment error WITHOUT any worker event): the row is the ordinary
// failure tool row, never a delegation card, outcome is per-call.
test('first failure with Failed only renders as a failure tool row', () => {
  let state = attached();
  state = apply(state, [
    ...startTurn(),
    propose('call-1', 'task-a', 'fix the thing'),
    finish('call-1', 'invalidArguments', 12),
    ['worker/failed', { taskId: 'task-a', error: 'not a Git project' }],
  ]);
  const rows = displayRows(state);
  assert.equal(delegations(rows).length, 0, 'a failed call must not render a delegation card');
  const row = tools(rows).find(r => r.kind === 'tool' && r.tool.callId === 'call-1');
  assert.ok(row && row.kind === 'tool');
  assert.equal(row.tool.outcome, 'invalidArguments');
  assert.equal(row.tool.elapsedMs, 12);
  assert.equal(row.tool.running, false);
  assert.equal(row.tool.taskId, 'task-a', 'the failure row keeps its taskId for reuse accounting');
});

// Queued+Failed (create_pending collision): same failure tool row.
test('first failure with Queued+Failed renders as a failure tool row', () => {
  let state = attached();
  state = apply(state, [
    ...startTurn(),
    propose('call-1', 'task-a', 'fix the thing'),
    ['worker/queued', { taskId: 'task-a', delegationPrompt: 'fix the thing' }],
    finish('call-1', 'executionFailed', 55),
    ['worker/failed', { taskId: 'task-a', error: 'task already exists' }],
  ]);
  const rows = displayRows(state);
  assert.equal(delegations(rows).length, 0);
  const row = tools(rows).find(r => r.kind === 'tool' && r.tool.callId === 'call-1');
  assert.ok(row && row.kind === 'tool');
  assert.equal(row.tool.outcome, 'executionFailed');
});

// The failed first call + same-id retry case: the first call's failure
// was pre-Queued (invalidArguments — no worker events at all), so the
// ONLY worker entry of the id is the retry's. The failed call is its own
// plain error row, the retry is the single open row, and the worker
// provably belongs to it — attribution now succeeds.
test('failed first call plus same-id retry: the retry owns the worker', () => {
  let state = attached();
  state = apply(state, [
    ...startTurn(),
    propose('call-1', 'task-a', 'fix the thing'),
    finish('call-1', 'invalidArguments', 60),
    propose('call-2', 'task-a', 'fix the thing'),
    ['worker/queued', { taskId: 'task-a', delegationPrompt: 'fix the thing' }],
  ]);
  const rows = displayRows(state);
  const failedRow = tools(rows).find(r => r.kind === 'tool' && r.tool.callId === 'call-1');
  assert.ok(failedRow && failedRow.kind === 'tool', 'the failed first call stays its own error tool row');
  assert.equal(failedRow.tool.outcome, 'invalidArguments');
  assert.equal(failedRow.tool.elapsedMs, 60);
  const cards = delegations(rows);
  assert.equal(cards.length, 1, 'only the open retry renders as a delegation card');
  const card = cards[0];
  assert.ok(card.kind === 'delegation');
  if (card.kind !== 'delegation') return;
  assert.equal(card.tool.callId, 'call-2');
  assert.equal(card.workerAttributed, true, 'the single worker entry provably belongs to the retry');
  assert.equal(card.tool.outcome, undefined, 'the retry is still open — not falsely ended');
});

// The defensive backstop: TWO queued entries of one id (legacy or
// foreign events the server invariant now makes impossible) — the state
// does not provably belong to the open row, so attribution stays off.
test('two worker entries of one id block attribution', () => {
  let state = attached();
  state = apply(state, [
    ...startTurn(),
    propose('call-1', 'task-a', 'fix the thing'),
    ['worker/queued', { taskId: 'task-a', delegationPrompt: 'fix the thing' }],
    finish('call-1', 'executionFailed', 60),
    ['worker/failed', { taskId: 'task-a', error: 'task already exists' }],
    propose('call-2', 'task-a', 'fix the thing'),
    ['worker/queued', { taskId: 'task-a', delegationPrompt: 'fix the thing' }],
  ]);
  const rows = displayRows(state);
  const failedRow = tools(rows).find(r => r.kind === 'tool' && r.tool.callId === 'call-1');
  assert.ok(failedRow && failedRow.kind === 'tool', 'the failed first call stays its own error tool row');
  assert.equal(failedRow.tool.outcome, 'executionFailed');
  assert.equal(failedRow.tool.elapsedMs, 60);
  const cards = delegations(rows);
  assert.equal(cards.length, 1, 'only the open retry renders as a delegation card');
  const card = cards[0];
  assert.ok(card.kind === 'delegation');
  if (card.kind !== 'delegation') return;
  assert.equal(card.tool.callId, 'call-2');
  assert.notEqual(card.workerAttributed, true, 'a second worker entry proves nothing about the open row');
  assert.equal(card.tool.outcome, undefined, 'the retry is still open — not falsely ended');
});

// Same text, distinct callIds: identical prompts never merge two calls.
test('same prompt text with distinct callIds stays two rows', () => {
  let state = attached();
  state = apply(state, [
    ...startTurn(),
    propose('call-1', 'task-a', 'identical prompt'),
    propose('call-2', 'task-b', 'identical prompt'),
  ]);
  const rows = displayRows(state);
  const cards = delegations(rows);
  assert.equal(cards.length, 2);
  const ids = cards.map(row => (row.kind === 'delegation' ? row.tool.callId : '')).sort();
  assert.deepEqual(ids, ['call-1', 'call-2']);
});

// Ambiguity: two open delegations of ONE task — attribution is impossible,
// both rows are unattributed and neither is falsely ended.
test('two open rows of one task are both unattributed and uncertain', () => {
  let state = attached();
  state = apply(state, [
    ...startTurn(),
    propose('call-1', 'task-a', 'first attempt'),
    propose('call-2', 'task-a', 'second attempt'),
    ['worker/queued', { taskId: 'task-a', delegationPrompt: 'second attempt' }],
  ]);
  const rows = displayRows(state);
  const cards = delegations(rows);
  assert.equal(cards.length, 2);
  for (const card of cards) {
    assert.ok(card.kind === 'delegation');
    if (card.kind !== 'delegation') continue;
    assert.notEqual(card.workerAttributed, true, `ambiguous row ${card.tool.callId} must not claim the worker`);
    assert.equal(card.tool.outcome, undefined);
  }
});

// A fresh id with a single open row and no reuse: attribution is proven.
test('unique fresh id: the single open row owns the worker projection', () => {
  let state = attached();
  state = apply(state, [
    ...startTurn(),
    propose('call-1', 'task-a', 'fix the thing'),
    ['worker/queued', { taskId: 'task-a', delegationPrompt: 'fix the thing' }],
  ]);
  const rows = displayRows(state);
  const cards = delegations(rows);
  assert.equal(cards.length, 1);
  const card = cards[0];
  assert.ok(card.kind === 'delegation');
  if (card.kind === 'delegation') assert.equal(card.workerAttributed, true);
});

// Concurrent calls of one id: one of two open rows finishing leaves
// exactly one open row — the ONLY remaining ambiguity check is open-row
// uniqueness, so the surviving open row attributes. Terminal rows never
// get live worker fields regardless.
test('one open row remaining after the other finished attributes', () => {
  let state = attached();
  state = apply(state, [
    ...startTurn(),
    propose('call-1', 'task-a', 'first attempt'),
    propose('call-2', 'task-a', 'second attempt'),
    finish('call-1', 'succeeded', 10),
    ['worker/queued', { taskId: 'task-a', delegationPrompt: 'second attempt' }],
  ]);
  const rows = displayRows(state);
  const cards = delegations(rows);
  assert.equal(cards.length, 2, 'the succeeded first call is still a delegation card');
  const open = cards.find(row => row.kind === 'delegation' && row.tool.callId === 'call-2');
  assert.ok(open && open.kind === 'delegation');
  assert.equal(open.workerAttributed, true, 'the only open row owns the single worker entry');
  const done = cards.find(row => row.kind === 'delegation' && row.tool.callId === 'call-1');
  assert.ok(done && done.kind === 'delegation');
  assert.notEqual(done.workerAttributed, true, 'a terminal row never gets live worker attribution');
  assert.equal(done.tool.outcome, 'succeeded');
});

// Truncated history no longer blocks attribution: the server-side
// invariant (one worker entry per id, ever) makes the open-row
// uniqueness of the visible window sufficient.
test('truncated history still attributes the single open row', () => {
  let state = attached();
  state = { ...state, hasMoreBefore: true };
  state = apply(state, [
    ...startTurn(),
    propose('call-1', 'task-a', 'fix the thing'),
    ['worker/queued', { taskId: 'task-a', delegationPrompt: 'fix the thing' }],
  ]);
  const rows = displayRows(state);
  const cards = delegations(rows);
  assert.equal(cards.length, 1);
  const card = cards[0];
  assert.ok(card.kind === 'delegation');
  if (card.kind === 'delegation') {
    assert.equal(card.workerAttributed, true, 'the server invariant carries the proof');
    assert.equal(card.tool.outcome, undefined, 'still open — not falsely ended');
  }
});

// Attach merge by callId: history result wins, no duplicate rows; the
// live row merges away even when the turn never came from a snapshot.
test('attach merge by callId: history result wins, no duplicate rows', () => {
  let state = attached();
  state = apply(state, [
    ...startTurn(),
    propose('call-1', 'task-a', 'fix the thing'),
    finish('call-1', 'executionFailed', 70),
    ['turn/finished', { turnId: 'turn-1', outcome: 'completed', elapsedMs: 200, messageIds: { from: 1, to: 3 } }],
  ]);
  state = reduce(state, {
    type: 'history',
    mode: 'newest',
    page: {
      rows: [
        { kind: 'user', messageId: 1, text: '委派' },
        {
          kind: 'toolCall',
          messageId: 2,
          callId: 'call-1',
          name: 'work_agent',
          input: { task_id: 'task-a', prompt: 'fix the thing' },
          taskId: 'task-a',
          result: { messageId: 3, preview: 'task task-a already exists; worker was not started', truncated: false, isError: true },
        },
      ],
      firstMessageId: 1,
      hasMoreBefore: false,
      legacyFormat: false,
    },
  } as never);
  const rows = displayRows(state);
  const failureRows = rows.filter(row => row.kind === 'tool' && row.tool.callId === 'call-1');
  assert.equal(failureRows.length, 1, 'the live row and the history row merge into one by callId');
  const only = failureRows[0];
  assert.ok(only && only.kind === 'tool');
  assert.equal(only.tool.result?.isError, true, 'the persisted per-call error result wins');
  assert.ok(only.tool.result?.preview.includes('already exists'));
  assert.equal(delegations(rows).length, 0, 'the failed call never becomes a delegation card after merge');
});

// The reviewer-flagged hole: a history row persisted WITHOUT a result
// must receive the live terminal state (the call finished after the page
// was read) instead of dropping it or duplicating the row — even for a
// turn that never came from a snapshot (focus refresh interleave).
test('resultless history row gains the live terminal state at its own position', () => {
  let state = attached();
  // History page read while the call was still running: no result yet.
  state = reduce(state, {
    type: 'history',
    mode: 'newest',
    page: {
      rows: [
        { kind: 'user', messageId: 1, text: '委派' },
        {
          kind: 'toolCall',
          messageId: 2,
          callId: 'call-1',
          name: 'work_agent',
          input: { task_id: 'task-a', prompt: 'still running' },
          taskId: 'task-a',
        },
      ],
      firstMessageId: 1,
      hasMoreBefore: false,
      legacyFormat: false,
    },
  } as never);
  // The call then finishes — live events arrive after the page.
  state = apply(state, [
    ...startTurn(),
    propose('call-1', 'task-a', 'still running'),
    finish('call-1', 'succeeded', 9000),
  ]);
  const rows = displayRows(state);
  const cards = delegations(rows);
  assert.equal(cards.length, 1, 'one row for the call, at the history position');
  const card = cards[0];
  assert.ok(card.kind === 'delegation');
  if (card.kind !== 'delegation') return;
  assert.equal(card.tool.outcome, 'succeeded', 'the live terminal state lands on the history row');
  assert.equal(card.tool.elapsedMs, 9000);
  assert.equal(card.tool.running, false, 'never regresses to spinning after finishing');
  const liveCopies = rows.filter(row => row.key.startsWith('a:') && row.kind === 'delegation');
  assert.equal(liveCopies.length, 0, 'the live duplicate is gone');
});

// Focus refresh variant: turn/finished arrives before the history range
// merge; the tail rows merge away by callId once history covers them.
test('tail rows merge by callId when history covers them', () => {
  let state = attached();
  state = apply(state, [
    ...startTurn(),
    propose('call-1', 'task-a', 'fix the thing'),
    finish('call-1', 'succeeded', 300),
    ['turn/finished', { turnId: 'turn-1', outcome: 'completed', elapsedMs: 500, messageIds: { from: 1, to: 3 } }],
  ]);
  let rows = displayRows(state);
  assert.equal(delegations(rows).length, 1, 'the tail shows the call before history lands');
  state = reduce(state, {
    type: 'history',
    mode: 'newest',
    page: {
      rows: [
        { kind: 'user', messageId: 1, text: '委派' },
        {
          kind: 'toolCall',
          messageId: 2,
          callId: 'call-1',
          name: 'work_agent',
          input: { task_id: 'task-a', prompt: 'fix the thing' },
          taskId: 'task-a',
          result: { messageId: 3, preview: '{"worker":{"status":"completed","summary":"done"}}', truncated: false, isError: false },
        },
      ],
      firstMessageId: 1,
      hasMoreBefore: false,
      legacyFormat: false,
    },
  } as never);
  rows = displayRows(state);
  const cards = delegations(rows);
  assert.equal(cards.length, 1, 'one row total after the merge — history position');
  const card = cards[0];
  assert.ok(card.kind === 'delegation');
  if (card.kind === 'delegation') {
    assert.equal(card.tool.result?.isError, false, 'the persisted result wins');
    // The live rows merged away, but the elapsed time the tool/finished
    // event carried is a known fact of this call and survives on the
    // history row through the cache.
    assert.equal(card.tool.elapsedMs, 300, 'the known elapsed survives the merge');
    assert.equal(delegationResultStatus(card.tool), 'completed', 'per-call result body proves worker completed');
  }
});

// Per-call evidence: status from the call's own complete result body;
// truncated or missing bodies are unknown — never guessed, never a
// blanket "已完成任务".
test('delegationResultStatus reads only the complete per-call body', () => {
  const base = {
    callId: 'c',
    name: 'work_agent',
    argumentsPreview: '',
    running: false,
    live: false,
    readOnly: false,
  };
  assert.equal(
    delegationResultStatus({
      ...base,
      result: { messageId: 1, preview: '{"worker":{"status":"needs_review"}}', truncated: false, isError: false },
    }),
    'needsReview',
  );
  assert.equal(
    delegationResultStatus({
      ...base,
      result: { messageId: 1, preview: '{"worker":{"status":"comple', truncated: true, isError: false },
    }),
    undefined,
    'a truncated preview proves nothing',
  );
});

// The prompt and profile come from the call's OWN arguments only.
test('delegationArguments uses only the call arguments', () => {
  const full = delegationArguments({
    callId: 'c',
    name: 'work_agent',
    argumentsPreview: '',
    detail: JSON.stringify({ task_id: 'task-a', prompt: 'self contained', worker_profile: 'claude' }, null, 2),
    running: false,
    live: false,
    readOnly: false,
  });
  assert.equal(full.prompt, 'self contained');
  assert.equal(full.profile, 'claude');
  const truncated = delegationArguments({
    callId: 'c',
    name: 'work_agent',
    argumentsPreview: '{"task_id":"task-a","prompt":"half of a promp',
    running: true,
    live: true,
    readOnly: false,
  });
  assert.equal(truncated.prompt, undefined, 'a truncated preview must not fabricate a prompt');
});

// History success + running retry of the SAME id after attach: distinct
// rows, the terminal one per-call, the single open row attributes — it
// is the only open row and at most one worker entry exists.
test('history success plus running retry: distinct rows, open retry attributed', () => {
  let state = attached();
  state = apply(state, [
    ...startTurn('turn-2', '委派'),
    propose('call-2', 'task-a', 'retry instructions'),
    ['worker/queued', { taskId: 'task-a', delegationPrompt: 'retry instructions' }],
  ]);
  state = reduce(state, {
    type: 'history',
    mode: 'newest',
    page: {
      rows: [
        { kind: 'user', messageId: 1, text: '委派' },
        {
          kind: 'toolCall',
          messageId: 2,
          callId: 'call-1',
          name: 'work_agent',
          input: { task_id: 'task-a', prompt: 'first try' },
          taskId: 'task-a',
          result: { messageId: 3, preview: '{"worker":{"status":"completed","summary":"done"}}', truncated: false, isError: false },
        },
        {
          kind: 'toolCall',
          messageId: 4,
          callId: 'call-2',
          name: 'work_agent',
          input: { task_id: 'task-a', prompt: 'retry instructions' },
          taskId: 'task-a',
        },
      ],
      firstMessageId: 1,
      hasMoreBefore: false,
      legacyFormat: false,
    },
  } as never);
  const rows = displayRows(state);
  const cards = delegations(rows);
  assert.equal(cards.length, 2, 'the succeeded call and the running retry are distinct cards');
  const done = cards.find(row => row.kind === 'delegation' && row.tool.callId === 'call-1');
  assert.ok(done && done.kind === 'delegation');
  assert.notEqual(done.workerAttributed, true);
  assert.equal(delegationResultStatus(done.tool), 'completed');
  const open = cards.find(row => row.kind === 'delegation' && row.tool.callId === 'call-2');
  assert.ok(open && open.kind === 'delegation');
  assert.equal(open.workerAttributed, true, 'the single open row owns the worker projection');
  assert.equal(open.tool.outcome, undefined);
});

// Stage-3 recheck: per-row running evidence — an orphan never revives
// with an unrelated new turn; only rows of the CURRENT turn run.
const orphanPage = {
  rows: [
    { kind: 'user', messageId: 1, text: '委派' },
    {
      kind: 'toolCall',
      messageId: 2,
      callId: 'call-old',
      name: 'work_agent',
      input: { task_id: 'task-old', prompt: 'the old delegation' },
      taskId: 'task-old',
    },
  ],
  firstMessageId: 1,
  hasMoreBefore: false,
  legacyFormat: false,
};

function withOrphanHistory(state: TimelineState): TimelineState {
  return reduce(state, { type: 'history', mode: 'newest', page: orphanPage } as never);
}

test('idle resultless history orphan does not run', () => {
  let state = withOrphanHistory(attached());
  const cards = delegations(displayRows(state));
  assert.equal(cards.length, 1);
  if (cards[0].kind === 'delegation') {
    assert.equal(cards[0].tool.running, false, 'an orphan row of a finished turn never spins');
  }
});

test('an unrelated new turn does NOT revive the old orphan', () => {
  let state = withOrphanHistory(attached());
  // A new turn claimed AT message 2 (the orphan's own id): the orphan is
  // not beyond the boundary, so it is not part of this turn.
  state = apply(state, [['turn/started', { turnId: 'turn-2', text: '无关的新任务', startedAtMs: NOW, beforeMessageId: 2 }]]);
  const cards = delegations(displayRows(state));
  assert.equal(cards.length, 1, 'one card total — the old orphan');
  if (cards[0].kind === 'delegation') {
    assert.equal(cards[0].tool.callId, 'call-old');
    assert.equal(cards[0].tool.running, false, 'the orphan stays 未记录结果 while another turn runs');
  }
});

test('a resultless row of the CURRENT turn runs', () => {
  let state = withOrphanHistory(attached());
  state = apply(state, [['turn/started', { turnId: 'turn-2', text: '继续', startedAtMs: NOW, beforeMessageId: 2 }]]);
  // A refresh lands a resultless row with an id BEYOND the boundary:
  // it belongs to the running turn.
  state = reduce(state, {
    type: 'history',
    mode: 'refresh',
    page: {
      rows: [
        ...orphanPage.rows,
        {
          kind: 'toolCall',
          messageId: 3,
          callId: 'call-new',
          name: 'work_agent',
          input: { task_id: 'task-new', prompt: 'the current delegation' },
          taskId: 'task-new',
        },
      ],
      firstMessageId: 1,
      hasMoreBefore: false,
      legacyFormat: false,
    },
  } as never);
  const cards = delegations(displayRows(state));
  const orphan = cards.find(c => c.kind === 'delegation' && c.tool.callId === 'call-old');
  const current = cards.find(c => c.kind === 'delegation' && c.tool.callId === 'call-new');
  assert.ok(orphan && orphan.kind === 'delegation');
  if (orphan?.kind === 'delegation') assert.equal(orphan.tool.running, false, 'the old orphan still does not run');
  assert.ok(current && current.kind === 'delegation');
  if (current?.kind === 'delegation') {
    assert.equal(current.tool.running, true, 'a resultless row beyond the turn boundary is running');
  }
});

test('a finished tail without tool/finished does not run', () => {
  let state = attached();
  state = apply(state, [
    ...startTurn(),
    propose('call-1', 'task-a', 'fix the thing'),
    ['worker/queued', { taskId: 'task-a', delegationPrompt: 'fix the thing' }],
    ['worker/failed', { taskId: 'task-a', error: 'worker exploded' }],
    // The turn ends WITHOUT tool/finished for the call and WITHOUT
    // persisted message ids: the tail stays, its rows are orphans of a
    // finished turn.
    ['turn/finished', { turnId: 'turn-1', outcome: 'completed', elapsedMs: 500 }],
  ]);
  const cards = delegations(displayRows(state));
  assert.equal(cards.length, 1, 'the tail still shows the call');
  if (cards[0].kind === 'delegation') {
    assert.equal(cards[0].tool.running, false, 'a finished turn never spins — 未记录结果');
    assert.equal(cards[0].tool.outcome, undefined, 'no finish event arrived');
  }
});

// Prototype-pollution guard: "constructor" is a valid callId and must
// never read an inherited property as a known elapsed time.
test('callId constructor never yields a phantom elapsed time', () => {
  let state = reduce(attached(), {
    type: 'history',
    mode: 'newest',
    page: {
      rows: [
        { kind: 'user', messageId: 1, text: '委派' },
        {
          kind: 'toolCall',
          messageId: 2,
          callId: 'constructor',
          name: 'work_agent',
          input: { task_id: 'task-c', prompt: 'x' },
          taskId: 'task-c',
          result: { messageId: 3, preview: '{}', truncated: false, isError: false },
        },
      ],
      firstMessageId: 1,
      hasMoreBefore: false,
      legacyFormat: false,
    },
  } as never);
  const cards = delegations(displayRows(state));
  assert.equal(cards.length, 1);
  if (cards[0].kind === 'delegation') {
    assert.equal(cards[0].tool.elapsedMs, undefined, 'no inherited constructor property leaks as elapsed');
  }
});

// Stage-3 recheck: the Q&A state machine — waiting survives activity,
// the last answer returns to working, terminal states never resurrect.
test('worker Q&A state machine follows the unified rule', () => {
  let state = attached();
  state = apply(state, [
    ['worker/queued', { taskId: 'task-q', delegationPrompt: 'do it' }],
    ['worker/controlReady', { address: { taskId: 'task-q', generation: 'g1' } }],
    ['worker/started', { taskId: 'task-q', sessionId: 'ws' }],
    ['worker/activityDelta', { taskId: 'task-q', text: 'working on it' }],
  ]);
  const workerState = () => state.workers.find(w => w.taskId === 'task-q');
  const waiting = () => {
    const worker = workerState()!;
    const terminal = worker.phase.kind === 'finished' || worker.phase.kind === 'error';
    return !terminal && worker.pendingQuestions.length > 0;
  };
  assert.equal(workerState()?.phase.kind, 'working');

  state = apply(state, [
    ['worker/inputRequested', {
      address: { taskId: 'task-q', generation: 'g1' },
      question: { requestId: 'q1', method: '_pi/input', title: 'input?', details: {} },
    }],
  ]);
  assert.ok(waiting(), 'an open question marks the worker waiting');
  assert.equal(workerState()?.pendingQuestions.length, 1);

  // Activity while the question is open does NOT end the wait.
  state = apply(state, [['worker/activityDelta', { taskId: 'task-q', text: 'still there' }]]);
  assert.ok(waiting(), 'an unanswered question keeps the worker waiting');

  // The last answer returns the worker to work.
  state = apply(state, [
    ['worker/inputResolved', { address: { taskId: 'task-q', generation: 'g1' }, requestId: 'q1' }],
  ]);
  assert.ok(!waiting() && workerState()?.phase.kind === 'working', 'the last answer returns the worker to work');
  assert.equal(workerState()?.pendingQuestions.length, 0);
});

test('terminal worker states never resurrect on activity', () => {
  let state = attached();
  state = apply(state, [
    ['worker/queued', { taskId: 'task-q', delegationPrompt: 'do it' }],
    ['worker/failed', { taskId: 'task-q', error: 'boom' }],
    ['worker/activityDelta', { taskId: 'task-q', text: 'late noise' }],
  ]);
  assert.equal(state.workers.find(w => w.taskId === 'task-q')?.phase.kind, 'error', 'a failed worker never comes back');

  state = apply(state, [
    ['worker/queued', { taskId: 'task-f', delegationPrompt: 'do it' }],
    ['worker/finished', { taskId: 'task-f', result: { status: 'completed', summary: 'done' } }],
  ]);
  const before = state.workers.find(w => w.taskId === 'task-f')?.phase;
  state = apply(state, [['worker/tool', { taskId: 'task-f', tool: { id: 't1', title: 'x', status: 'completed', readOnly: false } }]]);
  assert.deepEqual(state.workers.find(w => w.taskId === 'task-f')?.phase, before, 'a finished worker keeps its terminal state');
});

// Stage-3 recheck r2: snapshot reconciliation — an old host could
// project contradictory (state, questions) combinations; the questions
// are the authoritative fact, terminal states win.
function snapshotWithWorkers(workers: unknown[], activeTurn?: unknown) {
  return {
    epoch: 'e',
    seq: 0,
    model: { modelId: 'first', providerId: 'local' },
    session: { id: 's', projectKey: 'p', status: 'active', title: 't' },
    status: { state: 'idle' },
    workers,
    workingState: { revision: 0, todos: [] },
    ...(activeTurn ? { activeTurn } : {}),
  } as never;
}

test('snapshot rows apply verbatim: waiting is derived, never repaired', () => {
  // A running row with one unanswered question IS waiting — not by
  // snapshot rewriting but because waiting derives from the questions.
  const state = reduce(emptyTimeline('s'), {
    type: 'attached',
    snapshot: snapshotWithWorkers([
      {
        taskId: 'task-a',
        phase: { kind: 'working' },
        activity: [],
        activityTruncated: false,
        pendingQuestions: [{ requestId: 'q1', method: '_pi/input', title: 'input?', details: {} }],
      },
    ]),
    now: NOW,
  });
  const worker = state.workers.find(w => w.taskId === 'task-a');
  assert.equal(worker?.phase.kind, 'working', 'the wire phase applies verbatim');
  assert.equal(worker?.pendingQuestions.length, 1);
});

test('snapshot rows: terminal phases are never rewritten', () => {
  const state = reduce(emptyTimeline('s'), {
    type: 'attached',
    snapshot: snapshotWithWorkers([
      {
        taskId: 'task-a',
        phase: { kind: 'finished', status: 'completed' },
        activity: [],
        activityTruncated: false,
        pendingQuestions: [],
      },
    ]),
    now: NOW,
  });
  const worker = state.workers.find(w => w.taskId === 'task-a');
  assert.deepEqual(worker?.phase, { kind: 'finished', status: 'completed' }, 'terminal wins');
});

// Absent boundary: an attach snapshot of an old kernel (no
// beforeMessageId) must never place known old history rows inside the
// active turn — live evidence still applies.
test('snapshot without beforeMessageId never revives old orphan rows', () => {
  let state = withOrphanHistory(attached());
  state = reduce(state, {
    type: 'attached',
    snapshot: snapshotWithWorkers([], {
      turnId: 'turn-x',
      text: '另一个轮次',
      startedAtMs: NOW,
      stopRequested: false,
      partialMessages: [],
      // no beforeMessageId — the old-kernel shape
    }),
    now: NOW,
  });
  const cards = delegations(displayRows(state));
  assert.equal(cards.length, 1);
  if (cards[0].kind === 'delegation') {
    assert.equal(cards[0].tool.running, false, 'an unknown boundary proves nothing — the orphan stays 未记录结果');
  }
});

test('explicit boundary zero places resultless rows inside the turn', () => {
  let state = withOrphanHistory(attached());
  state = reduce(state, {
    type: 'attached',
    snapshot: snapshotWithWorkers([], {
      turnId: 'turn-x',
      text: '另一个轮次',
      startedAtMs: NOW,
      stopRequested: false,
      partialMessages: [],
      beforeMessageId: 0,
    }),
    now: NOW,
  });
  const cards = delegations(displayRows(state));
  if (cards[0].kind === 'delegation') {
    assert.equal(cards[0].tool.running, true, 'an explicit zero boundary means the turn began on empty history');
  }
});

// Stage-3 recheck r3: the ordering that actually happens — a live
// turn/started of an old kernel (NO boundary) consumed BEFORE the
// history page lands. An absent boundary must stay unknown: no guessing
// from the locally loaded window, so the later-arriving orphan row is
// never placed inside the turn.
test('live started without boundary, history after: orphan never runs', () => {
  let state = attached();
  // The old-kernel turn/started arrives first, history still empty.
  state = apply(state, [['turn/started', { turnId: 'turn-x', text: '另一个轮次', startedAtMs: NOW }]]);
  // The history page lands after: the orphan row of the finished turn.
  state = withOrphanHistory(state);
  const cards = delegations(displayRows(state));
  assert.equal(cards.length, 1);
  if (cards[0].kind === 'delegation') {
    assert.equal(cards[0].tool.running, false, 'an absent boundary is unknown — never a zero in disguise');
  }
});

test('same order with explicit zero boundary: rows beyond zero run', () => {
  let state = attached();
  state = apply(state, [['turn/started', { turnId: 'turn-x', text: '继续', startedAtMs: NOW, beforeMessageId: 0 }]]);
  state = withOrphanHistory(state);
  const cards = delegations(displayRows(state));
  if (cards[0].kind === 'delegation') {
    assert.equal(cards[0].tool.running, true, 'an explicit zero means the turn began on empty history');
  }
});

// Positive control: a turn WITHOUT any boundary still shows its own
// live tool evidence running — the live item never needed the boundary.
test('absent boundary does not hide live tool evidence of the turn', () => {
  let state = attached();
  state = apply(state, [
    ['turn/started', { turnId: 'turn-x', text: '委派', startedAtMs: NOW }],
    ['tool/proposed', {
      turnId: 'turn-x', step: 1, callId: 'call-live', toolName: 'work_agent',
      argumentsPreview: JSON.stringify({ task_id: 'task-live', prompt: 'live work' }),
      argumentsTruncated: false, taskId: 'task-live',
    }],
  ]);
  const cards = delegations(displayRows(state));
  assert.equal(cards.length, 1, 'the live row of the turn shows');
  if (cards[0].kind === 'delegation') {
    assert.equal(cards[0].tool.running, true, 'own live evidence runs regardless of the boundary');
  }
});

// Dreaming rounds (audit order.audit): a reconnect whose snapshot
// overlaps already-committed history must deduplicate the assistant
// text for SCHEDULED turns exactly like interactive ones — the input
// of a scheduled turn is a runtimeContinuation row, never a user row,
// so matching only 'user' never found it and the text rendered twice.
function reconnectState(origin: string): TimelineState {
  return reduce(emptyTimeline('s'), {
    type: 'attached',
    snapshot: snapshotWithWorkers([], {
      turnId: 'turn-r',
      text: origin === 'user_input' ? '审计输入' : '调度回合输入',
      startedAtMs: NOW,
      stopRequested: false,
      origin,
      beforeMessageId: 0,
      partialMessages: [
        { messageId: 'partial-1', kind: 'answer', text: 'answer-once', completed: true, sourceMessageId: 2 },
      ],
    }),
    now: NOW,
  });
}
function committedHistory(inputKind: string): never {
  return {
    type: 'history',
    mode: 'newest',
    page: {
      rows: [
        { kind: inputKind, messageId: 1, text: inputKind === 'user' ? '审计输入' : '调度回合输入' },
        { kind: 'assistantText', messageId: 2, text: 'answer-once' },
      ],
      firstMessageId: 1,
      lastMessageId: 2,
      hasMoreBefore: false,
      legacyFormat: false,
    },
  } as never;
}
const answerRows = (state: TimelineState) => displayRows(state).filter(r => r.kind === 'assistant' && r.text === 'answer-once');

test('snapshot+history overlap dedupes a completed assistant reply of an interactive turn', () => {
  let state = reconnectState('user_input');
  state = reduce(state, committedHistory('user'));
  assert.equal(answerRows(state).length, 1, 'one answer row, not the live duplicate plus history');
  assert.equal(answerRows(state)[0]?.key, 'm:2:1', 'the committed history row is what shows');
});

test('snapshot+history overlap dedupes a completed assistant reply of a scheduled turn', () => {
  let state = reconnectState('runtime_continuation');
  state = reduce(state, committedHistory('runtimeContinuation'));
  const rows = answerRows(state);
  assert.equal(rows.length, 1, 'scheduled origin dedupes exactly like interactive input');
  assert.equal(rows[0]?.key, 'm:2:1', 'the committed history row is what shows');
});

test('the scheduled input itself is not doubled either', () => {
  let state = reconnectState('runtime_continuation');
  state = reduce(state, committedHistory('runtimeContinuation'));
  const inputs = displayRows(state).filter(r => r.detail === '调度回合输入' || r.text === '调度回合输入');
  assert.equal(inputs.length, 1, 'the runtime continuation of history already represents the input');
});

test('an identical input of a NEW turn is never swallowed by the old turn boundary', () => {
  // Same text sent twice: the old committed exchange ends at message 1;
  // the new turn was claimed at beforeMessageId=1, so the old user row
  // is outside the new turn and the new input must show on its own.
  let state = reduce(emptyTimeline('s'), {
    type: 'attached',
    snapshot: snapshotWithWorkers([], {
      turnId: 'turn-again',
      text: '再说一遍',
      startedAtMs: NOW,
      stopRequested: false,
      origin: 'user_input',
      beforeMessageId: 1,
      partialMessages: [],
    }),
    now: NOW,
  });
  state = reduce(state, {
    type: 'history',
    mode: 'newest',
    page: {
      rows: [{ kind: 'user', messageId: 1, text: '再说一遍' }],
      firstMessageId: 1,
      lastMessageId: 1,
      hasMoreBefore: false,
      legacyFormat: false,
    },
  } as never);
  const users = displayRows(state).filter(r => r.kind === 'user');
  assert.equal(users.length, 2, 'the old committed input and the new live input are both there');
});

// Identity-based dedup (real wire shapes from the UDS probes): a
// completed partial whose sourceMessageId matches a committed row
// merges away regardless of paging; a STREAMING same-text message has
// no committed identity and must never be swallowed — two independent
// same-text assistant messages of one turn are two rows.
function streamState(origin: string, inputKind: string): TimelineState {
  let state = reduce(emptyTimeline('s'), {
    type: 'attached',
    snapshot: snapshotWithWorkers([], {
      turnId: 'turn-stream',
      text: '回合输入',
      startedAtMs: NOW,
      stopRequested: false,
      origin,
      beforeMessageId: 1,
      partialMessages: [
        // The committed commentary: completed, keyed to message 2.
        { messageId: 't:1:0', kind: 'commentary', text: 'same-text', completed: true, sourceMessageId: 2 },
        // The still-streaming answer with the SAME text — its own live
        // id, no source: a different exchange by construction.
        { messageId: 't:2:1', kind: 'answer', text: 'same-text' },
      ],
    }),
    now: NOW,
  });
  state = reduce(state, {
    type: 'history',
    mode: 'newest',
    page: {
      rows: [
        { kind: inputKind, messageId: 1, text: '回合输入' },
        { kind: 'thinking', messageId: 2, text: '...' },
        { kind: 'assistantText', messageId: 2, text: 'same-text' },
      ],
      firstMessageId: 1,
      lastMessageId: 2,
      hasMoreBefore: false,
      legacyFormat: false,
    },
  } as never);
  return state;
}
const sameTextRows = (state: TimelineState) =>
  displayRows(state).filter(r => (r.kind === 'assistant' || r.kind === 'thinking') && r.text === 'same-text');

test('two independent same-text assistant messages of one turn are two rows (interactive)', () => {
  const rows = sameTextRows(streamState('user_input', 'user'));
  assert.equal(rows.filter(r => r.kind === 'assistant').length, 2, 'committed commentary + streaming answer both show');
});

test('two independent same-text assistant messages of one turn are two rows (scheduled)', () => {
  const rows = sameTextRows(streamState('runtime_continuation', 'runtimeContinuation'));
  assert.equal(rows.filter(r => r.kind === 'assistant').length, 2, 'scheduled turns dedupe by the same identity rules');
});

test('a completed partial merges with its committed row even when the input paged out', () => {
  // The newest page no longer contains the turn's input (hasMoreBefore);
  // the committed answer IS in the page and the snapshot's partial keys
  // to it — exactly the paged-wire.json shape.
  let state = reduce(emptyTimeline('s'), {
    type: 'attached',
    snapshot: snapshotWithWorkers([], {
      turnId: 'turn-paged',
      text: '长回合输入',
      startedAtMs: NOW,
      stopRequested: false,
      origin: 'runtime_continuation',
      beforeMessageId: 0,
      partialMessages: [
        { messageId: 't:100:99', kind: 'commentary', text: 'persisted-page-99', completed: true, sourceMessageId: 101 },
      ],
    }),
    now: NOW,
  });
  state = reduce(state, {
    type: 'history',
    mode: 'newest',
    page: {
      rows: [{ kind: 'assistantText', messageId: 101, text: 'persisted-page-99' }],
      firstMessageId: 3,
      lastMessageId: 102,
      hasMoreBefore: true,
      legacyFormat: false,
    },
  } as never);
  const rows = displayRows(state).filter(r => r.text === 'persisted-page-99');
  assert.equal(rows.length, 1, 'identity survives paging — no input row needed');
  assert.equal(rows[0]?.key, 'm:101:1', 'the committed row is the one that shows');
});

test('an unkeyed streaming partial is never deduped by text even against the same-page history', () => {
  // A legacy/foreign snapshot without completed/sourceMessageId facts:
  // nothing may be matched away by text.
  let state = reduce(emptyTimeline('s'), {
    type: 'attached',
    snapshot: snapshotWithWorkers([], {
      turnId: 'turn-unkeyed',
      text: '审计输入',
      startedAtMs: NOW,
      stopRequested: false,
      origin: 'user_input',
      beforeMessageId: 1,
      partialMessages: [{ messageId: 't:1:0', kind: 'answer', text: 'audit-answer' }],
    }),
    now: NOW,
  });
  state = reduce(state, {
    type: 'history',
    mode: 'newest',
    page: {
      rows: [
        { kind: 'user', messageId: 2, text: '审计输入' },
        { kind: 'assistantText', messageId: 3, text: 'audit-answer' },
      ],
      firstMessageId: 2,
      lastMessageId: 3,
      hasMoreBefore: true,
      legacyFormat: false,
    },
  } as never);
  const rows = displayRows(state).filter(r => r.text === 'audit-answer');
  assert.equal(rows.length, 2, 'no identity, no merge — duplicates stay visible rather than swallowing an independent reply');
});

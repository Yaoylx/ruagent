// T10 (desktop side, plan model-retry-1128 §8): the REAL timeline reducer —
// a retrying model/status drops exactly the failed attempt's uncommitted
// rows while completed rows stay, and a snapshot carrying `retry` hydrates
// the retrying status for the countdown. Run:
//   node scripts/test-delegation.mjs tests/retry_rows_tests.ts
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { reduce, emptyTimeline, type TimelineState, type SessionEventNotification } from '../src/store/timeline/index';
import type { Snapshot } from '../src/protocol/generated/Snapshot';

const NOW = 1700000000000;

function ev(seq: number, kind: string, payload: unknown): SessionEventNotification {
  return { sessionId: 's', epoch: 'e', seq, kind, payload } as SessionEventNotification;
}

function attached(): TimelineState {
  return { ...emptyTimeline('s'), epoch: 'e', attached: true };
}

function apply(state: TimelineState, events: Array<[number, string, unknown]>): TimelineState {
  return events.reduce(
    (next, [seq, kind, payload]) => reduce(next, { type: 'event', event: ev(seq, kind, payload), now: NOW }),
    state,
  );
}

function ephemeral(kind: string, payload: unknown, afterSeq: number): SessionEventNotification {
  return { sessionId: 's', epoch: 'e', afterSeq, kind, payload } as SessionEventNotification;
}

test('retrying drops uncommitted rows and keeps completed ones', () => {
  let state = attached();
  // Durable turn, then ephemeral deltas and one completion.
  state = apply(state, [[1, 'turn/started', { turnId: 't1', text: 'hi', startedAtMs: NOW }]]);
  state = reduce(state, { type: 'event', event: ephemeral('message/completed', {
    messageId: 'run:1:1:0', kind: 'answer', text: 'committed earlier', sourceMessageId: 3,
  }, 1), now: NOW });
  state = reduce(state, { type: 'event', event: ephemeral('message/delta', {
    messageId: 'run:1:1:1', kind: 'answer', delta: 'half',
  }, 1), now: NOW });
  state = reduce(state, { type: 'event', event: ephemeral('message/delta', {
    messageId: 'run:1:1:2', kind: 'answer', delta: 'frag',
  }, 1), now: NOW });
  const before = state.activeTurn!.items.filter(i => i.kind === 'message');
  assert.equal(before.length, 3);
  // The retrying status names rows 1 and 2 for discarding.
  state = reduce(state, { type: 'event', event: ephemeral('model/status', {
    status: {
      state: 'retrying', attempt: 2, maxAttempts: 8, delayMs: 5000,
      deadlineMs: NOW + 5000, reason: 'transport',
      discardIds: ['run:1:1:1', 'run:1:1:2'],
    },
  }, 1), now: NOW });
  const after = state.activeTurn!.items.filter(i => i.kind === 'message');
  assert.equal(after.length, 1, 'only the completed row survives');
  assert.equal((after[0] as { text: string }).text, 'committed earlier');
  assert.equal((after[0] as { complete: boolean }).complete, true);
  assert.equal(state.modelStatus?.state, 'retrying');
  // A later status ends the retry wait — it never sticks.
  state = reduce(state, { type: 'event', event: ephemeral('model/status', {
    status: { state: 'waiting', elapsedSecs: 0 },
  }, 1), now: NOW });
  assert.equal(state.modelStatus?.state, 'waiting');
});

test('a snapshot carrying retry hydrates the retrying status', () => {
  const snapshot = {
    session: { id: 's', title: 't', status: 'active', projectKey: 'k', root: '/tmp/x' },
    status: 'running',
    model: { providerId: 'p', modelId: 'm', api: 'responses' },
    activeTurn: {
      turnId: 't1', text: 'hi', startedAtMs: NOW, stopRequested: false, // The failed attempt's rows are already absent — nothing to drop.
      partialMessages: [
        { messageId: 'run:1:1:0', kind: 'answer', text: 'committed earlier', completed: true, sourceMessageId: 3 },
      ],
      retry: { attempt: 2, maxAttempts: 8, delayMs: 5000, deadlineMs: NOW + 5000, reason: 'serverError' },
    },
    workers: [],
    workingState: { updatedAtMs: null, text: '' },
    epoch: 'e',
    seq: 5,
  } as unknown as Snapshot;
  const state = reduce(emptyTimeline('s'), { type: 'attached', snapshot, now: NOW });
  assert.equal(state.modelStatus?.state, 'retrying', 'the retry wait survives re-attach');
  if (state.modelStatus?.state === 'retrying') {
    assert.equal(state.modelStatus.deadlineMs, NOW + 5000);
    assert.equal(state.modelStatus.discardIds.length, 0, 'nothing to discard from the snapshot');
  }
  assert.equal(state.activeTurn!.items.length, 1, 'only the committed row is hydrated');
});

// The shared worker-phase transition table, replayed against the same
// fixture the Rust and Swift clients consume:
// ../mobile/fixtures/wire/worker-phase-sequences.json. Every case feeds
// the wire SessionEvents through the production reduce() path and
// asserts (phase, waiting, pending request ids) after EACH event.
// Run: node scripts/test-delegation.mjs tests/worker_phase.test.ts
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { reduce, emptyTimeline, workerWaiting, workerStateLabel, questionKey, type TimelineState, type SessionEventNotification } from '../src/store/timeline/index';

const NOW = 1700000000000;
const fixture = JSON.parse(
  readFileSync(join(process.cwd(), '../mobile/fixtures/wire/worker-phase-sequences.json'), 'utf8'),
) as Array<{
  name: string;
  events: Array<{ kind: string; payload: Record<string, unknown> }>;
  expected: Array<{ taskId: string; phase: string | { finished: string }; waiting: boolean; pendingRequestIds: string[]; timedRequestIds: string[] }>;
}>;

function phaseText(phase: { kind: string; status?: string }): string | { finished: string } {
  if (phase.kind === 'finished') return { finished: phase.status === 'needsReview' ? 'needs_review' : (phase.status as string) };
  return phase.kind;
}

test('worker phase sequences match the shared fixture', () => {
  assert.ok(fixture.length >= 7, 'the shared table keeps its seven pinned cases');
  for (const fixtureCase of fixture) {
    // Attached truthfully: the reducer only accepts events onto an
    // attached timeline whose epoch matches.
    let state: TimelineState = { ...emptyTimeline('s'), attached: true, epoch: 'e' };
    let seq = 0;
    fixtureCase.events.forEach((event, index) => {
      seq += 1;
      state = reduce(state, {
        type: 'event',
        event: { sessionId: 's', epoch: 'e', seq, kind: event.kind, payload: event.payload } as SessionEventNotification,
        now: NOW,
      });
      const want = fixtureCase.expected[index]!;
      const worker = state.workers.findLast(w => w.taskId === want.taskId);
      assert.ok(worker, `${fixtureCase.name} step ${index}: the row exists`);
      assert.deepEqual(
        phaseText(worker!.phase),
        want.phase,
        `${fixtureCase.name} step ${index}: phase`,
      );
      // The waiting fact comes from the REAL exported derivation —
      // the same function the display uses — never re-derived in the test.
      assert.equal(workerWaiting(worker!), want.waiting, `${fixtureCase.name} step ${index}: waiting`);
      // The display function agrees: waiting rows never read as their
      // running words, and non-waiting rows never read as waiting.
      const label = workerStateLabel(worker!);
      assert.equal(
        label === "等你回答",
        want.waiting,
        `${fixtureCase.name} step ${index}: label ${label}`,
      );
      assert.deepEqual(
        worker!.pendingQuestions.map(question => question.requestId),
        want.pendingRequestIds,
        `${fixtureCase.name} step ${index}: pending ids`,
      );
      // The timing clock: exactly the fixture's timed ids — an answer
      // of another generation must not erase the live clock, and a
      // rejected request must never start one.
      const timed = Object.keys(state.questionSince)
        .filter(key => key.startsWith(`${want.taskId} `))
        .map(key => key.slice(`${want.taskId} `.length))
        .sort();
      assert.deepEqual(
        timed,
        [...want.timedRequestIds].sort(),
        `${fixtureCase.name} step ${index}: timed ids`,
      );
    });
  }
});

/// Pure undo two-step confirmation logic. Node 26 type stripping runs it
/// directly (node --test tests/undoConfirm.test.ts); the vite SSR runner
/// works too (node scripts/test-delegation.mjs tests/undoConfirm.test.ts).
import assert from 'node:assert/strict';
import type { UndoOffer } from '../src/protocol/generated/UndoOffer';
import { undoConfirming, undoConfirmStep, type UndoConfirmStep } from '../src/ui/transcript/undoConfirm.ts';

function offer(turnId: string): UndoOffer {
  return { turnId, verdict: { state: 'available' } };
}

function refused(turnId: string): UndoOffer {
  return { turnId, verdict: { state: 'refused', reason: 'completed', message: 'x' } as never };
}

/// Simulates the component: `pending` is the useState slot, `submissions`
/// is what the RPC layer would have received. `click` is exactly the
/// handler's logic with the live offer passed in as the store read.
function simulate() {
  let pending: UndoOffer | null = null;
  const submissions: string[] = [];
  const click = (liveOffer: UndoOffer | null | undefined) => {
    const step: UndoConfirmStep = undoConfirmStep(pending, liveOffer);
    switch (step.action) {
      case 'none':
        pending = null;
        return;
      case 'arm':
        pending = step.pending;
        return;
      case 'submit':
        pending = null;
        submissions.push(step.targetTurnId);
        return;
    }
  };
  return {
    click,
    submissions,
    get pending() {
      return pending;
    },
  };
}

// The review race: the user confirmed A, the offer became B before any
// effect could run, and the second click arrives on the NEW render.
{
  const sim = simulate();
  const a = offer('run:1');
  sim.click(a);
  assert.equal(sim.pending, a, 'first click arms A');
  const b = offer('run:2');
  // No effect ran; the very next click sees the live offer B.
  sim.click(b);
  assert.deepEqual(sim.submissions, [], 'the race click must send no RPC');
  assert.equal(sim.pending, b, 'the race click is only B’s first confirm');
  sim.click(b);
  assert.deepEqual(sim.submissions, ['run:2'], 'only the second click on B submits, and only B');
}

// The offer disappearing and reappearing must never inherit the old arm,
// even when the reappeared offer carries the same turnId string.
{
  const sim = simulate();
  const a = offer('run:1');
  sim.click(a);
  assert.equal(sim.pending, a);
  // Gone: a click while nothing is offered invalidates everything.
  sim.click(null);
  assert.equal(sim.pending, null, 'a click with no live offer clears the arm');
  // Re-arm and disappear WITHOUT an intervening click: the reappeared
  // offer is a new object, identity binding still refuses the carry-over.
  sim.click(a);
  assert.equal(sim.pending, a);
  const a2 = offer('run:1');
  assert.notEqual(a2, a, 'store updates rebuild the offer object');
  sim.click(a2);
  assert.deepEqual(sim.submissions, [], 'same-id reappearance is a new first confirm, no RPC');
  assert.equal(sim.pending, a2);
  sim.click(a2);
  assert.deepEqual(sim.submissions, ['run:1'], 'only the second click on the reappeared offer submits');
}

// A refused verdict invalidates the arm: the button is not even rendered
// then, and a stale pending must never submit against it.
{
  const sim = simulate();
  const a = offer('run:1');
  sim.click(a);
  sim.click(refused('run:1'));
  assert.deepEqual(sim.submissions, [], 'a refusal never submits');
  assert.equal(sim.pending, null, 'a refusal clears the arm');
}

// The plain happy path: two clicks on the unchanged object submit once,
// pinned to that object’s own id.
{
  const sim = simulate();
  const a = offer('run:7');
  sim.click(a);
  assert.equal(undoConfirming(sim.pending, a), true, 'confirm label only while armed object is live');
  assert.equal(undoConfirming(sim.pending, offer('run:7')), false, 'a rebuilt object already disarms the label');
  sim.click(a);
  assert.deepEqual(sim.submissions, ['run:7']);
  assert.equal(sim.pending, null, 'the arm is spent after submit');
  // A third click starts over: no double undo.
  sim.click(a);
  assert.deepEqual(sim.submissions, ['run:7'], 'after a spent arm the next click only re-arms');
}

console.log('undoConfirm: all scenarios passed');

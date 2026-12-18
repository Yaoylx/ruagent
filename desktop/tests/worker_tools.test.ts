// §4.10 cancelled shared sample: mobile/fixtures/wire/worker-tools.json
// carries the real worker/tool close vocabulary — a cancelled terminal
// and a completed control. The production reducer consumes the events
// verbatim, then the production workerRows projects the rows: cancelled
// must render as outcome 'stopped' with running === false, and a
// completed close must never read as stopped. The cancelled status is
// a WorkerTool outcome — it never touches the task status vocabulary.
// Run: node scripts/test-delegation.mjs tests/worker_tools.test.ts
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import { reduce, emptyTimeline, type TimelineState, type SessionEventNotification } from '../src/store/timeline/index';
import { workerRows } from '../src/store/timeline/rows';

const NOW = 1700000000000;
const fixture = JSON.parse(
  readFileSync(join(process.cwd(), '../mobile/fixtures/wire/worker-tools.json'), 'utf8'),
) as Array<{
  name: string;
  events: Array<{ kind: string; payload: Record<string, unknown> }>;
  expect: { toolId: string; status: string; terminal: boolean; outcome: string | null; running: boolean };
}>;

test('worker tool samples project through production workerRows', () => {
  for (const fixtureCase of fixture) {
    let state: TimelineState = { ...emptyTimeline('s'), attached: true, epoch: 'e' };
    let seq = 0;
    for (const event of fixtureCase.events) {
      seq += 1;
      state = reduce(state, {
        type: 'event',
        event: { sessionId: 's', epoch: 'e', seq, kind: event.kind, payload: event.payload } as SessionEventNotification,
        now: NOW,
      });
    }
    const taskId = (fixtureCase.events[0]!.payload as { taskId: string }).taskId;
    const worker = state.workers.find(w => w.taskId === taskId);
    assert.ok(worker, `${fixtureCase.name}: the worker row exists`);
    // The task itself stays live: a tool close is not a task status.
    assert.notEqual(worker!.phase.kind, 'finished', `${fixtureCase.name}: the task is not finished by a tool close`);
    const rows = workerRows(worker!);
    const row = rows.find(
      r => r.kind === 'tool' && r.tool.callId === fixtureCase.expect.toolId,
    );
    assert.ok(row && row.kind === 'tool', `${fixtureCase.name}: the tool row exists`);
    const tool = (row as Extract<typeof row, { kind: 'tool' }>).tool;
    assert.equal(
      tool.outcome ?? null,
      fixtureCase.expect.outcome,
      `${fixtureCase.name}: the close projects as the shared outcome`,
    );
    assert.equal(
      tool.running,
      fixtureCase.expect.running,
      `${fixtureCase.name}: a closed tool never runs`,
    );
  }
});

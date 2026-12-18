// Pure context render-input tests. Node 26 type stripping runs it directly:
//   node --test tests/render_inputs.test.ts
import test from 'node:test';
import assert from 'node:assert/strict';
import { occupancyShare, percent } from '../src/ui/inspector/context_render.ts';

// The capsule's 占用 is the panel's 输入预测 share: estimate over capacity.
test('occupancyShare is estimate divided by capacity', () => {
  assert.equal(occupancyShare({ estimate: 64000, capacity: 128000 }), 0.5);
  assert.equal(occupancyShare({ estimate: 128000, capacity: 128000 }), 1);
});

test('occupancyShare is undefined without budget data', () => {
  assert.equal(occupancyShare(undefined), undefined);
  assert.equal(occupancyShare({}), undefined);
  assert.equal(occupancyShare({ estimate: 100 }), undefined);
  assert.equal(occupancyShare({ capacity: 100 }), undefined);
});

test('occupancyShare never divides by a zero capacity', () => {
  assert.equal(occupancyShare({ estimate: 100, capacity: 0 }), undefined);
});

test('occupancyShare rejects non-finite or negative inputs', () => {
  assert.equal(occupancyShare({ estimate: NaN, capacity: 100 }), undefined);
  assert.equal(occupancyShare({ estimate: 100, capacity: NaN }), undefined);
  assert.equal(occupancyShare({ estimate: -5, capacity: 100 }), undefined);
});

test('percent formatter guards non-finite values', () => {
  assert.equal(percent(undefined), '—');
  assert.equal(percent(NaN), '—');
  assert.equal(percent(0), '0.00%');
});

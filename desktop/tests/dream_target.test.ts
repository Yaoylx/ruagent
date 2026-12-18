// Pure-function coverage of the dreaming page's two decisions (plan §7.6):
// which project the page targets, and what the strategy radiogroup shows
// — including B's reliable / unreliable / unselectable states.
// Run: node scripts/test-delegation.mjs tests/dream_target.test.ts
import test from 'node:test';
import assert from 'node:assert/strict';
import { dreamBranchState, dreamStrategyOptions, resolveDreamTarget } from '../src/kernel/dreaming.ts';

const NONE = { kind: 'none' } as const;
const at = (over: Partial<Parameters<typeof resolveDreamTarget>[0]>) =>
  resolveDreamTarget({ selection: NONE, registeredKeys: [], ...over });

test('zero projects: none — the page offers 选择项目目录', () => {
  assert.deepEqual(at({}), { kind: 'none' });
  assert.deepEqual(at({ manualKey: 'p1' }), { kind: 'none' }, 'a stale manual pick cannot invent a project');
});

test('exactly one project is used without picking', () => {
  assert.deepEqual(at({ registeredKeys: ['p1'] }), { kind: 'project', projectKey: 'p1' });
});

test('several projects, nothing selected: in-page pick', () => {
  const result = at({ registeredKeys: ['p1', 'p2'] });
  assert.equal(result.kind, 'pick');
  assert.deepEqual((result as { projectKeys: string[] }).projectKeys, ['p1', 'p2']);
});

test('several projects: the picker selection wins', () => {
  assert.deepEqual(at({ registeredKeys: ['p1', 'p2'], manualKey: 'p2' }), { kind: 'project', projectKey: 'p2' });
});

test('a selected session of a registered project targets that project', () => {
  assert.deepEqual(at({ selection: { kind: 'session', projectKey: 'p2' }, registeredKeys: ['p1', 'p2'] }), {
    kind: 'project',
    projectKey: 'p2',
  });
});

test('an explicit in-page pick wins over the implicit selection — otherwise the picker could never switch back', () => {
  assert.deepEqual(
    at({ selection: { kind: 'session', projectKey: 'p2' }, registeredKeys: ['p1', 'p2'], manualKey: 'p1' }),
    { kind: 'project', projectKey: 'p1' },
  );
});

test('a new-session draft of a registered project still targets it', () => {
  assert.deepEqual(at({ selection: { kind: 'new', projectKey: 'p1' }, registeredKeys: ['p1'] }), {
    kind: 'project',
    projectKey: 'p1',
  });
});

test('a draft folder that is not a project yet asks for the first message', () => {
  assert.deepEqual(at({ selection: { kind: 'new', projectKey: 'draft1' }, registeredKeys: ['p1'] }), { kind: 'draft' });
  assert.deepEqual(at({ selection: { kind: 'session', projectKey: 'draft1' }, registeredKeys: [] }), { kind: 'draft' });
});

test('viewing the dream session returns to the recorded source project', () => {
  assert.deepEqual(
    at({
      selection: { kind: 'session', projectKey: 'dreaming-key' },
      registeredKeys: ['p1', 'p2'],
      dreamingKey: 'dreaming-key',
      dreamSourceKey: 'p2',
    }),
    { kind: 'project', projectKey: 'p2' },
  );
});

test('the dream session without a recorded source falls through to picking', () => {
  assert.equal(
    at({ selection: { kind: 'session', projectKey: 'dreaming-key' }, registeredKeys: ['p1', 'p2'], dreamingKey: 'dreaming-key' }).kind,
    'pick',
  );
});

test('unconfigured: 关闭 checked with the 建议选 A hint', () => {
  const { checked, options } = dreamStrategyOptions({ configured: false, strategy: 'off' });
  assert.equal(checked, 'off');
  assert.equal(options.length, 3);
  assert.match(options[0]!.label, /建议选 A/);
  assert.equal(options[1]!.label, 'A 随手记有变化时');
});

test('configured A: 关闭 loses the hint and A is checked', () => {
  const { checked, options } = dreamStrategyOptions({ configured: true, strategy: 'notes' });
  assert.equal(checked, 'notes');
  assert.equal(options[0]!.label, '关闭');
});

test('B reliable: the branch name is in the label, selectable', () => {
  const state = dreamBranchState({
    branchCandidates: { candidates: ['refs/heads/main'], reliable: true },
  });
  assert.deepEqual(state, { kind: 'reliable', ref: 'refs/heads/main', candidates: ['refs/heads/main'] });
  const { options } = dreamStrategyOptions({
    configured: false,
    strategy: 'off',
    branchCandidates: { candidates: ['refs/heads/main'], reliable: true },
  });
  assert.match(options[2]!.label, /main/);
  assert.equal(options[2]!.disabledReason, undefined);
});

test('B unreliable: no preselection, the dropdown lists every candidate', () => {
  const state = dreamBranchState({
    branchCandidates: { candidates: ['refs/heads/main', 'refs/heads/archive/x'], reliable: false },
  });
  assert.equal(state.kind, 'unreliable');
  assert.deepEqual((state as { candidates: string[] }).candidates, ['refs/heads/main', 'refs/heads/archive/x']);
  const { options } = dreamStrategyOptions({
    configured: false,
    strategy: 'off',
    branchCandidates: { candidates: ['refs/heads/main', 'refs/heads/archive/x'], reliable: false },
  });
  // No branch name is claimed in the label — nothing is preselected.
  assert.doesNotMatch(options[2]!.label, /main|archive/);
  assert.equal(options[2]!.disabledReason, undefined, 'still selectable once a branch is confirmed');
});

test('B unselectable: no candidates at all (non-Git), disabled with the reason', () => {
  assert.deepEqual(dreamBranchState({}), { kind: 'unavailable' });
  const { options } = dreamStrategyOptions({ configured: false, strategy: 'off' });
  assert.match(options[2]!.disabledReason ?? '', /不是 Git 仓库/);
});

test('B on a Git repository with no branches: disabled with its own reason', () => {
  assert.deepEqual(dreamBranchState({ branchCandidates: { candidates: [], reliable: false } }), { kind: 'empty' });
  const { options } = dreamStrategyOptions({ configured: false, strategy: 'off', branchCandidates: { candidates: [], reliable: false } });
  assert.match(options[2]!.disabledReason ?? '', /还没有任何分支/);
});

test('B already configured: the label names the bound branch even when unreliable', () => {
  const { checked, options } = dreamStrategyOptions({
    configured: true,
    strategy: 'notes_and_branch',
    branch: 'refs/heads/main',
    branchCandidates: { candidates: ['refs/heads/main', 'refs/heads/dev'], reliable: false },
  });
  assert.equal(checked, 'notes_and_branch');
  assert.match(options[2]!.label, /main/);
});

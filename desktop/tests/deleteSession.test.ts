/// Delete-notice mapping of `deleteSession` (src/kernel/actions.ts):
/// the retained-branch command must be runnable as copied — the real
/// project root, POSIX single-quoted, the exact branch ref and tip oid —
/// and must be absent when the tip or root is unknown. A leftover outcome
/// reports the leftover path and never invents a command. ALL facts of
/// one outcome surface together: a retained branch, a leftover and
/// warnings can coexist and none may be dropped.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { deleteNoticesOf } from '../src/kernel/deleteNotice.ts';

const branch = (over: Record<string, unknown> = {}) => ({
  // The kernel reports the FULL ref name (refs/heads/ruagent/<sid>);
  // `update-ref` requires it — a bare short name is not a valid ref here.
  name: 'refs/heads/ruagent/aaaa-bbbb',
  tip: '0123456789abcdef0123456789abcdef01234567',
  reason: '分支未合入主干',
  ...(over as object),
});

test('retained branch: command quotes the project root and binds tip', () => {
  const notices = deleteNoticesOf(
    { deleted: true, leftover: null, warnings: [], retainedBranch: branch() } as never,
    '/Users/cx/projects/my app',
  );
  assert.equal(notices.length, 1);
  assert.equal(notices[0].kind, 'retainedBranch');
  assert.equal(
    notices[0].command,
    "git -C '/Users/cx/projects/my app' update-ref --no-deref -d refs/heads/ruagent/aaaa-bbbb 0123456789abcdef0123456789abcdef01234567",
  );
});

test('retained branch: single quotes inside the root are escaped', () => {
  const notices = deleteNoticesOf(
    { deleted: true, leftover: null, warnings: [], retainedBranch: branch() } as never,
    "/Users/cx/o'hara",
  );
  assert.equal(
    notices[0].command,
    "git -C '/Users/cx/o'\\''hara' update-ref --no-deref -d refs/heads/ruagent/aaaa-bbbb 0123456789abcdef0123456789abcdef01234567",
  );
});

test('retained branch: no command when the tip is unknown', () => {
  const notices = deleteNoticesOf(
    { deleted: true, leftover: null, warnings: [], retainedBranch: branch({ tip: null }) } as never,
    '/Users/cx/projects/x',
  );
  assert.equal(notices[0].kind, 'retainedBranch');
  assert.equal(notices[0].command, undefined);
  assert.match(notices[0].text, /未知/);
});

test('retained branch: no command when the project root is unknown', () => {
  const notices = deleteNoticesOf(
    { deleted: true, leftover: null, warnings: [], retainedBranch: branch() } as never,
    undefined,
  );
  assert.equal(notices[0].command, undefined);
});

test('leftover: the leftover path is reported, no command invented', () => {
  const notices = deleteNoticesOf(
    {
      deleted: true,
      leftover: '/home/user/.ruagent/projects/key/.deleted-x-y',
      warnings: [],
      retainedBranch: null,
    } as never,
    '/root',
  );
  assert.equal(notices.length, 1);
  assert.equal(notices[0].kind, 'leftover');
  assert.match(notices[0].text, /\.deleted-x-y/);
  assert.equal(notices[0].command, undefined);
});

test('retained branch AND leftover AND warnings all surface together', () => {
  // The kernel can produce exactly this combination: the conditional
  // branch delete was refused while the trash sweep also failed and the
  // upstream config section could not be removed. Dropping any one of
  // them would hide work the user must do.
  const notices = deleteNoticesOf(
    {
      deleted: true,
      leftover: '/home/user/.ruagent/projects/key/.deleted-x-y',
      warnings: ['upstream 配置段未能移除'],
      retainedBranch: branch(),
    } as never,
    '/root',
  );
  assert.deepEqual(
    notices.map(n => n.kind),
    ['retainedBranch', 'leftover', 'warning'],
  );
  assert.match(notices[1].text, /\.deleted-x-y/);
  assert.match(notices[2].text, /upstream/);
  assert.match(notices[2].text, /^警告：/);
});

test('warnings alone still surface', () => {
  const notices = deleteNoticesOf(
    { deleted: true, leftover: null, warnings: ['sweep incomplete'], retainedBranch: null } as never,
    '/root',
  );
  assert.equal(notices.length, 1);
  assert.equal(notices[0].kind, 'warning');
});

test('clean outcome leaves no notice', () => {
  const notices = deleteNoticesOf(
    { deleted: true, leftover: null, warnings: [], retainedBranch: null } as never,
    '/root',
  );
  assert.equal(notices.length, 0);
});

test('cancelled or missing result leaves no notice', () => {
  assert.equal(deleteNoticesOf(undefined, '/root').length, 0);
});

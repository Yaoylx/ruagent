// Regression for describeError: stable protocol error codes resolve to
// accurate Chinese explanations, the kernel's original message is always
// preserved verbatim, unknown codes pass through raw, and exotic codes can
// never hit Object.prototype. Migrated from the l10n-era test with the
// translation layer removed — the expectations are the same zh-Hans text,
// now produced by plain string literals.
// Run through the SSR bundler (client.ts uses extensionless imports that
// plain node cannot resolve): node scripts/test-delegation.mjs tests/describe_error.test.ts
import test from 'node:test';
import assert from 'node:assert/strict';

const { describeError, KernelError } = await import('../src/kernel/client.ts');

const CODES = [
  'NOT_INITIALIZED','PROTOCOL_MISMATCH','NOT_AUTHORIZED','DEVICE_REVOKED',
  'GRANT_STALE','TURN_MISMATCH','DRAINING','SESSION_OWNED','SESSION_NOT_HOSTED',
  'SESSION_NOT_ATTACHED','TURN_RUNNING','NOT_RUNNING','UNDO_REFUSED',
  'CONFIRMATION_REQUIRED','WORKER_NOT_ACTIVE','WORKER_GENERATION_CHANGED',
  'INVALID_PATH','LIMIT_EXCEEDED','KERNEL_ERROR',
];

function makeRpcError(code: string, message: string) {
  return { code: -32000, message, data: { code } };
}

test('direct service invoke errors preserve the native refusal message', () => {
  const message = '后台仍有 1 个 worker 活动中，未执行更新';
  assert.equal(describeError({ code: -32000, message, data: { code: 'SERVICE_ERROR' } }), message);
  assert.equal(describeError({ message: '  签名检查失败\n请重新登记  ' }), '  签名检查失败\n请重新登记  ');
  for (const message of ['', '  ', 1, null]) {
    assert.equal(describeError({ message }), '[object Object]');
  }
  assert.equal(describeError(new Error('本地错误')), '本地错误');
  assert.equal(describeError('原始错误'), '原始错误');
});

test('every protocol ErrorCode gets an accurate Chinese explanation with the original message verbatim', () => {
  for (const code of CODES) {
    const err = new KernelError('x', makeRpcError(code, 'server original text'));
    const out = describeError(err);
    assert.ok(out.includes(code), `${code} shows the stable code`);
    assert.ok(out.includes('server original text'), `${code} preserves the server message verbatim`);
    assert.ok(out.includes('错误码：'), `${code} carries the Chinese explanation`);
  }
  const check = (code: string, fragment: string) => {
    const out = describeError(new KernelError('x', makeRpcError(code, 'm')));
    assert.ok(out.includes(fragment), `${code} should explain: ${fragment} — got: ${out}`);
  };
  check('LIMIT_EXCEEDED', '超出限制');
  check('NOT_AUTHORIZED', '未授权');
  check('UNDO_REFUSED', '撤回被拒绝');
  check('TURN_MISMATCH', '目标操作已变化');
  check('WORKER_NOT_ACTIVE', 'worker 不在活跃状态');
  check('KERNEL_ERROR', '操作失败');
  check('CONFIRMATION_REQUIRED', '操作需要确认');
  assert.ok(!describeError(new KernelError('x', makeRpcError('UNDO_REFUSED', 'm'))).includes('目标回合已结束'));
  assert.ok(!describeError(new KernelError('x', makeRpcError('LIMIT_EXCEEDED', 'm'))).includes('步数上限'));
});

test('unknown code keeps original message untranslated, code shown raw', () => {
  const out = describeError(new KernelError('x', makeRpcError('FUTURE_CODE', '服务器原文 with formatting\nline2')));
  assert.equal(out, 'FUTURE_CODE：服务器原文 with formatting\nline2');
});

test('exotic code equal to Object.prototype property cannot poison lookup', () => {
  for (const exotic of ['constructor', 'toString', 'hasOwnProperty', '__proto__']) {
    const out = describeError(new KernelError('x', makeRpcError(exotic, 'orig')));
    assert.ok(out.includes('orig'), `${exotic} passthrough`);
    assert.ok(!out.includes('function') && !out.includes('[object'), `${exotic} must not hit Object.prototype: ${out}`);
  }
});

test('KERNEL_ERROR and free text never re-translated', () => {
  const out = describeError(new KernelError('x', makeRpcError('KERNEL_ERROR', 'the operation failed with 细节')));
  assert.ok(out.includes('the operation failed with 细节'));
  assert.ok(out.includes('操作失败'));
});

test('server text containing template/format syntax passes through describeError verbatim', () => {
  // the kernel's original message is data: placeholder-looking tokens,
  // format specifiers and nested-key syntax in it are never re-interpolated.
  const hostile = '{{v0}} %s $t(撤销) 100%\nline2';
  const out = describeError(new KernelError('x', makeRpcError('KERNEL_ERROR', hostile)));
  assert.ok(out.includes(hostile), `hostile server text verbatim: ${out}`);
});

test('compression notice through the real reducer keeps percent signs and decimals exact', async () => {
  // production path: events.ts compressionRequired notice — the literal
  // carries a percent sign right after the interpolated value.
  const { reduce, emptyTimeline } = await import('../src/store/timeline/index.ts');
  const state = { ...emptyTimeline('s'), epoch: 'e', attached: true };
  const next = reduce(state, { type: 'event', now: 0, event: {
    sessionId: 's', epoch: 'e', afterSeq: 0, kind: 'model/status',
    payload: { status: { state: 'compressionRequired', occupancy: 0.923 } },
  } as never });
  const notices = (next as { notices?: { text: string }[] }).notices ?? [];
  const hit = notices.find(n => n.text.includes('上下文占用'));
  assert.ok(hit, `compression notice present: ${JSON.stringify(notices)}`);
  assert.equal(hit!.text, '上下文占用 92.3%，超过 90%，先压缩');
});

import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { mkdir, writeFile, readFile, readdir } from 'node:fs/promises';
import { resolve, join, dirname } from 'node:path';
import { parseArgs } from 'node:util';
import { JsonProcess } from './json-process.mjs';

const { values } = parseArgs({ options: {
  'kill-adapter': { type: 'boolean', default: false }, binary: { type: 'string' }, build: { type: 'string' }, pi: { type: 'string' }, out: { type: 'string' },
} });
for (const key of ['binary', 'build', 'pi', 'out']) assert(values[key], `--${key} is required`);
const root = resolve(values.out);
await mkdir(dirname(root), { recursive: true });
await mkdir(root);
const cwd = join(root, 'project');
const agent = join(root, 'agent');
const home = join(root, 'ruagent');
await mkdir(join(cwd, '.pi/extensions'), { recursive: true });
await mkdir(join(agent, 'sessions'), { recursive: true });
await mkdir(home);
const env = { ...process.env, RUAGENT_HOME: home, PI_CODING_AGENT_DIR: agent, XAI_API_KEY: 'probe-unused-no-network' };
await writeFile(join(agent, 'settings.json'), JSON.stringify({ quietStartup: true, defaultProjectTrust: 'always', defaultProvider: 'xai', defaultModel: 'grok-4.3' }));
await writeFile(join(cwd, '.pi/extensions/hold.ts'), `import {writeFileSync,existsSync,readFileSync} from 'node:fs'; import {join} from 'node:path';
export default function(pi) { pi.registerCommand('hold', { handler: async (_, ctx) => {
 const count=join(ctx.cwd,'dispatch-count'); writeFileSync(count,String((existsSync(count)?Number(readFileSync(count,'utf8')):0)+1));
 await pi.exec('/bin/sh',['-c','echo $$ > hold.pid; sleep 30']);
}}); }
`);
const toml = value => JSON.stringify(value);
await writeFile(join(home, 'config.toml'), `defaultProvider = "test"
defaultModel = "unused"
[providers.test]
baseUrl = "https://example.invalid"
api = "anthropic_messages"
apiKey = "unused-no-request"
[[providers.test.models]]
id = "unused"
name = "unused"
contextWindow = 10000
maxInputTokens = 8000
maxOutputTokens = 1000
[workers]
defaultProfile = "pi"
[workers.profiles.pi]
backend = "pi"
buildManifest = ${toml(resolve(values.build))}
piCommand = ${toml(resolve(values.pi))}
[workers.profiles.pi.env]
PI_CODING_AGENT_DIR = ${toml(agent)}
`);
function start(command, args) {
  const child = spawn(command, args, { cwd, env, detached: true, stdio: ['ignore', 'pipe', 'pipe'] });
  let stdout = '', stderr = '';
  child.stdout.on('data', bytes => { stdout += String(bytes); });
  child.stderr.on('data', bytes => { stderr += String(bytes); });
  const completion = new Promise((resolve, reject) => {
    child.once('error', reject);
    child.once('exit', (code, signal) => resolve({ code, signal, stdout, stderr }));
  });
  return { child, completion };
}
async function invoke(args) {
  const proc = start(resolve(values.binary), args);
  const timer = setTimeout(() => { try { process.kill(-proc.child.pid, 'SIGKILL'); } catch {} }, 30_000);
  try {
    const result = await proc.completion;
    assert.equal(result.code, 0, result.stderr);
    return JSON.parse(result.stdout.trim());
  } finally { clearTimeout(timer); }
}
async function until(read, timeout = 15_000) {
  const deadline = Date.now() + timeout;
  let error;
  while (Date.now() < deadline) {
    try { return await read(); } catch (caught) { error = caught; }
    await new Promise(resolve => setTimeout(resolve, 50));
  }
  throw error ?? new Error('condition timed out');
}
const git = start('git', ['init', '--quiet']);
assert.equal((await git.completion).code, 0);
const sessionFile = join(agent, 'sessions/import.jsonl');
await writeFile(sessionFile, '');
const native = new JsonProcess(resolve(values.pi), ['--mode', 'rpc', '--session', sessionFile], { cwd, env });
const nativeState = await native.request({ type: 'get_state' });
await native.close();
const secondFile = join(agent, 'sessions/other.jsonl');
await writeFile(secondFile, '');
const secondNative = new JsonProcess(resolve(values.pi), ['--mode', 'rpc', '--session', secondFile], { cwd, env });
const secondState = await secondNative.request({ type: 'get_state' });
await secondNative.close();
const imported = await invoke(['worker', 'import', 'pi', nativeState.sessionId]);
assert.equal(imported.native.cleanup_confirmed, true);
const projectDirs = await readdir(join(home, 'projects'));
assert.equal(projectDirs.length, 1);
const storage = join(home, 'projects', projectDirs[0]);
const command = start(resolve(values.binary), ['worker', 'command', imported.worker.task_id, '/hold']);
let dispatched;
try {
  await until(async () => assert.equal(await readFile(join(cwd, 'dispatch-count'), 'utf8'), '1'));
  dispatched = await until(async () => {
    const records = await Promise.all((await readdir(join(storage, 'tasks'))).filter(name => name.endsWith('.json')).map(async name => JSON.parse(await readFile(join(storage, 'tasks', name), 'utf8'))));
    const record = records.find(record => record.request.pi_operation.operation === 'command' && ['dispatching','running'].includes(record.pi?.phase));
    assert(record, 'dispatch journal has not been written');
    return record;
  });
  // The adapter identity is persisted right after spawn, before dispatch.
  assert(dispatched.pi.process?.pid > 0 && dispatched.pi.process.start_token, 'adapter identity was not persisted at dispatch');
  const competing = start(resolve(values.binary), ['worker', 'import', 'pi', secondState.sessionId]);
  const denied = await competing.completion;
  assert.notEqual(denied.code, 0);
  assert(denied.stderr.includes(dispatched.task_id), 'checkout conflict must name the owning task');
  if (values['kill-adapter']) {
    process.kill(dispatched.pi.process.pid, 'SIGKILL');
    const ended = await command.completion;
    const output = JSON.parse(ended.stdout.trim());
    assert.equal(output.native.cleanup_confirmed, false);
    assert.equal(JSON.parse(await readFile(join(storage, 'direct-worker.json'), 'utf8')).active, true);
    const recovery = start(resolve(values.binary), ['worker', 'recover', dispatched.task_id]);
    const refused = await recovery.completion;
    assert.notEqual(refused.code, 0);
    // The held native command still runs in the adapter's process group, so
    // nothing is released yet; the error names the condition, not a command.
    assert(refused.stderr.includes('released automatically'), refused.stderr);
    assert(!refused.stderr.includes('/worker') && !refused.stderr.includes('ruagent worker'), refused.stderr);
    // Once the held command exits by itself, the next direct worker releases
    // the checkout automatically, without recover.
    let released;
    for (const deadline = Date.now() + 45_000; !released && Date.now() < deadline;) {
      const attempt = await start(resolve(values.binary), ['worker', 'import', 'pi', secondState.sessionId]).completion;
      if (attempt.code === 0) released = JSON.parse(attempt.stdout.trim());
      else await new Promise(resolve => setTimeout(resolve, 1_000));
    }
    assert(released, 'checkout was not released after the held command exited');
    const killed = JSON.parse(await readFile(join(storage, 'tasks', `${dispatched.task_id}.json`), 'utf8'));
    assert.equal(killed.pi.cleanup_confirmed, true);
    const summary = { outcome: 'passed', adapterKilled: true, cleanupConfirmed: false, checkoutBlocked: true, unsafeRecoveryRefused: true,
      releasedAutomatically: released.worker.task_id };
    await writeFile(join(root, 'summary.json'), JSON.stringify(summary, null, 2));
    console.log(JSON.stringify({ ...summary, artifacts: root }, null, 2));
    process.exitCode = 0;
  } else {
  process.kill(command.child.pid, 'SIGKILL');
  assert.equal((await command.completion).signal, 'SIGKILL');
  const receipt = await until(async () => {
    const value = JSON.parse(await readFile(dispatched.pi.ownership_path, 'utf8'));
    assert.equal(value.phase, 'closed');
    return value;
  });
  const recovered = await invoke(['worker', 'recover', dispatched.task_id]);
  assert.equal(recovered.status, 'interrupted');
  assert.equal(recovered.pi.cleanup_confirmed, true);
  const marker = JSON.parse(await readFile(join(storage, 'direct-worker.json'), 'utf8'));
  assert.equal(marker.active, false);
  const inspected = await invoke(['worker', 'inspect', dispatched.task_id]);
  // Since d9715f8 the CLI result replaces native.binding with a reference; the binding lives in the task record.
  assert.deepEqual(inspected.native.binding, { original_ref: `t${inspected.worker.task_id}/delivery`, pointer: '/pi/binding' });
  const inspectedRecord = JSON.parse(await readFile(join(storage, 'tasks', `${inspected.worker.task_id}.json`), 'utf8'));
  assert.equal(inspectedRecord.pi.binding.external_session_id, nativeState.sessionId);
  assert.equal(await readFile(join(cwd, 'dispatch-count'), 'utf8'), '1');
  const summary = { outcome: 'passed', concurrentWriterRejected: true, imported: imported.worker.task_id, interrupted: dispatched.task_id,
    recovered: recovered.status, nextTask: inspected.worker.task_id, receipt: receipt.phase, originalCommandDispatches: 1 };
  await writeFile(join(root, 'summary.json'), JSON.stringify(summary, null, 2));
  console.log(JSON.stringify({ ...summary, artifacts: root }, null, 2));
  }
} finally {
  if (command.child.exitCode === null && command.child.signalCode === null) { try { process.kill(-command.child.pid, 'SIGTERM'); } catch {} }
}

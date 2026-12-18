import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdir, readFile, writeFile, unlink } from 'node:fs/promises';
import { resolve, join, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs, parseEnv } from 'node:util';
import { JsonProcess } from './json-process.mjs';
import { startControlledProvider } from './controlled-provider.mjs';

const here = dirname(fileURLToPath(import.meta.url));
const { values } = parseArgs({ options: {
  adapter: { type: 'string' },
  'pi-command': { type: 'string' },
  out: { type: 'string' },
  scenario: { type: 'string', default: 'inspect' },
  model: { type: 'string' },
  thinking: { type: 'string' },
  models: { type: 'string' },
  'env-file': { type: 'string' },
  native: { type: 'boolean', default: false },
}});
const root = resolve(values.out ?? join(here, '../../target/pi-acp-probes', `${Date.now()}`));
await mkdir(dirname(root), { recursive: true });
await mkdir(root, { mode: 0o700 });
const cwd = join(root, 'fixture');
const agentDir = join(root, 'agent');
await mkdir(join(cwd, '.pi/extensions'), { recursive: true });
await mkdir(agentDir, { recursive: true, mode: 0o700 });
const pi = values['pi-command'] ?? process.env.PI_ACP_PI_COMMAND ?? 'pi';
const piVersion = execFileSync(pi, ['--version'], { encoding: 'utf8', timeout: 10_000 }).trim();
const extraEnv = values['env-file'] ? parseEnv(await readFile(resolve(values['env-file']), 'utf8')) : {};
const env = { ...process.env, ...extraEnv, PI_CODING_AGENT_DIR: agentDir, PI_ACP_PI_COMMAND: pi,
  PI_ACP_DATA_DIR: join(root, 'adapter-data'), PI_ACP_RUNTIME_FILE: join(root, 'ownership.json'), PI_ACP_OWNER_TOKEN: `probe-${Date.now()}` };
if (values.scenario === 'provider-error') env.XAI_API_KEY = 'pi-acp-probe-invalid-key';
if (values.models) await writeFile(join(agentDir, 'models.json'), await readFile(resolve(values.models)));
const streamInterrupt = ['stream-interrupt', 'stream-interrupt-control'].includes(values.scenario);
const controlled = ['retry', 'retry-fail', 'compaction-fail', 'oversize', 'resources', 'cancel-queue', 'stream-interrupt', 'stream-interrupt-control'].includes(values.scenario) ? await startControlledProvider(values.scenario) : null;
if (controlled) await writeFile(join(agentDir, 'models.json'), JSON.stringify(controlled.models));
await mkdir(join(cwd, '.pi/skills/probe'), { recursive: true });
await mkdir(join(cwd, '.pi/prompts'), { recursive: true });
await writeFile(join(cwd, '.pi/skills/probe/SKILL.md'), '---\nname: probe\ndescription: Native resource probe\n---\nNATIVE_SKILL_CONTENT\n');
await writeFile(join(cwd, '.pi/prompts/probe-template.md'), '---\ndescription: Native template probe\n---\nNATIVE_TEMPLATE_$1\n');
await writeFile(join(agentDir, 'settings.json'), JSON.stringify({ quietStartup: true, defaultProjectTrust: 'always', retry: { enabled: false } }));
await writeFile(join(cwd, '.pi/extensions/probe.ts'), `
import { writeFileSync, existsSync } from 'node:fs';
import { join } from 'node:path';
export default function(pi) {
  writeFileSync(join(process.cwd(), 'native.pid'), String(process.pid));
  pi.registerTool({ name: 'probe_tool', label: 'Probe', description: 'Native tool probe',
    parameters: { type: 'object', properties: {}, required: [] },
    execute: async () => ({ content: [{ type: 'text', text: 'NATIVE_CUSTOM_TOOL_OK' }], details: {} }) });
  pi.registerCommand('probe-select', { description: 'ACP probe selection', handler: async (_, ctx) => {
    const selected = await ctx.ui.select('Choose probe value', ['first', 'second']);
    writeFileSync(join(ctx.cwd, 'selected.json'), JSON.stringify({ selected }));
    ctx.ui.notify('Selected: ' + selected, 'info');
  }});
  pi.registerCommand('probe-input', { description: 'ACP probe input', handler: async (_, ctx) => {
    const value = await ctx.ui.input('Probe input');
    writeFileSync(join(ctx.cwd, 'input.json'), JSON.stringify({ value }));
  }});
  pi.registerCommand('probe-editor', { description: 'ACP probe editor', handler: async (_, ctx) => {
    const value = await ctx.ui.editor('Probe editor', 'initial text');
    writeFileSync(join(ctx.cwd, 'input.json'), JSON.stringify({ value }));
  }});
  pi.registerCommand('name', { description: 'Native command conflicts with adapter builtin', handler: async (args, ctx) => {
    writeFileSync(join(ctx.cwd, 'native-name.json'), JSON.stringify({ args }));
    ctx.ui.notify('Native name command ran');
  }});
  pi.on('input', event => event.text === 'PROBE_HANDLED' ? { action: 'handled' } : { action: 'continue' });
  pi.on('agent_start', (_, ctx) => {
    if (existsSync(join(ctx.cwd, 'crash-on-start'))) setTimeout(() => process.exit(71), 50);
  });
}
`);
const summary = { scenario: values.scenario, node: process.version, pi: piVersion, piCommand: pi, cwd };
const processes = [];
function start(args) {
  const proc = new JsonProcess(args[0], args.slice(1), { cwd, env });
  processes.push(proc);
  return proc;
}
function rpc(proc, type, fields = {}, timeout) { return proc.request({ type, ...fields }, timeout); }
function acp(proc, method, params, timeout) { return proc.request({ jsonrpc: '2.0', method, params }, timeout); }
function spawnAdapter() {
  assert(values.adapter, '--adapter is required for ACP scenarios');
  const proc = start([process.execPath, resolve(values.adapter)]);
  proc.on('record', record => {
    if (record.method === '_pi/input') {
      proc.write({ jsonrpc: '2.0', id: record.id, result: { value: 'native input\nsecond line' } });
      return;
    }
    if (record.method !== 'session/request_permission') return;
    const options = record.params.options;
    const option = options.find(o => o.name === 'second') ?? options.find(o => o.kind === 'reject_once');
    proc.write({ jsonrpc: '2.0', id: record.id, result: {
      outcome: option ? { outcome: 'selected', optionId: option.optionId } : { outcome: 'cancelled' },
    }});
  });
  return proc;
}
async function open(proc, sessionId) {
  const init = await acp(proc, 'initialize', { protocolVersion: 1,
    clientCapabilities: values.native ? { _meta: { piAcp: { version: 1 } } } : {} });
  summary.adapter = init.agentInfo;
  summary.capabilities = init.agentCapabilities?._meta?.piAcp;
  const params = { cwd, mcpServers: [], ...(sessionId ? { sessionId } : {}) };
  const session = await acp(proc, sessionId ? 'session/load' : 'session/new', params);
  return sessionId ?? session.sessionId;
}
const STREAM_INTERRUPTED = JSON.stringify({ error: { message: 'Upstream response stream was interrupted', type: 'api_error' }, type: 'error' });
const STREAM_REJECTED = JSON.stringify({ error: { message: 'Upstream response stream was rejected', type: 'api_error' }, type: 'error' });
function retryControls(proc) {
  return proc.records.flatMap((record, index) => {
    const control = record.params?.update?._meta?.piAcp?.control;
    return control && ['auto_retry_start', 'auto_retry_end'].includes(control.type)
      ? [{ index, control, text: record.params.update.content?.text }] : [];
  });
}
async function sessionAssistantMessages(sessionFile) {
  return (await readFile(sessionFile, 'utf8')).split('\n').filter(line => line.trim())
    .map(line => JSON.parse(line)).filter(entry => entry.type === 'message' && entry.message.role === 'assistant')
    .map(entry => entry.message);
}
function assistantText(message) {
  return message.content.filter(block => block.type === 'text').map(block => block.text).join('');
}
// Native RPC exposes auto_retry_start with Pi's own errorMessage, which ACP control updates omit.
async function nativeStreamProbe() {
  const native = start([pi, '--mode', 'rpc', '--no-themes']);
  const disposition = await rpc(native, 'prompt', { message: 'Reply OK.' });
  assert.equal(disposition.disposition, 'started');
  const settled = await native.waitFor(record => record.type === 'agent_settled', { timeout: 30_000 });
  const records = native.records.slice();
  const settledIndex = records.indexOf(settled);
  const lastAssistant = records.slice(0, settledIndex).filter(r => r.type === 'message_end' && r.message?.role === 'assistant').at(-1);
  assert(lastAssistant, 'native RPC produced no assistant message_end');
  await native.close();
  return { records, settledIndex, lastAssistant: lastAssistant.message };
}
async function waitForBashPid() {
  for (let attempt = 0; attempt < 150; attempt++) {
    try {
      const pid = Number(await readFile(join(cwd, 'child.pid'), 'utf8'));
      if (pid > 0) return pid;
    } catch {}
    await new Promise(resolve => setTimeout(resolve, 20));
  }
  throw new Error('Native bash did not start');
}
try {
  const native = start([pi, '--mode', 'rpc', '--no-themes']);
  const models = (await rpc(native, 'get_available_models')).models;
  summary.availableModels = models.map(m => `${m.provider}/${m.id}`);
  const chosen = controlled ? models.find(model => model.provider === 'controlled') : values.model
    ? models.find(m => `${m.provider}/${m.id}` === values.model)
    : models.find(m => m.provider === 'xai' && /fast.*non-reasoning/.test(m.id)) ?? models[0];
  assert(chosen, 'No authenticated Pi model is available');
  summary.model = `${chosen.provider}/${chosen.id}`;
  await writeFile(join(agentDir, 'settings.json'), JSON.stringify({
    quietStartup: true, defaultProvider: chosen.provider, defaultModel: chosen.id,
    ...(values.thinking || controlled ? { defaultThinkingLevel: values.thinking ?? 'off' } : {}),
    defaultProjectTrust: 'always',
    // Stream-interrupt scenarios use Pi's default retry policy, like the user's settings.
    ...(streamInterrupt ? {} : { retry: controlled ? { enabled: values.scenario !== 'compaction-fail', maxRetries: 1, baseDelayMs: 20, provider: { maxRetries: 0 } } : { enabled: false } }),
    ...(controlled ? { compaction: { enabled: values.scenario === 'compaction-fail', reserveTokens: 128, keepRecentTokens: 1 } } : {}),
  }));
  const state = await rpc(native, 'get_state');
  summary.nativeSession = { sessionId: state.sessionId, sessionFile: state.sessionFile };
  summary.nativeCommands = (await rpc(native, 'get_commands')).commands.map(c => ({ name: c.name, source: c.source }));
  await native.close();
  if (values.scenario !== 'inspect') {
    const proc = spawnAdapter();
    const sessionId = await open(proc);
    summary.sessionId = sessionId;
    const prompt = (message, timeout = 60_000) => acp(proc, 'session/prompt', {
      sessionId, prompt: [{ type: 'text', text: message }],
    }, timeout);
    switch (values.scenario) {
      case 'cancel-queue': {
        const result = prompt('Run the waiting bash tool.', 15_000);
        result.catch(() => {});
        const bashPid = await waitForBashPid();
        await acp(proc, '_pi/steer', { sessionId, message: 'CANCELLED_STEERING' });
        await acp(proc, '_pi/follow_up', { sessionId, message: 'CANCELLED_FOLLOW_UP' });
        proc.write({ jsonrpc: '2.0', method: 'session/cancel', params: { sessionId } });
        summary.result = await result;
        assert.equal(summary.result.stopReason, 'cancelled');
        summary.controlledProvider = controlled.stats;
        assert.equal(controlled.stats.requests, 1, 'cancellation must not execute queued input');
        const cleared = proc.records.find(r => r.params?.update?._meta?.piAcp?.clearedQueue)?.params.update._meta.piAcp.clearedQueue;
        assert.deepEqual(cleared, { steering: ['CANCELLED_STEERING'], followUp: ['CANCELLED_FOLLOW_UP'] });
        await proc.close();
        assert.throws(() => process.kill(-bashPid, 0), { code: 'ESRCH' });
        summary.clearedQueue = cleared;
        break;
      }
      case 'resources':
        assert(summary.nativeCommands.some(command => command.name === 'skill:probe'));
        await prompt('/skill:probe');
        await prompt('/probe-template VALUE');
        summary.result = await prompt('Call probe_tool.');
        assert(controlled.stats.nativeSkill);
        assert(controlled.stats.nativeTemplate);
        assert(controlled.stats.customTool);
        assert(controlled.stats.toolResult);
        summary.nativeResourceLoading = controlled.stats;
        break;
      case 'command-conflict':
        summary.result = await prompt('/name native-priority', 4_000);
        assert.equal(JSON.parse(await readFile(join(cwd, 'native-name.json'), 'utf8')).args, 'native-priority');
        assert.equal(summary.result._meta.piAcp.ran, false);
        break;
      case 'oversize':
        summary.result = await prompt('Return the controlled long response.', 15_000);
        assert.equal(summary.result._meta.piAcp.finalTextTruncated, true);
        summary.finalMessageCharacters = summary.result._meta.piAcp.finalText.length;
        delete summary.result._meta.piAcp.finalText;
        break;
      case 'retry':
        summary.result = await prompt('Reply OK.', 15_000);
        assert.equal(summary.result._meta.piAcp.finalText, 'CONTROLLED_PI_OK');
        assert.equal(controlled.stats.requests, 2);
        summary.controlledProvider = controlled.stats;
        break;
      case 'retry-fail':
        await assert.rejects(prompt('Reply OK.', 15_000), /CONTROLLED_RETRY/);
        assert.equal(controlled.stats.requests, 2);
        summary.controlledProvider = controlled.stats;
        break;
      case 'stream-interrupt': {
        summary.controlledProvider = controlled.stats;
        summary.result = await prompt('Reply OK.', 30_000);
        assert.equal(summary.result.stopReason, 'end_turn');
        assert.equal(summary.result._meta.piAcp.outcome, 'settled');
        assert.equal(summary.result._meta.piAcp.finalText, 'CONTROLLED_PI_OK');
        assert.equal(controlled.stats.requests, 2);
        assert.deepEqual(controlled.stats.paths, ['/v1/messages', '/v1/messages']);
        const controls = retryControls(proc);
        assert.deepEqual(controls.map(item => item.control), [
          { type: 'auto_retry_start', attempt: 1 }, { type: 'auto_retry_end', success: true }]);
        assert(controls[0].index < controls[1].index);
        assert.equal(controls[0].text, 'Retrying (attempt 1/3, waiting 2s)...');
        const state = await acp(proc, '_pi/state', { sessionId });
        const assistants = await sessionAssistantMessages(state.state.sessionFile);
        assert.equal(assistants.length, 2);
        assert.equal(assistants[0].stopReason, 'error');
        assert.equal(assistants[0].errorMessage, STREAM_INTERRUPTED);
        assert.equal(assistants[1].stopReason, 'stop');
        summary.acpRetry = { controls, sessionAssistants: assistants.map(m => ({ stopReason: m.stopReason, errorMessage: m.errorMessage ?? null })) };
        await proc.close();
        const events = await nativeStreamProbe();
        const starts = events.records.filter(r => r.type === 'auto_retry_start');
        assert.equal(starts.length, 1);
        assert.equal(starts[0].errorMessage, STREAM_INTERRUPTED);
        assert(starts[0].errorMessage.includes('stream was interrupted'));
        assert.equal(starts[0].maxAttempts, 3);
        assert.equal(starts[0].delayMs, 2000);
        const startIndex = events.records.indexOf(starts[0]);
        const endIndex = events.records.findIndex(r => r.type === 'auto_retry_end');
        assert(startIndex < endIndex && endIndex < events.settledIndex);
        assert.equal(events.records[endIndex].success, true);
        assert.equal(events.lastAssistant.stopReason, 'stop');
        assert.equal(assistantText(events.lastAssistant), 'CONTROLLED_PI_OK');
        assert.equal(controlled.stats.requests, 4);
        summary.nativeRetry = { autoRetryStart: starts[0], autoRetryEnd: events.records[endIndex], finalStopReason: events.lastAssistant.stopReason };
        break;
      }
      case 'stream-interrupt-control': {
        summary.controlledProvider = controlled.stats;
        await assert.rejects(prompt('Reply OK.', 30_000), /Upstream response stream was rejected/);
        assert.equal(controlled.stats.requests, 1);
        assert.deepEqual(retryControls(proc), []);
        await proc.close();
        const events = await nativeStreamProbe();
        assert.equal(events.records.filter(r => r.type === 'auto_retry_start' || r.type === 'auto_retry_end').length, 0);
        assert.equal(events.lastAssistant.stopReason, 'error');
        assert.equal(events.lastAssistant.errorMessage, STREAM_REJECTED);
        assert.equal(controlled.stats.requests, 2);
        summary.nativeRetry = { autoRetryStart: null, finalStopReason: events.lastAssistant.stopReason, finalError: events.lastAssistant.errorMessage };
        break;
      }
      case 'compaction-fail':
        await prompt('Reply OK. ' + 'context '.repeat(1000), 15_000);
        summary.result = await prompt('Reply OK again.', 15_000);
        assert(controlled.stats.requests > 2, 'Pi must attempt automatic compaction');
        assert.equal(summary.result._meta.piAcp.outcome, 'settled_with_warnings');
        assert(summary.result._meta.piAcp.maintenanceErrors.some(error => error.includes('CONTROLLED_COMPACTION_FAILURE')));
        summary.controlledProvider = controlled.stats;
        break;
      case 'handled':
        summary.result = await prompt('PROBE_HANDLED', 4_000);
        assert.equal(summary.result.stopReason, 'end_turn');
        break;
      case 'select':
        summary.result = await prompt('/probe-select', 4_000);
        assert.equal(JSON.parse(await readFile(join(cwd, 'selected.json'), 'utf8')).selected, 'second');
        break;
      case 'input':
      case 'editor':
        summary.result = await acp(proc, '_pi/command', { sessionId, command: `/probe-${values.scenario}` }, 4_000);
        assert.equal(JSON.parse(await readFile(join(cwd, 'input.json'), 'utf8')).value, 'native input\nsecond line');
        break;
      case 'empty-resume': {
        const state = await acp(proc, '_pi/state', { sessionId });
        assert.equal(state.state.sessionId, sessionId);
        await proc.close();
        const resumed = spawnAdapter();
        await open(resumed, sessionId);
        const loaded = await acp(resumed, '_pi/state', { sessionId });
        assert.equal(loaded.state.sessionId, sessionId);
        summary.result = loaded;
        break;
      }
      case 'empty-config': {
        const state = await acp(proc, '_pi/state', { sessionId });
        const current = `${state.state.model.provider}/${state.state.model.id}`;
        const alternative = summary.availableModels.find(model => model !== current);
        assert(alternative, 'empty configuration probe requires two available models');
        const configured = await acp(proc, 'session/set_config_option', { sessionId, configId: 'model', value: alternative });
        const thinking = configured.configOptions.find(option => option.id === 'thought_level');
        const level = thinking.options.find(option => option.value !== thinking.currentValue)?.value ?? thinking.currentValue;
        await acp(proc, 'session/set_config_option', { sessionId, configId: 'thought_level', value: level });
        await proc.close();
        const resumed = spawnAdapter();
        await open(resumed, sessionId);
        const loaded = await acp(resumed, '_pi/state', { sessionId });
        assert.equal(`${loaded.state.model.provider}/${loaded.state.model.id}`, alternative);
        assert.equal(loaded.state.thinkingLevel, level);
        assert.equal(loaded.state.messageCount, 0);
        summary.restoredConfiguration = { model: alternative, thinking: level, messages: 0 };
        break;
      }
      case 'missing-session': {
        const before = await acp(proc, '_pi/state', { sessionId });
        await proc.close();
        await unlink(before.state.sessionFile);
        const resumed = spawnAdapter();
        await assert.rejects(open(resumed, sessionId), /native session file is missing/);
        await assert.rejects(readFile(before.state.sessionFile), { code: 'ENOENT' });
        summary.result = { missingSessionRejected: true, replacementCreated: false };
        break;
      }
      case 'crash':
        await writeFile(join(cwd, 'crash-on-start'), '1');
        await assert.rejects(prompt('Reply OK.', 5_000), /pi process exited/);
        summary.result = { expectedError: 'native process exit' };
        break;
      case 'crash-resume': {
        await writeFile(join(cwd, 'crash-on-start'), '1');
        const before = await acp(proc, '_pi/state', { sessionId });
        await assert.rejects(prompt('Reply OK.', 5_000), /pi process exited/);
        await proc.close();
        await unlink(join(cwd, 'crash-on-start'));
        const resumed = spawnAdapter();
        await open(resumed, sessionId);
        const after = await acp(resumed, '_pi/state', { sessionId });
        assert.equal(after.state.sessionId, sessionId);
        assert(after.state.messageCount > before.state.messageCount);
        summary.result = await acp(resumed, 'session/prompt', { sessionId,
          prompt: [{ type: 'text', text: 'PROBE_HANDLED' }] }, 4_000);
        summary.recoveredMessages = after.state.messageCount;
        break;
      }
      case 'provider-error':
        await assert.rejects(prompt('Reply OK.', 15_000), /Incorrect API key|Invalid API key|authentication/i);
        summary.result = { expectedError: 'native provider error' };
        break;
      case 'task': {
        summary.result = await prompt('Use bash to run printf pi-native-ok > result.txt, then read result.txt with the read tool. Finish with the exact text PI_TASK_OK.');
        summary.resultFile = await readFile(join(cwd, 'result.txt'), 'utf8');
        assert.equal(summary.resultFile, 'pi-native-ok');
        assert.equal(summary.result.stopReason, 'end_turn');
        await proc.close();
        const resumed = spawnAdapter();
        await open(resumed, sessionId);
        summary.replayMessages = resumed.records.filter(r => r.params?.update?.sessionUpdate === 'agent_message_chunk').length;
        break;
      }
      case 'cli': {
        summary.result = await prompt('Reply exactly ACP_BEFORE_CLI.');
        const before = await acp(proc, '_pi/state', { sessionId });
        await proc.close();
        const cli = start([pi, '--mode', 'json', '--session', before.state.sessionFile, '-p', 'Reply exactly PI_CLI_OK.']);
        cli.child.stdin.end();
        const timer = setTimeout(() => cli.close(), 60_000);
        try { assert.equal((await cli.exited).code, 0); } finally { clearTimeout(timer); }
        const resumed = spawnAdapter();
        await open(resumed, sessionId);
        const after = await acp(resumed, '_pi/state', { sessionId });
        assert.equal(after.state.sessionId, sessionId);
        assert.notEqual(after.leafId, before.leafId);
        assert(resumed.records.some(r => r.params?.update?.content?.text?.includes('PI_CLI_OK')));
        summary.cliAdvancement = { before: before.leafId, after: after.leafId };
        break;
      }
      case 'steer': {
        const result = prompt('Use bash to run echo $$ > child.pid; sleep 5. Then reply READY.');
        result.catch(() => {});
        await waitForBashPid();
        const before = proc.records.length;
        await acp(proc, '_pi/steer', { sessionId, message: 'Remember STEERING_MARKER; acknowledge it in your next response.' });
        await acp(proc, '_pi/follow_up', { sessionId, message: 'Reply FOLLOW_UP_MARKER.' });
        summary.result = await result;
        const queue = proc.records.slice(before).filter(r => r.params?.update?._meta?.piAcp?.queue).map(r => r.params.update._meta.piAcp.queue);
        assert(queue.some(q => q.steering.some(text => text.includes('STEERING_MARKER'))));
        assert(queue.some(q => q.followUp.some(text => text.includes('FOLLOW_UP_MARKER'))));
        const state = await acp(proc, '_pi/state', { sessionId });
        const sessionText = await readFile(state.state.sessionFile, 'utf8');
        assert(sessionText.includes('STEERING_MARKER'));
        assert(sessionText.includes('FOLLOW_UP_MARKER'));
        assert.equal(state.state.pendingMessageCount, 0);
        summary.nativeQueueUpdates = queue.length;
        break;
      }
      case 'cancel': {
        const result = prompt('Use bash to run echo $$ > child.pid; sleep 30. After it exits reply DONE.');
        result.catch(() => {});
        await proc.waitFor(r => r.params?.update?.sessionUpdate === 'tool_call' && r.params.update.kind === 'execute');
        const bashPid = await waitForBashPid();
        proc.write({ jsonrpc: '2.0', method: 'session/cancel', params: { sessionId } });
        summary.result = await result;
        assert.equal(summary.result.stopReason, 'cancelled');
        await proc.close();
        const nativePid = Number(await readFile(join(cwd, 'native.pid'), 'utf8'));
        assert.throws(() => process.kill(nativePid, 0), { code: 'ESRCH' });
        assert.throws(() => process.kill(-bashPid, 0), { code: 'ESRCH' });
        summary.processCleanup = 'native and bash process group exited';
        break;
      }
      case 'cleanup': {
        const result = prompt('Use bash to run echo $$ > child.pid; sleep 30.');
        result.catch(() => {});
        await proc.waitFor(r => r.params?.update?.sessionUpdate === 'tool_call_update' &&
          r.params.update.status === 'in_progress');
        // The tool notification precedes shell startup; wait for its owned pid file.
        const bashPid = await waitForBashPid();
        const nativePid = Number(await readFile(join(cwd, 'native.pid'), 'utf8'));
        await proc.close();
        assert.throws(() => process.kill(nativePid, 0), { code: 'ESRCH' });
        assert.throws(() => process.kill(-bashPid, 0), { code: 'ESRCH' });
        summary.processCleanup = 'EOF during bash stopped native and bash process group';
        break;
      }
      case 'kill-native': {
        const result = prompt('Use bash to run echo $$ > child.pid; sleep 30.');
        const failed = assert.rejects(result, /pi process exited/);
        failed.catch(() => {});
        await proc.waitFor(r => r.params?.update?.sessionUpdate === 'tool_call_update' && r.params.update.status === 'in_progress');
        const bashPid = await waitForBashPid();
        const nativePid = Number(await readFile(join(cwd, 'native.pid'), 'utf8'));
        process.kill(nativePid, 'SIGKILL');
        await failed;
        await proc.close();
        assert.throws(() => process.kill(-bashPid, 0), { code: 'ESRCH' });
        const receipt = JSON.parse(await readFile(join(root, 'ownership.json'), 'utf8'));
        assert.equal(receipt.phase, 'closed');
        assert(receipt.processes.some(item => item.pid === bashPid && item.group));
        summary.processCleanup = 'native SIGKILL: owned bash group stopped; closed receipt persisted';
        break;
      }
      default: throw new Error(`Unknown scenario: ${values.scenario}`);
    }
    summary.outcome = 'passed';
  } else summary.outcome = 'passed';
} catch (error) {
  summary.outcome = 'failed';
  summary.error = error.message;
} finally {
  for (const proc of processes) await proc.close();
  summary.processExits = processes.map((proc, index) => ({ index, pid: proc.child.pid, ...proc.exit }));
  if (controlled) await new Promise(resolve => controlled.server.close(resolve));
  if (streamInterrupt && processes[1]) summary.adapterRetryControls = retryControls(processes[1]);
  for (const [index, proc] of processes.entries()) {
    await writeFile(join(root, `wire-${index}.jsonl`), proc.records.map(r => JSON.stringify(r)).join('\n') + '\n');
    await writeFile(join(root, `stderr-${index}.txt`), proc.stderr);
  }
  for (const name of ['selected.json', 'input.json']) {
    try { summary[name] = JSON.parse(await readFile(join(cwd, name), 'utf8')); } catch {}
  }
  await writeFile(join(root, 'summary.json'), JSON.stringify(summary, null, 2) + '\n');
  console.log(JSON.stringify({ ...summary, availableModels: summary.availableModels?.length, nativeCommands: summary.nativeCommands?.length, artifacts: root }, null, 2));
  if (summary.outcome !== 'passed') process.exitCode = 1;
}

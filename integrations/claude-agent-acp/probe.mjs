// Real-run probes of the ruagent Claude Code worker (TESTING.md).
// They use the real HOME and ~/.claude configuration, so they send model requests.
//   node probe.mjs --binary target/context-refactor/debug/ruagent --out /tmp/x --scenario setup
//   node probe.mjs ... --scenario r1|r4|r5|r6
import assert from 'node:assert/strict';
import { spawn, execFileSync } from 'node:child_process';
import { mkdir, writeFile, readFile, readdir } from 'node:fs/promises';
import { existsSync } from 'node:fs';
import { resolve, join, dirname } from 'node:path';
import { parseArgs } from 'node:util';
import { fileURLToPath } from 'node:url';

const { values } = parseArgs({
  options: {
    binary: { type: 'string' },
    out: { type: 'string' },
    scenario: { type: 'string' },
  },
});
assert(values.binary && values.out && values.scenario, '--binary, --out and --scenario are required');
const here = dirname(fileURLToPath(import.meta.url));
const adapter = join(here, 'node_modules/.bin/claude-agent-acp');
assert(existsSync(adapter), `adapter is not installed; run npm ci in ${here}`);
const root = resolve(values.out);
const project = join(root, 'project');
const home = join(root, 'ruagent');
const binary = resolve(values.binary);
const toml = (value) => JSON.stringify(value);

// Host Pi/ruagent session variables must not leak into the worker under test.
const env = Object.fromEntries(
  Object.entries(process.env).filter(([key]) => !/^(PI_|RUAGENT_|NODE_OPTIONS$|CLAUDE_CODE_EXECUTABLE$)/.test(key)),
);
env.RUAGENT_HOME = home;

function config(extra = '') {
  return `defaultProvider = "test"
defaultModel = "unused"
workerRunTimeoutSecs = 600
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
defaultProfile = "claude"
[workers.profiles.claude]
backend = "claude_code"
command = ${toml(adapter)}
[workers.profiles.claude-ask]
backend = "claude_code"
command = ${toml(adapter)}
permissionMode = "default"
${extra}`;
}

function start(args) {
  const child = spawn(binary, args, { cwd: project, env, stdio: ['ignore', 'pipe', 'pipe'] });
  let stdout = '';
  let stderr = '';
  child.stdout.on('data', (bytes) => { stdout += String(bytes); });
  child.stderr.on('data', (bytes) => { stderr += String(bytes); });
  const completion = new Promise((done) => child.on('exit', (code, signal) => done({ code, signal, stdout, stderr })));
  return { child, completion };
}

async function invoke(args) {
  const result = await start(args).completion;
  return result;
}

async function records() {
  const projects = join(home, 'projects');
  const found = [];
  for (const dir of await readdir(projects)) {
    const tasks = join(projects, dir, 'tasks');
    if (!existsSync(tasks)) continue;
    for (const name of await readdir(tasks)) {
      if (/^[a-z0-9_-]+\.json$/.test(name)) {
        found.push({ path: join(tasks, name), record: JSON.parse(await readFile(join(tasks, name), 'utf8')) });
      }
    }
  }
  return found;
}

async function task(id) {
  const found = (await records()).find((entry) => entry.record.task_id === id);
  assert(found, `task record ${id} not found`);
  return found;
}

function processTable() {
  return execFileSync('ps', ['-axo', 'pid=,pgid=,ppid=,command='], { encoding: 'utf8' })
    .split('\n')
    .filter(Boolean)
    .map((row) => {
      const fields = row.trim().split(/\s+/);
      return { pid: +fields[0], pgid: +fields[1], ppid: +fields[2], command: fields.slice(3).join(' ') };
    });
}

function alive(pid) {
  return processTable().some((row) => row.pid === pid);
}

function key(entry) {
  const r = entry.record;
  return {
    path: entry.path,
    status: r.status,
    termination: r.claude?.outcome?.termination,
    stop_reason: r.claude?.outcome?.stop_reason,
    error: r.claude?.outcome?.error,
    final_message: r.claude?.outcome?.final_message,
    cleanup_confirmed: r.claude?.cleanup_confirmed,
    binding: r.claude?.binding,
    permission_mode: r.claude?.permission_mode,
    agent_info: r.claude?.agent_info,
    process: r.process,
    later_processes: r.later_processes,
    last_error: r.last_error,
    worker_status: r.last_result?.status,
    remaining: r.last_result?.remaining_issues,
  };
}

async function save(name, value) {
  await writeFile(join(root, `${name}.json`), JSON.stringify(value, null, 2));
  console.log(JSON.stringify({ [name]: value }, null, 2));
}

const scenario = values.scenario;
if (scenario === 'setup') {
  await mkdir(project, { recursive: true });
  await mkdir(home, { recursive: true });
  execFileSync('git', ['init', '-q'], { cwd: project });
  await writeFile(join(project, 'a.txt'), 'hello\nsecond\n');
  await writeFile(join(project, 'wait.sh'), '#!/bin/sh\necho start\nsleep 300\necho end\n', { mode: 0o755 });
  execFileSync('git', ['add', '.'], { cwd: project });
  execFileSync('git', ['-c', 'user.email=p@p', '-c', 'user.name=p', 'commit', '-qm', 'init'], { cwd: project });
  await writeFile(join(home, 'config.toml'), config());
  console.log(JSON.stringify({ root, project, home }));
} else if (scenario === 'r1') {
  const run = await invoke(['worker', 'run', 'claude', 'r1', 'Change the first line of a.txt to OK. Then reply with the single word CHANGED.']);
  const entry = await task('r1');
  const k = key(entry);
  await save('r1', { exit: run.code, stderr: run.stderr.slice(-2000), ...k, a_txt: await readFile(join(project, 'a.txt'), 'utf8') });
  assert.equal(run.code, 0, run.stderr);
  assert.equal(k.termination, 'returned');
  assert.equal(k.stop_reason, 'end_turn');
  assert.equal(k.cleanup_confirmed, true);
  assert.equal(k.permission_mode, 'bypassPermissions');
  assert.equal(k.agent_info.version, '0.117.1');
  assert(k.binding?.external_session_id);
  assert(k.process?.pid && !alive(k.process.pid));
  assert(existsSync(entry.record.claude.event_log));
} else if (scenario === 'r4') {
  const run = await invoke(['worker', 'resume', 'r1', 'r4', 'Which line of a.txt did you change a moment ago, and to what? Answer in one short sentence.']);
  const r4 = key(await task('r4'));
  const r1 = key(await task('r1'));
  const sameSession = r4.binding?.external_session_id === r1.binding?.external_session_id;
  // A configuration directory without the transcript: the adapter must refuse
  // the resume without creating a session or sending a model request.
  const empty = join(root, 'empty-claude-config');
  await mkdir(empty, { recursive: true });
  await writeFile(join(home, 'config.toml'), config().replace(
    `[workers.profiles.claude-ask]`,
    `[workers.profiles.claude.env]\nCLAUDE_CONFIG_DIR = ${toml(empty)}\n[workers.profiles.claude-ask]`,
  ));
  const missing = await invoke(['worker', 'resume', 'r4', 'r4b', 'Say hi.']);
  await writeFile(join(home, 'config.toml'), config());
  const r4b = key(await task('r4b'));
  const projectsDir = join(empty, 'projects');
  const createdSessions = existsSync(projectsDir) ? await readdir(projectsDir, { recursive: true }) : [];
  await save('r4', { resume: { exit: run.code, sameSession, ...r4 }, missing: { exit: missing.code, stderr: missing.stderr.slice(-1500), ...r4b, createdSessions } });
  assert.equal(run.code, 0, run.stderr);
  assert(sameSession);
  assert.equal(r4.termination, 'returned');
  assert.equal(r4.cleanup_confirmed, true);
  assert.equal(r4b.termination, 'failed');
  assert.match(r4b.error, /-32002/);
  assert.deepEqual(r4b.binding, r4.binding);
  assert(!createdSessions.some((name) => String(name).endsWith('.jsonl')));
} else if (scenario === 'r5') {
  const run = start(['worker', 'run', 'claude', 'r5', 'Run ./wait.sh with the Bash tool in the foreground (not in background, timeout 600000 ms; it takes about 5 minutes) and then reply with its output.']);
  let adapterPid;
  let waitProc;
  for (let i = 0; i < 240 && !waitProc; i++) {
    await new Promise((done) => setTimeout(done, 500));
    const entry = (await records()).find((e) => e.record.task_id === 'r5');
    adapterPid = entry?.record.process?.pid;
    waitProc = processTable().find((row) => row.command === '/bin/sh ./wait.sh');
  }
  assert(adapterPid && waitProc, 'wait.sh did not start');
  // A crash of ruagent itself: only the ruagent process is killed.
  run.child.kill('SIGKILL');
  const crashed = await run.completion;
  for (let i = 0; i < 40 && (alive(adapterPid) || alive(waitProc.pid)); i++) {
    await new Promise((done) => setTimeout(done, 250));
  }
  // The Claude Code CLI and MCP servers in the adapter's group exit a few
  // seconds after the adapter; until then the checkout stays occupied.
  for (let i = 0; i < 60 && processTable().some((row) => row.pgid === adapterPid); i++) {
    await new Promise((done) => setTimeout(done, 250));
  }
  const afterCrash = { adapterAlive: alive(adapterPid), waitAlive: alive(waitProc.pid), groupAlive: processTable().some((row) => row.pgid === adapterPid), r5: key(await task('r5')) };
  const next = await invoke(['worker', 'run', 'claude', 'r5b', 'Reply with the single word READY.']);
  const r5 = key(await task('r5'));
  const r5b = key(await task('r5b'));
  const resumed = await invoke(['worker', 'resume', 'r5', 'r5c', 'Reply with the single word RESUMED.']);
  const r5c = key(await task('r5c'));
  await save('r5', { crashed: { signal: crashed.signal }, adapterPid, waitPid: waitProc.pid, afterCrash, r5, r5b: { exit: next.code, ...r5b }, r5c: { exit: resumed.code, stderr: resumed.stderr.slice(-1500), ...r5c } });
  assert(!afterCrash.adapterAlive && !afterCrash.waitAlive && !afterCrash.groupAlive);
  assert.equal(next.code, 0, next.stderr);
  assert.equal(r5.status, 'interrupted');
  assert.equal(r5.cleanup_confirmed, true);
  assert.equal(r5b.cleanup_confirmed, true);
  assert.equal(resumed.code, 0, resumed.stderr);
  assert.equal(r5c.binding?.external_session_id, r5.binding?.external_session_id);
} else if (scenario === 'r6') {
  const run = await invoke(['worker', 'run', 'claude-ask', 'r6', 'Use the Write tool to create a file named r6.txt containing ok. Then reply DONE.']);
  const r6 = key(await task('r6'));
  await save('r6', { exit: run.code, stderr: run.stderr.slice(-1500), ...r6, r6Exists: existsSync(join(project, 'r6.txt')) });
  assert.equal(run.code, 0, run.stderr);
  assert.equal(r6.termination, 'needs_input');
  assert.equal(r6.status, 'interrupted');
  assert.equal(r6.cleanup_confirmed, true);
} else {
  throw new Error(`unknown scenario ${scenario}`);
}

import { spawn } from 'node:child_process';
import { createHash } from 'node:crypto';
import { readFile, mkdir, mkdtemp, rename, access, writeFile } from 'node:fs/promises';
import { join, resolve, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';

const here = dirname(fileURLToPath(import.meta.url));
const { values } = parseArgs({ options: { source: { type: 'string' } } });
const manifestBytes = await readFile(join(here, 'upstream.json'));
const upstream = JSON.parse(manifestBytes);
const patches = await Promise.all(upstream.patches.map(name => readFile(join(here, name))));
const hash = createHash('sha256').update(manifestBytes);
hash.update(await readFile(fileURLToPath(import.meta.url)));
for (const patch of patches) hash.update(patch);
const buildId = `${upstream.commit.slice(0, 12)}-${hash.digest('hex').slice(0, 16)}`;
const cache = resolve(here, '../../target/pi-acp');
const destination = join(cache, buildId);
await mkdir(cache, { recursive: true });
try {
  const built = JSON.parse(await readFile(join(destination, 'build.json'), 'utf8'));
  await access(join(destination, 'source/dist/index.js'));
  console.log(JSON.stringify(built, null, 2));
} catch (error) {
  if (error.code !== 'ENOENT') throw error;
  const staging = await mkdtemp(join(cache, '.building-'));
  const source = join(staging, 'source');
  await run('git', ['clone', '--no-hardlinks', '--no-checkout', values.source ?? upstream.repository, source]);
  await run('git', ['checkout', '--detach', upstream.commit], source);
  for (const name of upstream.patches) {
    await run('git', ['apply', '--check', join(here, name)], source);
    await run('git', ['apply', join(here, name)], source);
  }
  await run('npm', ['ci', '--ignore-scripts', '--no-audit', '--no-fund', '--cache', join(here, '.cache/npm')], source);
  await run('npm', ['run', 'typecheck'], source);
  await run('npm', ['test'], source, { PI_ACP_DATA_DIR: join(staging, 'test-data') });
  const built = {
    buildId, upstream,
    node: process.version,
    command: process.execPath,
    args: [join(destination, 'source/dist/index.js')],
    artifactSha256: createHash('sha256').update(await readFile(join(source, 'dist/index.js'))).digest('hex'),
    supportFiles: { [join(destination, 'source/dist/ownership-preload.cjs')]: createHash('sha256').update(await readFile(join(source, 'dist/ownership-preload.cjs'))).digest('hex') },
  };
  await writeFile(join(staging, 'build.json'), JSON.stringify(built, null, 2) + '\n');
  await rename(staging, destination);
  console.log(JSON.stringify(built, null, 2));
}

async function run(command, args, cwd = here, extraEnv = {}) {
  await new Promise((resolve, reject) => {
    const child = spawn(command, args, { cwd, stdio: 'inherit', env: { ...process.env, ...extraEnv } });
    child.once('error', reject);
    child.once('exit', code => code === 0 ? resolve() : reject(new Error(`${command} exited ${code}`)));
  });
}

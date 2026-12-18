// Regression checks for the controlled local-open implementation:
//  (a) the real production front-end classification (src/ui/common/openable.ts,
//      imported verbatim — no regex extraction, no eval): isOpenableHref accepts
//      only full http(s) URLs; parseLocalPathHref accepts single-/ hrefs and
//      decodes percent-encoding exactly once, rejecting everything else;
//  (b) capabilities/main.json: opener:allow-open-path is GONE (the glob scope
//      could not reach dotfiles and had no file-type decisions), the shell's
//      controlled open_local_path command is granted, and allow-open-url plus
//      allow-reveal-item-in-dir are unchanged.
import { readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';
import { dirname, join, resolve } from 'node:path';
import { build } from 'vite';
import { mkdir, mkdtemp, rm } from 'node:fs/promises';
import { spawnSync } from 'node:child_process';

const root = join(dirname(fileURLToPath(import.meta.url)), '..');
let failures = 0;

function check(name, ok, detail = '') {
  console.log(`${ok ? 'PASS' : 'FAIL'} ${name}${detail ? ` — ${detail}` : ''}`);
  if (!ok) failures += 1;
}

// --- (b) capability static shape ---
const cap = JSON.parse(readFileSync(join(root, 'src-tauri/capabilities/main.json'), 'utf8'));
const permissions = cap.permissions;
if (!Array.isArray(permissions)) {
  check('main.json permissions is an array', false);
  process.exit(1);
}

const openUrlEntries = permissions.filter(
  p => typeof p === 'object' && p !== null && p.identifier === 'opener:allow-open-url',
);
check('opener:allow-open-url present exactly once as a scoped object', openUrlEntries.length === 1);
if (openUrlEntries.length === 1) {
  const allow = openUrlEntries[0].allow;
  const urls = Array.isArray(allow) ? allow.map(e => e.url).sort() : [];
  check(
    'allow set is exactly https://* and http://*',
    urls.length === 2 && urls[0] === 'http://*' && urls[1] === 'https://*' &&
      allow.every(e => Object.keys(e).length === 1),
    JSON.stringify(allow),
  );
  check('no "with" key on the entry', !('with' in openUrlEntries[0]));
  check('no bare-string opener:allow-open-url alongside',
    !permissions.includes('opener:allow-open-url'));
}

check('opener:allow-open-path does not exist anywhere',
  !permissions.some(
    p => p === 'opener:allow-open-path' ||
      (typeof p === 'object' && p !== null && p.identifier === 'opener:allow-open-path'),
  ));
check('allow-open-local-path granted (the controlled command)',
  permissions.includes('allow-open-local-path'));
check('opener:allow-reveal-item-in-dir unchanged',
  permissions.includes('opener:allow-reveal-item-in-dir'));

// --- (a) production classification, imported verbatim via vite SSR ---
const testSource = `
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { isOpenableHref, parseLocalPathHref } from '../src/ui/common/openable';
const samples = [
  ['https://apps.apple.com/app/id497799835', true],
  ['http://a.b/c', true],
  ['https://example.com/x?y=1#z', true],
  ['HTTPS://EXAMPLE.COM', true],
  ['https:foo', false],
  ['http:/foo', false],
  ['mailto:x@y.z', false],
  ['tel:+1234567890', false],
  ['file:///etc', false],
  ['custom-scheme://x', false],
  ['javascript:alert(1)', false],
];
test('production isOpenableHref classification', () => {
  for (const [input, expected] of samples) {
    assert.equal(isOpenableHref(input), expected, input);
  }
});
const localSamples = [
  ['/Users/x/.ruagent/config.toml', '/Users/x/.ruagent/config.toml'],
  ['/x/y.toml:12', '/x/y.toml:12'],
  // Chinese and spaces arrive percent-encoded; decoding once restores them.
  ['/Users/cx/%E4%B8%AD%E6%96%87%20%E7%9B%AE%E5%BD%95/a%20b.md', '/Users/cx/中文 目录/a b.md'],
  ['//evil', null],
  ['/x%zz', null],
  ['javascript:alert(1)', null],
  ['file:///etc', null],
  ['https://example.com/x', null],
  ['~/x.md', null],
  ['relative/path.md', null],
  ['', null],
];
test('production parseLocalPathHref classification', () => {
  for (const [input, expected] of localSamples) {
    assert.equal(parseLocalPathHref(input), expected, JSON.stringify(input));
  }
});
`;

const outBase = process.env.RUAGENT_OPENER_TEST_OUT ?? resolve(root, '../target/night1128-accept/opener-test');
await mkdir(dirname(outBase), { recursive: true });
const directory = await mkdtemp(join(outBase + '-'));
try {
  const testFile = join(directory, 'openable.test.ts');
  const { writeFile } = await import('node:fs/promises');
  await writeFile(testFile, testSource.replace("../src/ui/common/openable", resolve(root, 'src/ui/common/openable')));
  await build({
    configFile: false,
    root,
    ssr: { noExternal: true },
    build: {
      ssr: testFile,
      outDir: directory,
      emptyOutDir: false,
      rollupOptions: { output: { entryFileNames: 'openable.test.mjs' } },
      logLevel: 'silent',
    },
    logLevel: 'silent',
  });
  const result = spawnSync(process.execPath, ['--test', join(directory, 'openable.test.mjs')], {
    encoding: 'utf8',
  });
  check('production classification samples all pass',
    result.status === 0,
    result.status === 0 ? '' : (result.stderr || result.stdout || '').trim().split('\n').slice(0, 6).join(' | '));
} finally {
  await rm(directory, { recursive: true, force: true });
}

// --- (c) the REAL Markdown component, full production pipeline SSR ---
// tests/markdown_links.test.ts renders the production Markdown through
// remark → sanitize → the local-link marker → harden → the Link and
// InlineCode components, in static AND streaming mode. It is the
// regression harness for everything the plain classification cannot
// see: harden's rewriting of //host/./../ hrefs into root paths, the
// blocked-link inline-code escape hatch, and the inline-code DOM shape.
{
  const markdown = spawnSync(
    process.execPath,
    [join(root, 'scripts/test-delegation.mjs'), join(root, 'tests/markdown_links.test.ts')],
    { encoding: 'utf8' },
  );
  check('production Markdown SSR regressions pass (static + streaming)',
    markdown.status === 0,
    markdown.status === 0
      ? ''
      : (markdown.stderr || markdown.stdout || '').trim().split('\n').slice(0, 8).join(' | '));
}

console.log(failures === 0 ? '\nAll checks passed.' : `\n${failures} check(s) failed.`);
process.exit(failures === 0 ? 0 : 1);

// Generic SSR unit-test runner for the pure-logic suites in desktop/tests:
// vite SSR-bundles ONE entry file (production sources use bundler-style
// extensionless imports, so plain node cannot resolve the chain) and runs
// the bundle with node --test. Output goes to a private mkdtemp directory
// that is always removed afterwards — no fixed output path, no leftovers.
//
// Usage: node scripts/test-delegation.mjs <test-file>
//   node scripts/test-delegation.mjs tests/delegation_rows_tests.ts
//   node scripts/test-delegation.mjs tests/undoConfirm.test.ts
//   node scripts/test-delegation.mjs tests/render_inputs.test.ts
// Tests that import only extension-qualified pure modules may also run
// directly with `node --test <file>` (Node 26 type stripping).
import { build } from 'vite';
import { mkdtemp, rm } from 'node:fs/promises';
import { existsSync } from 'node:fs';
import { spawnSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { resolve, join, basename } from 'node:path';
import { tmpdir } from 'node:os';

const root = fileURLToPath(new URL('..', import.meta.url));
const entryArg = process.argv[2];
if (!entryArg) {
  console.error('usage: node scripts/test-delegation.mjs <test-file, e.g. tests/delegation_rows_tests.ts>');
  process.exit(2);
}
const entry = resolve(root, entryArg);
if (!existsSync(entry)) {
  console.error(`test file not found: ${entry}`);
  process.exit(2);
}

const directory = await mkdtemp(join(tmpdir(), 'ruagent-ui-test-'));
try {
  await build({
    configFile: false,
    root,
    ssr: { noExternal: true },
    build: {
      ssr: entry,
      outDir: directory,
      emptyOutDir: false,
      rollupOptions: { output: { entryFileNames: 'bundle.test.mjs' } },
    },
    logLevel: 'silent',
  });
  const result = spawnSync(process.execPath, ['--test', join(directory, 'bundle.test.mjs')], {
    stdio: 'inherit',
  });
  if (result.error) throw result.error;
  if (result.signal) throw new Error(`Node tests terminated by ${result.signal}`);
  process.exitCode = result.status;
} finally {
  await rm(directory, { recursive: true, force: true });
}

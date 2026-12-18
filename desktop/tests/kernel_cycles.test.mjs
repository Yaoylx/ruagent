// Fixture tests for scripts/check-kernel-cycles.mjs: synthetic module
// trees exercising every edge form the checker must see, plus the real
// desktop/src tree. The checker is a subprocess CLI — its contract is
// (exit code, stderr report), so the tests assert exactly that.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, mkdirSync, writeFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, dirname } from 'node:path';
import { fileURLToPath } from 'node:url';
import { spawnSync } from 'node:child_process';

const checker = fileURLToPath(new URL('../scripts/check-kernel-cycles.mjs', import.meta.url));
const realSrc = fileURLToPath(new URL('../src', import.meta.url));

function run(root) {
  const result = spawnSync(process.execPath, [checker, root], { encoding: 'utf8' });
  return { status: result.status, stderr: result.stderr, stdout: result.stdout };
}

// Build a synthetic src tree: entries of { relpath: contents }.
function makeTree(entries) {
  const root = mkdtempSync(join(tmpdir(), 'kernel-cycles-fixture-'));
  for (const [rel, contents] of Object.entries(entries)) {
    const path = join(root, rel);
    mkdirSync(dirname(path), { recursive: true });
    writeFileSync(path, contents);
  }
  return root;
}

function cleanup(root) {
  rmSync(root, { recursive: true, force: true });
}

test('acyclic tree passes', () => {
  const root = makeTree({
    'kernel/a.ts': "import { b } from './b';\nexport const a = b;\n",
    'kernel/b.ts': "export const b = 1;\n",
    'ui/c.ts': "import { a } from '../kernel/a';\nexport const c = a;\n",
  });
  try {
    const r = run(root);
    assert.equal(r.status, 0, `acyclic tree must pass, stderr: ${r.stderr}`);
    assert.equal(r.stderr, '', 'no cycle report expected');
  } finally {
    cleanup(root);
  }
});

test('a plain runtime import cycle through kernel fails', () => {
  const root = makeTree({
    'kernel/a.ts': "import { b } from './b';\nexport const a = b;\n",
    'kernel/b.ts': "import { a } from './a';\nexport const b = a;\n",
  });
  try {
    const r = run(root);
    assert.equal(r.status, 1, 'kernel cycle must exit 1');
    assert.match(r.stderr, /kernel cycle/);
  } finally {
    cleanup(root);
  }
});

test('a cycle closed only by a side-effect import fails', () => {
  // The DFS-only predecessor missed exactly this shape: the closing
  // edge is a bare `import './a'` with no bindings.
  const root = makeTree({
    'kernel/a.ts': "import { b } from './b';\nexport const a = b;\n",
    'kernel/b.ts': "import './a';\nexport const b = 1;\n",
  });
  try {
    const r = run(root);
    assert.equal(r.status, 1, 'side-effect-closed cycle must exit 1');
    assert.match(r.stderr, /kernel cycle/);
  } finally {
    cleanup(root);
  }
});

test('a cycle closed only by a runtime re-export fails', () => {
  const root = makeTree({
    'kernel/a.ts': "import { b } from './b';\nexport const a = b;\n",
    'kernel/b.ts': "export { a } from './a';\nexport const b = 1;\n",
  });
  try {
    const r = run(root);
    assert.equal(r.status, 1, 're-export-closed cycle must exit 1');
    assert.match(r.stderr, /kernel cycle/);
  } finally {
    cleanup(root);
  }
});

test('star and namespace re-exports count as edges', () => {
  const root = makeTree({
    'kernel/a.ts': "import { b } from './b';\nexport const a = b;\n",
    'kernel/b.ts': "export * from './a';\nexport const b = 1;\n",
  });
  try {
    const r = run(root);
    assert.equal(r.status, 1, 'star re-export must close the cycle');
  } finally {
    cleanup(root);
  }
  const root2 = makeTree({
    'kernel/a.ts': "import { b } from './b';\nexport const a = b;\n",
    'kernel/b.ts': "export * as ns from './a';\nexport const b = 1;\n",
  });
  try {
    const r = run(root2);
    assert.equal(r.status, 1, 'namespace re-export must close the cycle');
  } finally {
    cleanup(root2);
  }
});

test('multiline imports count as edges', () => {
  const root = makeTree({
    'kernel/a.ts': "import {\n  b,\n} from './b';\nexport const a = b;\n",
    'kernel/b.ts': "import { a } from './a';\nexport const b = a;\n",
  });
  try {
    const r = run(root);
    assert.equal(r.status, 1, 'multiline import must close the cycle');
  } finally {
    cleanup(root);
  }
});

test('import type and export type do not count', () => {
  const root = makeTree({
    'kernel/a.ts': "import type { B } from './b';\nexport const a = 1;\n",
    'kernel/b.ts': "import type { A } from './a';\nexport type B = { a: number };\nexport const b = 1;\n",
  });
  try {
    const r = run(root);
    assert.equal(r.status, 0, `type-only edges must erase, stderr: ${r.stderr}`);
  } finally {
    cleanup(root);
  }
  const root2 = makeTree({
    'kernel/a.ts': "import { b } from './b';\nexport const a = b;\n",
    'kernel/b.ts': "export type { A } from './a';\nexport const b = 1;\n",
  });
  try {
    const r = run(root2);
    assert.equal(r.status, 0, 'type-only re-export must not close a cycle');
  } finally {
    cleanup(root2);
  }
});

test('a cycle entirely outside kernel does not fail the check', () => {
  const root = makeTree({
    'kernel/k.ts': "export const k = 1;\n",
    'ui/a.ts': "import { b } from './b';\nexport const a = b;\n",
    'ui/b.ts': "import { a } from './a';\nexport const b = a;\n",
  });
  try {
    const r = run(root);
    assert.equal(r.status, 0, 'non-kernel cycles warn but must not fail');
    assert.match(r.stderr, /non-kernel cycle/);
  } finally {
    cleanup(root);
  }
});

test('a cycle passing through kernel and ui fails', () => {
  const root = makeTree({
    'kernel/a.ts': "import { u } from '../ui/u';\nexport const a = u;\n",
    'ui/u.ts': "import { a } from '../kernel/a';\nexport const u = a;\n",
  });
  try {
    const r = run(root);
    assert.equal(r.status, 1, 'a cycle involving any kernel file must exit 1');
  } finally {
    cleanup(root);
  }
});

test('a kernel self-loop edge fails', () => {
  const root = makeTree({
    'kernel/a.ts': "import './a';\nexport const a = 1;\n",
  });
  try {
    const r = run(root);
    assert.equal(r.status, 1, 'a self-loop is a cycle of one');
    assert.match(r.stderr, /kernel cycle/);
  } finally {
    cleanup(root);
  }
});

test('two disjoint kernel SCCs are both reported', () => {
  const root = makeTree({
    'kernel/a.ts': "import { b } from './b';\nexport const a = b;\n",
    'kernel/b.ts': "import { a } from './a';\nexport const b = a;\n",
    'kernel/c.ts': "import { d } from './d';\nexport const c = d;\n",
    'kernel/d.ts': "import { c } from './c';\nexport const d = c;\n",
  });
  try {
    const r = run(root);
    assert.equal(r.status, 1);
    const reports = r.stderr.trim().split('\n').filter(l => l.startsWith('kernel cycle'));
    assert.equal(reports.length, 2, 'Tarjan must partition both SCCs exactly');
  } finally {
    cleanup(root);
  }
});

test('the DFS-miss shape — kernel inside one larger SCC — fails', () => {
  // The exact third fixture of the audit: a -> b, a -> kernel/k,
  // b -> a, kernel/k -> b. A traversal-order back-edge search finishes
  // b first and reports only a <-> b, never attributing kernel/k to a
  // cycle; Tarjan partitions { a, b, kernel/k } as one SCC because k
  // reaches a through b and a reaches k directly.
  const root = makeTree({
    'a.ts': "import { b } from './b';\nimport { k } from './kernel/k';\nexport const a = b + k;\n",
    'b.ts': "import { a } from './a';\nexport const b = a;\n",
    'kernel/k.ts': "import { b } from '../b';\nexport const k = b;\n",
  });
  try {
    const r = run(root);
    assert.equal(r.status, 1, 'the SCC involving kernel/k must exit 1');
    assert.match(r.stderr, /kernel\/k/);
  } finally {
    cleanup(root);
  }
});

test('a compact import without whitespace still closes a cycle', () => {
  // Audit final-review round-2 graph `compact`: the regex anchored at
  // whitespace never matched `import{value}from'../outside.ts';` even
  // though node executes the cycle for real.
  const root = makeTree({
    'kernel/entry.ts': "import{value}from'../outside.ts';\nexport const entry = value;\n",
    'outside.ts': "import './kernel/entry.ts';\nexport const value = 1;\n",
  });
  try {
    const r = run(root);
    assert.equal(r.status, 1, 'the compact runtime cycle must exit 1');
    assert.match(r.stderr, /kernel cycle/);
  } finally {
    cleanup(root);
  }
});

test('an import sharing its line with other statements still closes a cycle', () => {
  // Audit graph `sameLine`: `export const start = 1; import '../x';`
  // never began a line, so the regex missed the runtime edge entirely.
  const root = makeTree({
    'kernel/entry.ts': "export const start = 1; import '../outside.ts';\n",
    'outside.ts': "import './kernel/entry.ts';\n",
  });
  try {
    const r = run(root);
    assert.equal(r.status, 1, 'the same-line runtime cycle must exit 1');
    assert.match(r.stderr, /kernel cycle/);
  } finally {
    cleanup(root);
  }
});

test('a quoted apostrophe inside a comment does not swallow a real import', () => {
  // Audit graph `quotedComment`: the line comment inside the multiline
  // import contains `caller's` — a quote character that unbalanced the
  // regex quote matching and hid the real specifier.
  const root = makeTree({
    'kernel/entry.ts': "import {\n  // reads the caller's value\n  value\n} from '../outside.ts';\nexport const entry = value;\n",
    'outside.ts': "import './kernel/entry.ts';\nexport const value = 1;\n",
  });
  try {
    const r = run(root);
    assert.equal(r.status, 1, 'the cycle must exit 1 despite the quoted comment');
    assert.match(r.stderr, /kernel cycle/);
  } finally {
    cleanup(root);
  }
});

test('an import spelled inside a block comment is not an edge', () => {
  // Audit graph `commentOnly`: the only `import '../outside.ts'` lives
  // inside a block comment — node never loads outside.ts through it,
  // so the checker must not report a phantom cycle.
  const root = makeTree({
    'kernel/entry.ts': "/*\n  import '../outside.ts';\n*/\nexport const entry = 1;\n",
    'outside.ts': "export const value = 1;\n",
  });
  try {
    const r = run(root);
    assert.equal(r.status, 0, `comment-only imports must not fail, stderr: ${r.stderr}`);
    assert.equal(r.stderr, '', 'no phantom cycle report expected');
  } finally {
    cleanup(root);
  }
});

test('a default import literally named type closes a cycle', () => {
  // Audit final-review round-3 graph `defaultType`: in
  // `import type from '../outside'` the word `type` is the RUNTIME
  // default binding (tsc agrees: usable as a value without error),
  // because `from` is followed by the string literal — the edge must
  // count. Checked both without and with the `.ts` suffix.
  for (const suffix of ['', '.ts']) {
    const root = makeTree({
      'kernel/entry.ts': `import type from '../outside${suffix}';\nconsole.log('ran entry', type);\n`,
      'outside.ts': `import './kernel/entry${suffix}';\nexport default 7;\n`,
    });
    try {
      const r = run(root);
      assert.equal(r.status, 1,
        `the default-type runtime cycle must exit 1 (suffix ${JSON.stringify(suffix)})`);
      assert.match(r.stderr, /kernel cycle/);
    } finally {
      cleanup(root);
    }
  }
});

test('a regex character class containing slash-star is not a comment', () => {
  // Audit final-review round-3 graph `regexClass`: the `/*` inside
  // `/[/*]/` is regex text, never a block-comment opener — the real
  // side-effect import after it must still be extracted.
  const root = makeTree({
    'kernel/entry.ts': "export const special = /[/*]/;\nimport '../outside';\nconsole.log('ran entry');\n",
    'outside.ts': "import './kernel/entry';\nexport default 7;\n",
  });
  try {
    const r = run(root);
    assert.equal(r.status, 1, 'the regexClass runtime cycle must exit 1');
    assert.match(r.stderr, /kernel cycle/);
  } finally {
    cleanup(root);
  }
});

test('a comma after import type makes it the runtime default binding', () => {
  // `import type, { a } from '../outside'` — the comma after `type`
  // makes `type` the runtime default binding (tsc agrees), so the edge
  // must count even though it begins with the two words `import type`.
  const root = makeTree({
    'kernel/entry.ts': "import type, { a } from '../outside';\nconsole.log(type, a);\n",
    'outside.ts': "import './kernel/entry';\nexport const a = 1;\nexport default 7;\n",
  });
  try {
    const r = run(root);
    assert.equal(r.status, 1, 'the comma-form runtime cycle must exit 1');
    assert.match(r.stderr, /kernel cycle/);
  } finally {
    cleanup(root);
  }
});

test('a genuine type-only default import does not count as an edge', () => {
  // `import type Foo from '../outside'` IS type-only (identifier after
  // `type` followed by `from`, tsc error TS1361 when used as a value).
  // The reverse edge is a REAL runtime import — the discriminating
  // shape (audit round-4 non-blocking suggestion): if the type-only
  // forward edge were ever misread as runtime, the two edges would
  // close a cycle here, so exit 0 proves the single type edge erases.
  const root = makeTree({
    'kernel/entry.ts': "import type Foo from '../outside';\nexport const entry: Foo | null = null;\nconsole.log('ran entry');\n",
    'outside.ts': "import './kernel/entry';\nexport default class Foo {}\n",
  });
  try {
    const r = run(root);
    assert.equal(r.status, 0,
      'a one-sided type-only import must never close a cycle, stderr: '
      + r.stderr);
    assert.equal(r.stderr, '', 'no phantom cycle report expected');
  } finally {
    cleanup(root);
  }
});

test('a regex as the braceless control-statement body still closes a cycle', () => {
  // Audit final-review round-4 graph: the `)` of the `if` condition
  // ends a CONTROL head, so `/[/*]/` is a regex literal — never a
  // division, and never the start of a block comment swallowing the
  // real import. Both the suffixless and the `.ts`-suffixed spelling
  // are real, executable cycles.
  for (const suffix of ['', '.ts']) {
    const root = makeTree({
      'kernel/entry.ts': `if (true) /[/*]/.test('*') && console.log('matched');\nimport '../outside${suffix}';\nconsole.log('ran entry');\n`,
      'outside.ts': `import './kernel/entry${suffix}';\nexport default 7;\n`,
    });
    try {
      const r = run(root);
      assert.equal(r.status, 1,
        `the braceless-control regex cycle must exit 1 (suffix ${JSON.stringify(suffix)})`);
      assert.match(r.stderr, /kernel cycle/);
    } finally {
      cleanup(root);
    }
  }
});

test('a regex inside a braced control body still closes a cycle', () => {
  const root = makeTree({
    'kernel/entry.ts': "if (true) { /[/*]/.test('*'); }\nimport '../outside';\n",
    'outside.ts': "import './kernel/entry';\nexport default 7;\n",
  });
  try {
    const r = run(root);
    assert.equal(r.status, 1, 'the braced-control regex cycle must exit 1');
    assert.match(r.stderr, /kernel cycle/);
  } finally {
    cleanup(root);
  }
});

test('a regex following a statement block still closes a cycle', () => {
  // `}` after a statement block is followed by a fresh statement,
  // which may open with a regex literal — the fallback that keeps
  // `if (x) { ok(); } /[/*]/.test('*')` from being misread.
  const root = makeTree({
    'kernel/entry.ts': "function ok() {}\nif (true) { ok(); } /[/*]/.test('*');\nimport '../outside';\n",
    'outside.ts': "import './kernel/entry';\nexport default 7;\n",
  });
  try {
    const r = run(root);
    assert.equal(r.status, 1, 'the block-then-regex cycle must exit 1');
    assert.match(r.stderr, /kernel cycle/);
  } finally {
    cleanup(root);
  }
});

test('division after ordinary parentheses never opens a regex or a comment', () => {
  // The negative control: `(1 + 2) / 3` is arithmetic — `/` after a
  // plain `)` divides, and the only `import` lives inside a block
  // comment, so no edge exists at all.
  const root = makeTree({
    'kernel/entry.ts': "const x = (1 + 2) / 3;\n/* import '../outside'; */\nexport const entry = x;\n",
    'outside.ts': "export default 7;\n",
  });
  try {
    const r = run(root);
    assert.equal(r.status, 0,
      `ordinary-paren division must not fail, stderr: ${r.stderr}`);
    assert.equal(r.stderr, '', 'no phantom cycle report expected');
  } finally {
    cleanup(root);
  }
});

test('the real desktop/src tree is cycle-free through kernel', () => {
  const r = run(realSrc);
  assert.equal(r.status, 0, `the real tree must pass, stderr: ${r.stderr}`);
});

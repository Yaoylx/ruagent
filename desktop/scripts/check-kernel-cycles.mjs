// Fails when a runtime import cycle passes through src/kernel/.
//
// Edge model (audit M4 desktop blocker): every edge the runtime module
// loader would follow counts —
//   - `import ... from './x'`   (runtime imports, multiline included)
//   - `import './x'`            (side-effect imports — the DFS misses
//                                cycles whose only closing edge is a
//                                bare side-effect import)
//   - `export ... from './x'`   (runtime re-exports — a re-exported
//                                module IS loaded at runtime, so it
//                                closes cycles exactly like an import)
// `import type`/`export type` statements erase at compile time and do
// not count. Relative specifiers only — package imports can never form
// a cycle inside src/.
//
// The scan is token-based (audit M4 final-review round-2 blocker 5):
// a small lexer produces a token stream with line/block comments and
// string/template literal CONTENTS removed, so an `import` spelled
// inside a comment or a string is never an edge, while statements in
// any compact shape — no space after the keyword, mid-line after a
// semicolon, comment lines inside the braces of a multiline import —
// parse exactly. Import/export declarations are module-top-level
// constructs, so a keyword in a nested position can never complete the
// statement grammar; the uniform token scan extracts edges only where
// the static statement grammar matches.
//
// Detection is Tarjan's SCC decomposition rather than a DFS back-edge
// search: a back-edge report depends on traversal order and can miss
// or duplicate strongly connected components, while the SCC partition
// is exact — every SCC of size > 1 is a cycle, and a self-loop edge
// (a file importing itself) is a cycle of one.
//
// Usage: node scripts/check-kernel-cycles.mjs [src-root]
//   src-root defaults to ../src relative to this script; the fixture
//   tests pass their own trees. Exit 1 when any SCC of size > 1 — or
//   any self-loop — involves a file under src/kernel/.
import { readFileSync, readdirSync, statSync, existsSync } from 'node:fs';
import { dirname, join, resolve, relative } from 'node:path';
import { fileURLToPath } from 'node:url';

const src = resolve(process.argv[2] ?? join(dirname(fileURLToPath(import.meta.url)), '../src'));
const kernelRoot = join(src, 'kernel');

const IDENT_START = /[A-Za-z_$]/;
const IDENT_PART = /[A-Za-z0-9_$]/;

// Keywords after which a `/` opens a regular expression literal rather
// than dividing — the expression positions of the ECMAScript grammar.
const REGEX_KEYWORDS = new Set([
  'return', 'case', 'throw', 'in', 'of', 'typeof', 'void', 'delete',
  'new', 'await', 'yield', 'else', 'do', 'export', 'default', 'instanceof',
]);
// Keywords whose parenthesized head is a control condition: the `)`
// closing it is followed by a STATEMENT, never by a continuation of
// the expression — so a `/` there can only open a regex literal. Kept
// deliberately minimal: `switch`/`catch` behave identically and cost
// nothing to include; everything else (`(x)` calls, arithmetic) is a
// value position where `/` divides.
const CONTROL_HEAD_KEYWORDS = new Set(['if', 'while', 'for', 'with', 'switch', 'catch']);
// Single-character punctuation tokens after which a regex literal may
// start. Tokens are single characters in this lexer, so multi-char
// operators are covered by their final character: `=>` ends in `>`,
// `&&` in `&`, `??` in `?`. `)`, `]` and `}` are deliberately absent —
// they close subexpressions where `/` divides far more often than it
// opens a regex, and the fallback scan below can never swallow a
// newline either way, so edge extraction is unaffected by the residue.
const REGEX_PUNCTS = new Set([
  '=', '(', '[', '{', ',', ';', ':', '?', '!', '~', '+', '-', '*',
  '%', '&', '|', '^', '<', '>',
]);

// Tokenizes one source file into
//   { kind: 'ident'|'string'|'template'|'punct', text, value? }
// `value` is the literal content of a string token. Comments and
// whitespace never produce tokens. One string literal is one token;
// template literal TEXT (backtick-delimited chunks) is `template`
// tokens whose contents never leak keywords, while the code inside
// `${ … }` substitutions is scanned as ordinary code — mode switching
// is explicit and nest-safe: entering a template pushes 'template',
// `${` inside it pushes 'code' with brace depth 0, and the `}` that
// closes the substitution (depth already 0) pops back to the template.
function tokenize(text, tsx = false) {
  const tokens = [];
  const n = text.length;
  let i = 0;
  const modes = ['code'];
  const depths = [0];
  const mode = () => modes[modes.length - 1];

  const pushTemplateMode = () => {
    modes.push('template');
    depths.push(0);
  };
  const popMode = () => {
    modes.pop();
    depths.pop();
  };

  // Consumes template text starting at i (just past the '`' or '}'
  // that opened/resumed it) up to and including the next '`' or '${'.
  const readTemplateChunk = () => {
    const start = i;
    while (i < n) {
      const c = text[i];
      if (c === '\\') {
        i += 2;
        continue;
      }
      if (c === '`') {
        tokens.push({ kind: 'template', text: text.slice(start, i + 1) });
        i += 1;
        popMode();
        return;
      }
      if (c === '$' && text[i + 1] === '{') {
        tokens.push({ kind: 'template', text: text.slice(start, i + 2) });
        i += 2;
        modes.push('code');
        depths.push(0);
        return;
      }
      i += 1;
    }
    // Unterminated template: the rest of the file is template text.
    tokens.push({ kind: 'template', text: text.slice(start, n) });
    popMode();
  };

  // Consumes a single- or double-quoted string starting at i; returns
  // its decoded-enough content (escape pairs kept verbatim — edge
  // extraction only needs the raw spelling for the relative test).
  const readString = () => {
    const quote = text[i];
    let j = i + 1;
    let value = '';
    while (j < n) {
      const c = text[j];
      if (c === '\\') {
        value += text.slice(j, j + 2);
        j += 2;
        continue;
      }
      if (c === quote) break;
      if (c === '\n') break; // unterminated — never valid, stop cleanly
      value += c;
      j += 1;
    }
    tokens.push({ kind: 'string', text: text.slice(i, j + 1), value });
    i = Math.min(j + 1, n);
  };

  // Parenthesis classifier (audit M4 final-review round-4 blocker):
  // a `/` after `)` divides whenever the parens wrap a VALUE — a call,
  // a grouping, arithmetic — but the condition parens of a control
  // statement end exactly where its body statement begins, and that
  // statement can start with a regex literal: `if (x) /re/.test(y)`.
  // One boolean per `(`, pushed at scan time, popped into the matching
  // `)` token as `closesControlHead`.
  const parenStack = [];
  const isControlHeadOpen = () => {
    const last = tokens[tokens.length - 1];
    if (!last || last.kind !== 'ident') return false;
    if (CONTROL_HEAD_KEYWORDS.has(last.text)) return true;
    // `for await (` — the `await` immediately before the paren, with
    // `for` before it, is the async iteration control head.
    if (last.text === 'await') {
      const before = tokens[tokens.length - 2];
      return Boolean(before && before.kind === 'ident' && before.text === 'for');
    }
    return false;
  };

  // True when a `/` at the current position may open a regex literal,
  // judged from the last emitted token.
  const regexPositionAllowed = () => {
    const last = tokens[tokens.length - 1];
    if (!last) return true; // file start
    if (last.kind === 'template') {
      // Inside a substitution right at its `${` opening the position
      // is an expression start; after a CLOSED template the `/`
      // divides.
      return last.text.endsWith('${');
    }
    if (last.kind === 'ident') return REGEX_KEYWORDS.has(last.text);
    if (last.kind === 'punct') {
      if (last.text === ')') {
        // Only the close of a control-statement condition is followed
        // by a fresh statement — the sole `)` after which a regex may
        // open. Every other `)` is a value position: division.
        return last.closesControlHead === true;
      }
      if (last.text === '}') {
        // A statement block's close is likewise followed by a fresh
        // statement, which may begin with a regex literal:
        // `if (x) { ok(); } /re/.test(y)`. An object literal's close
        // is a value position, but the read attempt below can never
        // consume past the line end, so the residue is harmless either
        // way. In .tsx the `/>` of a self-closing element is exempted
        // at the read site.
        return true;
      }
      return REGEX_PUNCTS.has(last.text);
    }
    return false; // string / regex operand — division
  };

  // Attempts to consume a regex literal starting at the `/` at i.
  // Tracks character classes and escapes so `/` inside `[...]` never
  // terminates the literal and `\/ never does either; `/*` or `//`
  // inside the literal are regex text, never comment openers. A regex
  // may not span an unescaped newline: when no closing `/` exists
  // before the line end the scan FAILS WITHOUT CONSUMING and the `/`
  // falls back to an ordinary operator token, so neither multiline
  // code nor JSX text is ever swallowed. Returns true when consumed.
  const readRegexLiteral = () => {
    let j = i + 1;
    let inClass = false;
    while (j < n) {
      const ch = text[j];
      if (ch === '\\') {
        j += 2;
        continue;
      }
      if (ch === '\n' || ch === '\r') return false;
      if (inClass) {
        if (ch === ']') inClass = false;
        j += 1;
        continue;
      }
      if (ch === '[') {
        inClass = true;
        j += 1;
        continue;
      }
      if (ch === '/') {
        // Closing slash — consume the flag letters and emit one token.
        let k = j + 1;
        while (k < n && IDENT_PART.test(text[k])) k += 1;
        tokens.push({ kind: 'regex', text: text.slice(i, k) });
        i = k;
        return true;
      }
      j += 1;
    }
    return false;
  };

  while (i < n) {
    if (mode() === 'template') {
      readTemplateChunk();
      continue;
    }
    const c = text[i];
    if (c === ' ' || c === '\t' || c === '\n' || c === '\r') {
      i += 1;
      continue;
    }
    if (c === '/' && text[i + 1] === '/') {
      while (i < n && text[i] !== '\n') i += 1;
      continue;
    }
    if (c === '/' && text[i + 1] === '*') {
      i += 2;
      while (i < n && !(text[i] === '*' && text[i + 1] === '/')) i += 1;
      i = Math.min(i + 2, n);
      continue;
    }
    if (c === '/') {
      // A lone `/` is either division or the opening of a regex
      // literal. The previous significant token decides: expression
      // positions (operators, separators, expression keywords, file
      // start, the `${` of a template substitution) open regexes;
      // operands (identifiers, literals, `)`, `]`, `}`) divide. In
      // .tsx files the `</name` of a closing JSX tag is NEVER a regex
      // — guarded by adjacency plus a tag-name first character.
      if (regexPositionAllowed()) {
        const tsxClosingTag = tsx
          && i > 0 && text[i - 1] === '<'
          && IDENT_START.test(text[i + 1] ?? '');
        // In .tsx the `/>` closing a self-closing element is markup,
        // never a regex — adjacency to `>` plus the raw lookbehind.
        const tsxSelfClose = tsx
          && i > 0 && text[i - 1] === '>';
        if (!tsxClosingTag && !tsxSelfClose && readRegexLiteral()) continue;
      }
      tokens.push({ kind: 'punct', text: c });
      i += 1;
      continue;
    }
    if (c === "'" || c === '"') {
      readString();
      continue;
    }
    if (c === '`') {
      i += 1;
      pushTemplateMode();
      continue;
    }
    if (IDENT_START.test(c)) {
      let j = i + 1;
      while (j < n && IDENT_PART.test(text[j])) j += 1;
      tokens.push({ kind: 'ident', text: text.slice(i, j) });
      i = j;
      continue;
    }
    if (c === '{') {
      depths[depths.length - 1] += 1;
      tokens.push({ kind: 'punct', text: c });
      i += 1;
      continue;
    }
    if (c === '}') {
      if (depths[depths.length - 1] === 0 && modes.length > 1 && mode() === 'code') {
        // This `}` closes the `${ … }` substitution: resume template
        // text after it.
        popMode();
        i += 1;
        continue;
      }
      depths[depths.length - 1] = Math.max(0, depths[depths.length - 1] - 1);
      tokens.push({ kind: 'punct', text: c });
      i += 1;
      continue;
    }
    if (c === '(') {
      parenStack.push(isControlHeadOpen());
      tokens.push({ kind: 'punct', text: c });
      i += 1;
      continue;
    }
    if (c === ')') {
      tokens.push({ kind: 'punct', text: c, closesControlHead: Boolean(parenStack.pop()) });
      i += 1;
      continue;
    }
    tokens.push({ kind: 'punct', text: c });
    i += 1;
  }
  return tokens;
}

// Extracts every runtime relative specifier from the token stream.
// Grammar (static module syntax only — dynamic `import()` is a value
// expression and never forms a static edge):
//   import <string>                                  side-effect
//   import <binding> from <string>                   any binding shape
//   export { … } from <string>
//   export * from <string>
//   export * as name from <string>
// `import type` / `export type` are excluded (erased at compile time).
// The `from` search is depth-tracked and stops at an outer `;` so a
// `from` inside braces or inside the following statement never matches.
function runtimeSpecifiers(tokens) {
  const specs = [];
  const isString = (t) => t && t.kind === 'string';
  const isIdent = (t, s) => t && t.kind === 'ident' && (s === undefined || t.text === s);
  const isPunct = (t, s) => t && t.kind === 'punct' && t.text === s;
  const relativeOnly = (value) => value.startsWith('./') || value.startsWith('../');

  // Depth-tracked scan for `from <string>` starting at index q0.
  const scanFrom = (q0) => {
    let q = q0;
    let depth = 0;
    while (q < tokens.length) {
      const u = tokens[q];
      if (isPunct(u, ';') && depth === 0) return;
      if (isPunct(u, '{') || isPunct(u, '(') || isPunct(u, '[')) depth += 1;
      if (isPunct(u, '}') || isPunct(u, ')') || isPunct(u, ']')) {
        depth -= 1;
        if (depth < 0) return; // closed past the statement — malformed
      }
      if (depth === 0 && isIdent(u, 'from') && isString(tokens[q + 1])) {
        if (relativeOnly(tokens[q + 1].value)) specs.push(tokens[q + 1].value);
        return;
      }
      q += 1;
    }
  };

  for (let p = 0; p < tokens.length; p += 1) {
    const t = tokens[p];
    if (t.kind !== 'ident') continue;

    if (t.text === 'import') {
      const next = tokens[p + 1];
      if (isString(next)) {
        // Side-effect import — valid only at statement position, and
        // harmless to accept anywhere: no expression matches this shape.
        if (relativeOnly(next.value)) specs.push(next.value);
        continue;
      }
      if (isPunct(next, '(') || isPunct(next, '.')) continue; // import() / import.meta
      // `import type` erases ONLY in its true type-only shapes —
      // verified against tsc (audit M4 final-review round-3 blocker):
      //   import type { … } / import type * as ns   — braces/star next
      //   import type X from '…'                    — identifier next
      //     AND the token after it is `from` (this covers even
      //     `import type from from '…'`, the type-only default binding
      //     literally NAMED `from`).
      // Everything else makes `type` the RUNTIME default binding:
      //   import type from '…'      — `from` is followed by the string
      //   import type, { … } from   — a comma follows `type`
      // both of which MUST count as edges.
      if (isIdent(next, 'type')) {
        const third = tokens[p + 2];
        const typeOnly = isPunct(third, '{') || isPunct(third, '*')
          || (third && third.kind === 'ident' && isIdent(tokens[p + 3], 'from'));
        if (typeOnly) continue;
      }
      if (!next || !(next.kind === 'ident' || isPunct(next, '{') || isPunct(next, '*'))) {
        continue; // no binding grammar can start here — not a statement
      }
      scanFrom(p + 1);
      continue;
    }

    if (t.text === 'export') {
      const next = tokens[p + 1];
      if (isIdent(next, 'type')) continue; // `export type …` erases
      if (!(isPunct(next, '{') || isPunct(next, '*'))) continue;
      scanFrom(p + 1);
      continue;
    }
  }
  return specs;
}

const files = [];
(function walk(dir) {
  for (const name of readdirSync(dir)) {
    const p = join(dir, name);
    if (statSync(p).isDirectory()) walk(p);
    else if (/\.(ts|tsx)$/.test(name)) files.push(p);
  }
})(src);

const resolveImport = (from, spec) => {
  const base = resolve(dirname(from), spec);
  for (const c of [base, `${base}.ts`, `${base}.tsx`,
                   join(base, 'index.ts'), join(base, 'index.tsx')]) {
    if (existsSync(c) && statSync(c).isFile()) return c;
  }
  return null;
};

const graph = new Map(files.map(f => [f, []]));
for (const f of files) {
  const text = readFileSync(f, 'utf8');
  const edges = graph.get(f);
  for (const spec of runtimeSpecifiers(tokenize(text, f.endsWith('.tsx')))) {
    const target = resolveImport(f, spec);
    if (target) edges.push(target);
  }
}

// Iterative Tarjan SCC — recursion depth is bounded by path length in
// the import graph, but an explicit stack keeps deep chains safe.
const indexOf = new Map();
const lowlink = new Map();
const onStack = new Set();
const tarjanStack = [];
const sccs = [];
let nextIndex = 0;

for (const root of files) {
  if (indexOf.has(root)) continue;
  const work = [{ node: root, edgeIndex: 0 }];
  indexOf.set(root, nextIndex);
  lowlink.set(root, nextIndex);
  nextIndex += 1;
  tarjanStack.push(root);
  onStack.add(root);
  while (work.length > 0) {
    const frame = work[work.length - 1];
    const edges = graph.get(frame.node) ?? [];
    if (frame.edgeIndex < edges.length) {
      const target = edges[frame.edgeIndex];
      frame.edgeIndex += 1;
      if (!indexOf.has(target)) {
        indexOf.set(target, nextIndex);
        lowlink.set(target, nextIndex);
        nextIndex += 1;
        tarjanStack.push(target);
        onStack.add(target);
        work.push({ node: target, edgeIndex: 0 });
      } else if (onStack.has(target)) {
        lowlink.set(frame.node, Math.min(lowlink.get(frame.node), indexOf.get(target)));
      }
    } else {
      work.pop();
      if (work.length > 0) {
        const parent = work[work.length - 1].node;
        lowlink.set(parent, Math.min(lowlink.get(parent), lowlink.get(frame.node)));
      }
      if (lowlink.get(frame.node) === indexOf.get(frame.node)) {
        const scc = [];
        for (;;) {
          const member = tarjanStack.pop();
          onStack.delete(member);
          scc.push(member);
          if (member === frame.node) break;
        }
        sccs.push(scc);
      }
    }
  }
}

const cyclic = [];
for (const scc of sccs) {
  if (scc.length > 1) cyclic.push(scc);
  else if ((graph.get(scc[0]) ?? []).includes(scc[0])) cyclic.push(scc); // self-loop
}

const kernelInvolving = cyclic.filter(scc => scc.some(f => f.startsWith(kernelRoot + '/') || f === kernelRoot));
const nonKernel = cyclic.filter(scc => !kernelInvolving.includes(scc));

for (const scc of kernelInvolving) {
  console.error('kernel cycle:', scc.map(f => relative(src, f)).sort().join(' <-> '));
}
for (const scc of nonKernel) {
  console.warn('non-kernel cycle (warning only):', scc.map(f => relative(src, f)).sort().join(' <-> '));
}
if (kernelInvolving.length === 0 && cyclic.length === 0) {
  console.log('no runtime import cycles');
}
process.exit(kernelInvolving.length ? 1 : 0);

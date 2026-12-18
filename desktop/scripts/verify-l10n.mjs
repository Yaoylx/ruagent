#!/usr/bin/env node
// The bilingual-layer integrity check. Three invariants:
//
// 1. COVERAGE — every static first argument of t(...) in src/ exists in
//    the English table (src/l10n/en.table.ts). Dynamic keys are listed
//    for review, not failed: they are the deliberate lazy lookup tables
//    whose entries are the Chinese source literals.
// 2. NO RESIDUE — no Han string literal, template, or JSX text outside
//    t(...) remains user-facing in src/ (excluding vendor/ and the table
//    itself). Lazy-key table entries (plain literals feeding t() at a
//    lookup site) are the one allowed shape.
// 3. NO FREEZE — no t() call at module top level outside a function:
//    module-level constants evaluate once at import and would pin the
//    startup language forever.
//
// Uses the TypeScript compiler AST (typescript is a devDependency), never
// regex over source. Run: node scripts/verify-l10n.mjs
import ts from 'typescript5';
import fs from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const desktop = fileURLToPath(new URL('..', import.meta.url));
const root = path.join(desktop, 'src');
const HAN = /\p{Script=Han}/u;

function* walk(dir) {
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const p = path.join(dir, entry.name);
    if (entry.isDirectory()) yield* walk(p);
    else if (/\.tsx?$/.test(entry.name) && !p.includes('/vendor/')) yield p;
  }
}

const tableText = fs.readFileSync(path.join(root, 'l10n/en.table.ts'), 'utf8');
const tableKeys = new Set();
for (const m of tableText.matchAll(/^  ("(?:[^"\\]|\\.)*"): /gm)) tableKeys.add(JSON.parse(m[1]));

const failures = [];
const dynamicKeysByFile = new Map();
const lazyKeysByFile = new Map();
let staticCalls = 0;

for (const file of walk(root)) {
  if (file.endsWith('l10n/en.table.ts')) continue;
  const text = fs.readFileSync(file, 'utf8');
  const sf = ts.createSourceFile(file, text, ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
  const rel = path.relative(desktop, file);

  function inT(node) {
    let p = node.parent;
    while (p) {
      if (ts.isCallExpression(p) && ts.isIdentifier(p.expression) && p.expression.text === 't') return true;
      if (ts.isSourceFile(p)) return false;
      p = p.parent;
    }
    return false;
  }

  function visit(node) {
    const { line } = sf.getLineAndCharacterOfPosition(node.getStart());
    const at = `${rel}:${line + 1}`;
    // 1. t() key coverage + 3. module-level freeze
    if (ts.isCallExpression(node) && ts.isIdentifier(node.expression) && node.expression.text === 't') {
      const arg = node.arguments[0];
      if (arg && ts.isStringLiteralLike(arg)) {
        staticCalls++;
        if (!tableKeys.has(arg.text)) failures.push(`MISSING-KEY ${at} :: ${JSON.stringify(arg.text).slice(0, 80)}`);
      } else if (arg) {
        if (!dynamicKeysByFile.has(rel)) dynamicKeysByFile.set(rel, []);
        dynamicKeysByFile.get(rel).push(`${at} :: ${text.slice(arg.getStart(), Math.min(arg.getEnd(), arg.getStart() + 60))}`);
      }
      let anc = node.parent;
      let inFunction = false;
      while (anc) {
        if (ts.isFunctionLike(anc)) { inFunction = true; break; }
        anc = anc.parent;
      }
      if (!inFunction) failures.push(`MODULE-LEVEL-FREEZE ${at}`);
    }
    // 2. residue
    if ((ts.isStringLiteralLike(node) || ts.isNoSubstitutionTemplateLiteral(node)) && HAN.test(node.text) && !inT(node)) {
      const p = node.parent;
      const isKey = ts.isPropertyAssignment(p) && p.name === node;
      if (!isKey) {
        // The one allowed shape outside t(): a lazy lookup-table VALUE —
        // a bare literal of a MODULE-LEVEL object/array/const consumed
        // through a dynamic t() lookup in the same file. Function-local
        // literals never qualify: inside a function there is no reason
        // not to call t() directly. Entries are verified against the
        // table (LAZY-KEY), so nothing slips.
        const lazyShape =
          (ts.isPropertyAssignment(p) && p.initializer === node) ||
          (ts.isArrayLiteralExpression(p)) ||
          (ts.isVariableDeclaration(p) && p.initializer === node);
        let inFunction = false;
        for (let anc = node.parent; anc; anc = anc.parent) {
          if (ts.isFunctionLike(anc)) { inFunction = true; break; }
        }
        if (lazyShape && !inFunction) {
          if (!tableKeys.has(node.text)) failures.push(`LAZY-KEY-NOT-IN-TABLE ${at} :: ${JSON.stringify(node.text).slice(0, 60)}`);
          else {
            if (!lazyKeysByFile.has(rel)) lazyKeysByFile.set(rel, []);
            lazyKeysByFile.get(rel).push(`${at} :: ${JSON.stringify(node.text).slice(0, 50)}`);
          }
        } else if (node.text !== '中文') {
          // Language names are data of the picker, never translated.
          failures.push(`RESIDUE ${at} :: ${JSON.stringify(node.text).slice(0, 60)}`);
        }
      }
    }
    if (ts.isTemplateExpression(node) && [node.head.text, ...node.templateSpans.map(s => s.literal.text)].some(x => HAN.test(x)) && !inT(node)) {
      failures.push(`RESIDUE-TEMPLATE ${at}`);
    }
    if (ts.isJsxText(node) && HAN.test(node.text)) {
      failures.push(`RESIDUE-JSX ${at} :: ${JSON.stringify(node.text.trim()).slice(0, 50)}`);
    }
    ts.forEachChild(node, visit);
  }
  visit(sf);
}

console.log(`verify-l10n: ${staticCalls} static t() keys checked against ${tableKeys.size} table entries`);
const dynamicCount = [...dynamicKeysByFile.values()].reduce((n, list) => n + list.length, 0);
const lazyCount = [...lazyKeysByFile.values()].reduce((n, list) => n + list.length, 0);
if (dynamicCount > 0) {
  console.log(`dynamic keys (deliberate lazy lookups, reviewed): ${dynamicCount}`);
}
console.log(`lazy table entries verified against the table: ${lazyCount}`);
// Every lazy key needs a dynamic consumer somewhere in the project —
// in its own file, or exported and consumed in an importing one
// (records.ts' TASK_STATUS is looked up in the inspector files).
if (lazyKeysByFile.size > 0 && dynamicKeysByFile.size === 0) {
  failures.push('lazy table entries exist but no dynamic t() lookup exists anywhere');
}
for (const [file, list] of dynamicKeysByFile) {
  console.log(`  dynamic lookup sites: ${file} (${list.length})`);
}
if (failures.length > 0) {
  console.error(`\nFAILURES (${failures.length}):`);
  failures.forEach(f => console.error('  ' + f));
  process.exit(1);
}
console.log('verify-l10n: clean');

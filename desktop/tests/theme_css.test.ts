// The tokens.css cascade invariants, as a static test: the appearance
// feature lives entirely in this one file, so its structure IS the
// contract. Run: node --test tests/theme_css.test.ts
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { test } from 'node:test';

const css = readFileSync(new URL('../src/styles/tokens.css', import.meta.url), 'utf8');

// Extract one top-level block (a selector + balanced braces) starting at
// a marker, returning the DECLARATIONS only — selector differences are
// the cascade, the declarations are the theme.
function blockBody(startMarker: string): string {
  const start = css.indexOf(startMarker);
  assert.ok(start >= 0, `marker present: ${startMarker}`);
  const open = css.indexOf('{', start);
  let depth = 0;
  for (let i = open; i < css.length; i++) {
    if (css[i] === '{') depth++;
    if (css[i] === '}') {
      depth--;
      if (depth === 0) return css.slice(open + 1, i);
    }
  }
  throw new Error(`unbalanced braces after ${startMarker}`);
}

test('the media-query cascade targets :root:not(.light) — the follower, suppressible by the pin', () => {
  assert.match(css, /@media \(prefers-color-scheme: dark\)\s*\{\s*:root:not\(\.light\)\s*\{/);
});

test('the pinned-dark block exists as the plain :root.dark rule', () => {
  assert.match(css, /(^|\n):root\.dark \{/);
});

// Declarations compared line by line with indentation stripped: the
// nesting depth inside the media query is a formatting difference, never
// a semantic one — the contract is the property/value pairs themselves.
const declarations = (body: string) => body.split('\n').map(line => line.trim()).filter(Boolean).join('\n');

test('media-query dark and pinned dark are identical declarations — nothing drifts', () => {
  const media = blockBody(':root:not(.light) {');
  const pinned = blockBody('\n:root.dark {');
  assert.equal(declarations(pinned), declarations(media), 'the two dark blocks must carry the same declarations line for line');
});

test('both dark blocks flip color-scheme and the canvas variables exist in light and dark', () => {
  for (const marker of [':root:not(.light) {', '\n:root.dark {']) {
    const body = blockBody(marker);
    assert.match(body, /color-scheme: dark/, `color-scheme in ${marker}`);
    for (const name of ['--cp-tint', '--cp-edge', '--cp-collapsed', '--cp-stub']) {
      assert.ok(body.includes(`${name}:`), `${name} in ${marker}`);
    }
  }
  // The FIRST actual @media rule, not its mention in the header comment.
  const mediaAt = css.search(/^@media \(prefers-color-scheme: dark\)/m);
  assert.ok(mediaAt > 0, 'the media rule exists as a rule');
  const root = css.slice(0, mediaAt);
  for (const name of ['--cp-tint', '--cp-edge', '--cp-collapsed', '--cp-stub']) {
    assert.ok(root.includes(`${name}:`), `${name} in the light :root`);
  }
});

test('the pinned block comes after the media query — same specificity, later wins', () => {
  assert.ok(css.indexOf('\n:root.dark {') > css.indexOf('@media (prefers-color-scheme: dark)'));
});

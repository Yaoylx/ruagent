// Regression tests for the Markdown local-open pipeline (stage3 review):
// the REAL production Markdown component rendered through the full
// remark → sanitize → local-link marker → harden → Link/InlineCode
// pipeline, SSR in BOTH static and streaming modes. Every assertion is
// on the final HTML: which elements exist, which attributes they carry,
// and which internal markers never reach the DOM. Run:
//   node scripts/test-delegation.mjs tests/markdown_links.test.ts
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { renderToStaticMarkup } from 'react-dom/server';
import { createElement } from 'react';
import { Markdown } from '../src/ui/common/Markdown';

const render = (md: string, streaming: boolean) =>
  renderToStaticMarkup(createElement(Markdown, { text: md, streaming }));

for (const streaming of [false, true]) {
  const mode = streaming ? 'streaming' : 'static';

  test(`markdown link safety in ${mode} mode`, () => {
    // harden rewrites //host, ./ and ../ links into root-absolute paths;
    // without the original-href marker they must render as inert text —
    // never as an <a> the local-open command would resolve against the
    // filesystem root.
    for (const md of ['[f](//example.com/a)', '[i](./docs/readme.md)', '[j](../readme.md)']) {
      const html = render(md, streaming);
      assert.ok(!html.includes('<a '), `no anchor for ${md}: ${html}`);
    }
    // A blocked file: link keeps its label inert: the inline code inside
    // must NOT become a path anchor even though the InsideLink context
    // is gone with the replaced span.
    const blocked = render('[`/tmp/inner.md`](file:///tmp/other.md)', streaming);
    assert.ok(blocked.includes('[blocked]'), blocked);
    assert.ok(!blocked.includes('<a '), `no anchor inside a blocked link: ${blocked}`);
    // A protocol-relative share path in inline code is not a local path.
    const share = render('`//server/share`', streaming);
    assert.ok(!share.includes('<a '), share);
    // A slash command stays a plain inline code, with the streamdown
    // default classes and marker — and the AST node never leaks as an
    // attribute.
    const slash = render('`/model`', streaming);
    assert.ok(!slash.includes('<a '), slash);
    assert.ok(slash.includes('data-streamdown="inline-code"'), slash);
    assert.ok(slash.includes('rounded bg-muted px-1.5 py-0.5 font-mono text-sm'), slash);
    assert.ok(!slash.includes('node='), slash);
    // The internal markers never reach the DOM anywhere.
    for (const md of [
      '[cfg](/Users/cx/.ruagent/config.toml)',
      '[`/tmp/inner.md`](file:///tmp/other.md)',
      '[x](/a/b.md)',
    ]) {
      const html = render(md, streaming);
      assert.ok(!html.includes('data-inside-link'), html);
      assert.ok(!html.includes('data-local-href'), html);
      assert.ok(!html.includes('node='), html);
    }
    // Genuine single-/ local links DO open: hidden dotfiles, and
    // percent-encoded Chinese/space hrefs decode exactly once in the title.
    const dotfile = render('[cfg](/Users/cx/.ruagent/config.toml)', streaming);
    assert.ok(dotfile.includes('<a '), dotfile);
    assert.ok(dotfile.includes('title="/Users/cx/.ruagent/config.toml"'), dotfile);
    const zh = render('[zh](/x/%E4%B8%AD%E6%96%87%20%E7%9B%AE%E5%BD%95/a%20b.md)', streaming);
    assert.ok(zh.includes('title="/x/中文 目录/a b.md"'), zh);
    // Inline-code paths are clickable — verbatim, NEVER decoded.
    const pct = render('`/tmp/a%20b.md`', streaming);
    assert.ok(pct.includes('<a href="/tmp/a%20b.md"'), pct);
    assert.ok(pct.includes('>/tmp/a%20b.md</code>'), pct);
  });
}

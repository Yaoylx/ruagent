#!/usr/bin/env node
/**
 * Drives the real Chromium/Chrome over CDP against the Vite-served
 * browser harness (`harness.html`). No screenshot artifacts, no mocks of
 * app code — only the transport stub inside the harness.
 *
 * Waiting discipline: no fixed sleeps and no polling loops anywhere.
 * Every wait is one in-page async function resolved by the events that
 * can change its outcome — MutationObserver for DOM/store effects,
 * window events (resize/scroll), zustand subscriptions where the state
 * is not in the DOM — re-evaluated on each such signal. Chrome's own
 * lifecycle events (Page.loadEventFired, the DevTools-listening stderr
 * line, vite's ready output) gate startup and navigation. The only
 * timers are the per-wait deadlines that fail the run when an event
 * never arrives — hang protection, never pacing.
 *
 * Run: node tests/browser/run-browser-tests.mjs   (starts vite + chrome itself)
 */
import { spawn } from 'node:child_process';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import process from 'node:process';

const CHROME = '/Applications/Google Chrome.app/Contents/MacOS/Google Chrome';
const HARNESS_PATH = '/tests/browser/harness.html';
const vitePort = 5199;
const debugPort = 9223;

function fail(message) {
  console.error(`FAIL: ${message}`);
  process.exit(1);
}

// ---------- tiny CDP client over node's built-in WebSocket ----------

class Cdp {
  constructor(ws) {
    this.ws = ws;
    this.nextId = 1;
    this.pending = new Map();
    this.listeners = new Map();
    ws.addEventListener('message', event => {
      const message = JSON.parse(event.data);
      if (message.id && this.pending.has(message.id)) {
        const { resolve, reject, method, params } = this.pending.get(message.id);
        this.pending.delete(message.id);
        if (message.error) reject(new Error(`cdp ${method} ${JSON.stringify(params).slice(0, 160)}: ${message.error.message}`));
        else resolve(message.result);
      } else if (message.method) {
        for (const listener of this.listeners.get(message.method) ?? []) listener(message.params);
      }
    });
  }

  send(method, params = {}) {
    const id = this.nextId++;
    this.ws.send(JSON.stringify({ id, method, params }));
    return new Promise((resolve, reject) => this.pending.set(id, { resolve, reject, method, params }));
  }

  on(method, listener) {
    if (!this.listeners.has(method)) this.listeners.set(method, []);
    this.listeners.get(method).push(listener);
  }

  async evaluate(expression, awaitPromise = false) {
    const result = await this.send('Runtime.evaluate', {
      expression,
      awaitPromise,
      returnByValue: true,
    });
    if (result.exceptionDetails) {
      const text = result.exceptionDetails.exception?.description ?? result.exceptionDetails.text;
      throw new Error(`page evaluation failed: ${text}`);
    }
    return result.result.value;
  }
}

// ---------- in-page helpers (evaluated strings) ----------

// Accessible queries against the real DOM: find by aria-label or role+text.
const HELPERS = `
window.__t = {
  byLabel(label) {
    return document.querySelector('[aria-label="' + label + '"]');
  },
  button(text) {
    return [...document.querySelectorAll('button')].find(b => b.textContent.includes(text) && !b.disabled);
  },
  buttons(text) {
    return [...document.querySelectorAll('button')].filter(b => b.textContent.includes(text) && !b.disabled);
  },
  click(el) {
    if (!el) throw new Error('element not found');
    el.scrollIntoView({ block: 'center' });
    el.click();
    return true;
  },
  visible(el) {
    if (!el) return false;
    const rect = el.getBoundingClientRect();
    return rect.width > 0 && rect.height > 0 && getComputedStyle(el).visibility !== 'hidden';
  },
  overlay() {
    return document.querySelector('[role=dialog]');
  },
  inertCount() {
    return document.querySelectorAll('[inert]').length;
  },
  transcript() {
    // The transcript's scrollable container.
    return [...document.querySelectorAll('main div')].find(d => d.scrollHeight > d.clientHeight + 40) ?? null;
  },
  textarea() {
    return document.querySelector('textarea');
  },
  // The inspector is the right-hand aside carrying its width variable;
  // the sidebar is an aside too and must never pass for it.
  inspector() {
    return [...document.querySelectorAll('aside')].find(a => typeof a.className === 'string' && a.className.includes('--ds-inspector-width')) ?? null;
  },
  inspectorOpen() {
    return window.__harness.stores.usePrefs.getState().inspectorOpen === true;
  },
  // The detail panel of the context page: the bordered container whose
  // header span names the detail kind. Everything detail-related is
  // asserted inside it — never over the whole overlay, where item rows
  // legitimately repeat the same tool names.
  detailPanel() {
    return document.querySelector('[role=dialog] section[aria-label="详情"]');
  },
  // The projection stats row is up: the 投影历史 term of the stats dl.
  projectionShown() {
    return [...document.querySelectorAll('[role=dialog] dt')].some(d => d.textContent.trim() === '投影历史');
  },
  // The value dd directly following the stats term of the given label.
  statValue(label) {
    const dt = [...document.querySelectorAll('[role=dialog] dt')].find(d => d.textContent.trim() === label);
    const dd = dt && dt.nextElementSibling;
    return dd ? dd.textContent.trim() : null;
  },
  detailText() {
    const panel = window.__t.detailPanel();
    return panel ? panel.textContent : '';
  },
  // The 展开 button of exactly one item row: the mono ref span (R1, U3)
  // identifies the row — never a text match, which would hit ancestor
  // containers and click the first row inside them instead.
  expandButton(messageRef) {
    const ref = [...document.querySelectorAll('[role=dialog] span')].find(s => s.textContent.trim() === messageRef && typeof s.className === 'string' && s.className.includes('font-mono'));
    if (!ref) return null;
    let row = ref.parentElement;
    while (row && ![...row.querySelectorAll(':scope > div button, :scope button')].some(b => b.textContent.trim() === '展开')) {
      if (!row.parentElement || row.getAttribute('role') === 'dialog') return null;
      row = row.parentElement;
    }
    if (!row) return null;
    return [...row.querySelectorAll('button')].find(b => b.textContent.trim() === '展开') ?? null;
  },
};
true;
`;

// The watcher installed once in the page: `waitSignals(check)` keeps
// re-evaluating `check` on EVERY signal that can change a UI outcome —
// DOM mutations, resize/scroll, zustand store notifications — and
// resolves with the truthy value. No intervals, no animation frames:
// nothing evaluates unless something genuinely happened.
const WATCHER = `
window.__waitSignals = function (check) {
  return new Promise(resolve => {
    let done = false;
    const finish = value => {
      if (done) return;
      done = true;
      observer.disconnect();
      window.removeEventListener('resize', tick, true);
      window.removeEventListener('scroll', tick, true);
      for (const unsubscribe of unsubscribes) unsubscribe();
      resolve(value);
    };
    const tick = () => {
      if (done) return;
      // A throwing check is a broken test, never a passing one: the
      // error rides the resolution as a sentinel the runner rejects.
      let value;
      try {
        value = check();
      } catch (error) {
        finish({ __checkThrew: String(error && error.message ? error.message : error) });
        return;
      }
      if (value) finish(value);
    };
    const observer = new MutationObserver(tick);
    observer.observe(document, { subtree: true, childList: true, attributes: true, characterData: true });
    window.addEventListener('resize', tick, true);
    window.addEventListener('scroll', tick, true);
    const unsubscribes = [];
    const stores = (window.__harness && window.__harness.stores) || {};
    for (const key of Object.keys(stores)) {
      const store = stores[key];
      if (store && typeof store.subscribe === 'function') {
        try {
          unsubscribes.push(store.subscribe(tick));
        } catch {
          // A store that cannot be subscribed simply does not signal.
        }
      }
    }
    tick();
  });
};
true;
`;

// ---------- event-driven waiting primitives ----------

// One signal-driven wait in the page, with a deadline that is only hang
// protection: when nothing arrives in time the run fails there, never
// silently proceeds.
async function waitDom(cdp, checkSource, timeoutMs, what) {
  const waiting = cdp.evaluate(`window.__waitSignals(() => (${checkSource}))`, true);
  const deadline = new Promise((_, reject) => setTimeout(() => reject(new Error(`timeout waiting for ${what}`)), timeoutMs));
  const value = await Promise.race([waiting, deadline]);
  if (value && typeof value === 'object' && value.__checkThrew) {
    throw new Error(`check for ${what} threw: ${value.__checkThrew}`);
  }
  return value;
}

// A process output line: vite's ready banner and Chrome's DevTools
// announcement are genuine lifecycle events of the child processes.
function waitForLine(stream, pattern, timeoutMs, what) {
  let buffer = '';
  return new Promise((resolve, reject) => {
    const timer = setTimeout(() => reject(new Error(`timeout waiting for ${what}`)), timeoutMs);
    stream.on('data', chunk => {
      buffer += String(chunk);
      const match = buffer.match(pattern);
      if (match) {
        clearTimeout(timer);
        resolve(match);
      }
    });
  });
}

// ---------- test step runner ----------

const results = [];
let current = '';
// Module scope: cleanup must not count as a vite failure.
var cleaningUp = false;
function step(name) {
  current = name;
}
function ok(note = '') {
  results.push({ name: current, ok: true, note });
  console.log(`ok ${results.length} - ${current}${note ? ` (${note})` : ''}`);
}
function assertTrue(condition, detail) {
  if (!condition) throw new Error(`assertion failed: ${detail}`);
}

async function main() {
  // Start vite dev server; readiness is its own "Local:" banner. The
  // child is detached into its own process group so cleanup reaches the
  // vite node process BEHIND the npx shim — exactly the tree this runner
  // started, never a machine-wide pattern kill.
  const vite = spawn('npx', ['vite', '--port', String(vitePort), '--strictPort'], {
    cwd: new URL('..', import.meta.url).pathname + '/..',
    stdio: ['ignore', 'pipe', 'pipe'],
    detached: true,
  });
  let viteErr = '';
  vite.stderr.on('data', d => (viteErr += String(d)));
  const viteGone = new Promise(resolve => vite.on('exit', code => resolve(code)));
  const viteReady = Promise.race([
    waitForLine(vite.stdout, /Local:/, 15000, 'vite dev server banner'),
    viteGone.then(code => {
      throw new Error(`vite exited with code ${code} before serving: ${viteErr.slice(-300)}`);
    }),
  ]);

  // Start chrome headless with a throwaway profile; readiness is the
  // DevTools listening line Chrome itself prints, never a probe loop.
  const profile = mkdtempSync(join(tmpdir(), 'ctxpage-chrome-'));
  const chrome = spawn(CHROME, [
    '--headless=new',
    `--remote-debugging-port=${debugPort}`,
    `--user-data-dir=${profile}`,
    '--no-first-run',
    '--no-default-browser-check',
    '--window-size=1280,860',
    'about:blank',
  ], { stdio: ['ignore', 'ignore', 'pipe'] });
  let chromeErr = '';
  chrome.stderr.on('data', d => (chromeErr += String(d)));
  const devtoolsReady = waitForLine(chrome.stderr, /DevTools listening on/, 15000, 'chrome DevTools announcement');

  // The runner kills exactly the two child processes it spawned (vite
  // by its own process group, chrome by the handle) — never a pattern
  // kill over the machine.
  const cleanup = () => {
    cleaningUp = true;
    try { process.kill(-vite.pid, 'SIGKILL'); } catch {}
    try { vite.kill('SIGKILL'); } catch {}
    try { chrome.kill('SIGKILL'); } catch {}
    try { rmSync(profile, { recursive: true, force: true }); } catch {}
  };
  process.on('exit', cleanup);

  try {
    await viteReady;
    await devtoolsReady;

    // A fresh target on about:blank, then a REAL navigation: Chrome's
    // own load event is the lifecycle signal the harness boot waits on.
    const target = await (await fetch(`http://localhost:${debugPort}/json/new?about:blank`, { method: 'PUT' })).json();
    const ws = new WebSocket(target.webSocketDebuggerUrl);
    await new Promise((resolve, reject) => {
      ws.addEventListener('open', resolve, { once: true });
      ws.addEventListener('error', reject, { once: true });
    });
    const cdp = new Cdp(ws);
    await cdp.send('Runtime.enable');
    await cdp.send('Page.enable');
    const loaded = new Promise((resolve, reject) => {
      const timer = setTimeout(() => reject(new Error('timeout waiting for harness page load event')), 15000);
      cdp.on('Page.loadEventFired', () => {
        clearTimeout(timer);
        resolve();
      });
    });
    await cdp.send('Page.navigate', { url: `http://localhost:${vitePort}${HARNESS_PATH}` });
    await loaded;

    // Console errors of the page fail the run — the harness treats any
    // app error as a defect, never something to click through.
    const consoleErrors = [];
    cdp.on('Runtime.exceptionThrown', params => consoleErrors.push(JSON.stringify(params.exceptionDetails).slice(0, 300)));

    // The watcher goes in first — every later wait resolves through it.
    await cdp.evaluate(HELPERS);
    await cdp.evaluate(WATCHER);
    // The harness module booted: the driving API exists. Module scripts
    // execute before load completes, so this resolves on first check.
    await waitDom(cdp, `!!window.__harness`, 10000, 'harness boot');

    // Wait for the app shell: sidebar rendered.
    await waitDom(cdp, `!!document.querySelector("aside, nav, header")`, 10000, 'app shell');

    const H = expr => cdp.evaluate(`(() => { const t = window.__t; return (${expr}); })()`, true);
    // The checks carry the same `t` binding as direct evaluations.
    const wait = (checkSource, timeoutMs, what) =>
      waitDom(cdp, `(() => { const t = window.__t; return (${checkSource}); })()`, timeoutMs, what);

    // ---- 1. select session A through the production action ----
    step('select session A mounts composer/transcript');
    await cdp.evaluate(`window.__harness.selectSession('fixture-project', 'sess-a')`, true);
    await wait(`!!t.textarea()`, 10000, 'composer textarea');
    assertTrue(await H(`!!t.textarea()`), 'composer textarea rendered');
    assertTrue(await H(`!!t.byLabel('查看上下文')`), 'composer context button rendered');
    ok();

    // ---- 2. draft text then open the overlay ----
    step('draft survives overlay open/close, focus returns');
    // The transcript must be genuinely scrollable before the experiment
    // — deterministic content, event-waited, never assumed.
    await wait(`(() => { const tr = t.transcript(); return tr && tr.scrollHeight > tr.clientHeight + 20 ? true : false; })()`, 10000, 'scrollable transcript');
    // virtua measures rows progressively after the first mount, and its
    // onResize correction is exactly what the scroll experiment below
    // can race. A user can only scroll meaningfully once the UI is
    // stable — and stability is itself an event property: a quiet
    // window over the mutation stream. 400ms without a single DOM
    // mutation, scroll or resize, re-armed by every signal: a busy
    // virtualizer keeps re-arming it, a settled one resolves it at the
    // earliest provable moment. Not a fixed sleep — the duration is
    // quiet EVIDENCE, not pacing.
    await Promise.race([
      cdp.evaluate(`(() => {
        return new Promise(resolve => {
          const quietMs = 400;
          let timer = null;
          const finish = () => {
            observer.disconnect();
            window.removeEventListener('scroll', arm, true);
            window.removeEventListener('resize', arm, true);
            resolve(true);
          };
          const arm = () => {
            if (timer) clearTimeout(timer);
            timer = setTimeout(finish, quietMs);
          };
          const observer = new MutationObserver(arm);
          observer.observe(document, { subtree: true, childList: true, attributes: true, characterData: true });
          window.addEventListener('scroll', arm, true);
          window.addEventListener('resize', arm, true);
          arm();
        });
      })()`, true),
      new Promise((_, reject) => setTimeout(() => reject(new Error('timeout waiting for transcript measurement quiet')), 15000)),
    ]);
    // Type as a user does: focus the field, insert real text through the
    // input pipeline. React commits the state update before the send
    // button's disabled attribute flips — the signal this waits for.
    await H(`(() => { t.textarea().focus(); return true; })()`);
    await cdp.send('Input.insertText', { text: '这是一个草稿' });
    await wait(`(() => { const send = t.byLabel('发送'); return send && !send.disabled && t.textarea().value === '这是一个草稿' ? true : false; })()`, 8000, 'draft committed into the composer state');
    // Scroll to the top as a user does; the 'scroll' event of the
    // container IS the interaction's completion signal.
    await H(`(() => { const tr = t.transcript(); return new Promise(resolve => { if (tr.scrollTop === 0) return resolve(0); const done = () => { if (tr.scrollTop === 0) { tr.removeEventListener('scroll', done); resolve(0); } }; tr.addEventListener('scroll', done); tr.scrollTop = 0; done(); }); })()`);
    const scrollBefore = await H(`(() => { const tr = t.transcript(); return tr ? tr.scrollTop : -1; })()`);
    assertTrue(scrollBefore === 0, `scrolled up before opening (got ${scrollBefore})`);
    await H(`t.click(t.byLabel('查看上下文'))`);
    await wait(`!!t.overlay()`, 8000, 'overlay');
    ok('overlay opened');

    // ---- 3. TopBar outside the overlay: the inspector really toggles ----
    step('TopBar stays usable: inspector closed → opened → closed');
    // Deterministic start: the harness seeds the inspector CLOSED. The
    // toggle must move it open on a real click and closed again on the
    // next — both transitions asserted against the prefs store itself.
    assertTrue(await H(`!t.inspectorOpen()`), 'inspector starts closed (harness seed)');
    assertTrue(await H(`!t.inspector()`), 'no inspector aside in the DOM');
    await H(`(() => { const b = t.byLabel('打开检查器'); if (!b) throw new Error('no open-inspector button'); return t.click(b); })()`);
    await wait(`t.inspectorOpen() && !!t.inspector()`, 8000, 'inspector opens from the TopBar click');
    await H(`(() => { const b = t.byLabel('收起检查器'); if (!b) throw new Error('no close-inspector button'); return t.click(b); })()`);
    await wait(`!t.inspectorOpen() && !t.inspector()`, 8000, 'inspector closes from the second click');
    ok('closed → open → closed, all under the open overlay');

    // ---- 4. overlay content real ----
    step('overlay renders tracks, pieces and honest copy');
    await wait(`t.projectionShown() && t.buttons('U1').length + t.buttons('U3').length > 0`, 8000, 'piece buttons');
    assertTrue(await H(`t.projectionShown()`), 'projection stats term rendered');
    assertTrue(await H(`[...document.querySelectorAll('[role=dialog] dt')].some(d => d.textContent.trim() === '原始历史')`), 'raw stats term rendered');
    assertTrue(await H(`!!document.querySelector('[role=dialog] [title*="上次可预测时的值"]')`), 'pending-wait honest copy in the pill title');
    assertTrue(await H(`!!document.querySelector('[role=dialog] [role=img][title*="非线性映射"]')`), 'width honesty note in the scope-note title');
    // The disclaimer small print is gone from the visible page entirely
    // — titles carry it now, and textContent never includes attributes.
    const smallPrint = await H(`(() => {
      const text = t.overlay().textContent;
      return ['两条轨只含对话历史', '估算方法', '非线性映射', '横向滚动'].filter(s => text.includes(s));
    })()`);
    assertTrue(smallPrint.length === 0, `no disclaimer copy as visible text (got: ${smallPrint.join(', ')})`);
    ok();

    // ---- 5. inert region covers transcript/composer only ----
    step('exactly the transcript+composer region is inert');
    assertTrue((await H(`t.inertCount()`)) === 1, 'one inert region');
    ok();

    // ---- 6. select uncompressed piece → page loads ----
    step('selecting a piece loads its page and items render');
    await H(`t.click(t.buttons('U3')[0])`);
    await wait(`document.body.textContent.includes('请帮我检查 fixture 的实现')`, 8000, 'piece items');
    ok();

    // ---- 7. the lone-result shapes: mixed keeps content, pure jumps ----
    step('mixed result+thinking message keeps its own rows, never jumps');
    // Expand message 12 (result of call-101 PLUS its own thinking). The
    // server-validated fallback must NOT engage: the detail is the
    // message's own rows — the thinking text present, the call's input
    // absent, nothing focused. The audit's regression guard.
    await H(`(() => {
      const btn = t.expandButton('R1');
      if (!btn) throw new Error('no expand button on the R1 row');
      return t.click(btn);
    })()`);
    // The detail is the message's own rows: the thinking disclosure is
    // there (collapsed, exactly as in the transcript), the call's input
    // is not, and nothing is focused.
    await wait(`t.detailText().includes('思考')`, 8000, 'mixed message detail rows');
    assertTrue(await H(`!t.detailText().includes('/tmp/fixture.ts')`), "the call's input is NOT what the detail shows");
    assertTrue(await H(`!t.detailPanel().querySelector('.ring-accent')`), 'no focused call ring — the message read itself');
    // Open the thinking disclosure as the user does: the Opaque content
    // itself survives inside the message's own detail.
    await H(`(() => {
      const btn = [...t.detailPanel().querySelectorAll('button')].find(b => b.textContent.includes('思考'));
      if (!btn) throw new Error('no thinking disclosure in the detail');
      return t.click(btn);
    })()`);
    await wait(`t.detailText().includes('结果比预期短')`, 8000, 'thinking content inside the disclosure');
    assertTrue(await H(`t.detailText().includes('结果比预期短')`), 'the Opaque thinking text survives');
    const mixedHint = await cdp.evaluate(`window.__harness.fixture.lastMessageRequest`, true);
    assertTrue(mixedHint && mixedHint.messageId === 12 && mixedHint.fallbackCallId === 'call-101', `the UI passed the lone-result hint for the server to validate (got ${JSON.stringify(mixedHint)})`);
    ok();

    step('pure result message expands via the paired call, focused');
    // Close the mixed detail first (the Esc-layer contract), then expand
    // message 13 — a PURE paired result. The detail is the call's rows:
    // call-102 focused (ring present), the real input and the result
    // preview visible.
    await H(`(() => { const b = t.detailPanel() && t.detailPanel().querySelector('[aria-label="关闭详情"]'); if (b) t.click(b); return true; })()`);
    await wait(`!t.detailPanel()`, 8000, 'detail closed');
    await H(`(() => {
      const btn = t.expandButton('R2');
      if (!btn) throw new Error('no expand button on the R2 row');
      return t.click(btn);
    })()`);
    await wait(`t.detailText().includes('list_files')`, 8000, 'call detail rows for the pure result');
    assertTrue(
      await H(`(() => { const ring = t.detailPanel().querySelector('.ring-accent'); return !!ring && ring.textContent.includes('list_files'); })()`),
      'the focused call row carries the highlight ring — focusCallId consumed',
    );
    // Expand the focused tool line as the user does: the real input and
    // the paired result preview are inside it.
    await H(`(() => {
      const ring = t.detailPanel().querySelector('.ring-accent');
      const btn = ring && ring.querySelector('button');
      if (!btn) throw new Error('no tool line inside the focused ring');
      return t.click(btn);
    })()`);
    await wait(`t.detailText().includes('a.ts b.ts c.ts')`, 8000, 'result preview inside the focused call row');
    assertTrue(await H(`t.detailText().includes('a.ts b.ts c.ts')`), 'the result preview is inside the call row');
    const pureHint = await cdp.evaluate(`window.__harness.fixture.lastMessageRequest`, true);
    assertTrue(pureHint && pureHint.messageId === 13 && pureHint.fallbackCallId === 'call-102', `hint passed for the pure result too (got ${JSON.stringify(pureHint)})`);
    ok();

    // ---- 8. block piece: summary + members together ----
    step('block piece loads summary AND members');
    await H(`t.click(t.buttons('U1')[0])`);
    // 'fixture topic one' can no longer be the signal: the SVG <title>
    // elements carry it through pieceTitle before the detail answers.
    await wait(`t.detailText().includes('这是 block-001 的摘要正文') && document.body.textContent.includes('第一段对话的开始')`, 8000, 'block members + summary');
    assertTrue(await H(`[...document.querySelectorAll('[role=dialog] dd')].some(d => d.textContent.includes('已归档'))`), 'block facts honest');
    ok();

    // ---- 9. Esc closes the overlay; draft + focus + scroll preserved ----
    step('Esc closes overlay, restores focus, keeps draft and scroll');
    // A detail is open at this point (step 8): the first Esc unwinds the
    // DETAIL, the page stays open — the layered-Esc contract.
    await H(`(() => { const dlg = document.querySelector('[role=dialog]'); const btn = dlg && dlg.querySelector('button'); if (btn) btn.focus(); return !!btn; })()`);
    await cdp.send('Input.dispatchKeyEvent', { type: 'keyDown', key: 'Escape', code: 'Escape', windowsVirtualKeyCode: 27 });
    await cdp.send('Input.dispatchKeyEvent', { type: 'keyUp', key: 'Escape', code: 'Escape', windowsVirtualKeyCode: 27 });
    await wait(`!!t.overlay() && !t.detailPanel()`, 8000, 'first Esc unwinds only the detail');
    await cdp.send('Input.dispatchKeyEvent', { type: 'keyDown', key: 'Escape', code: 'Escape', windowsVirtualKeyCode: 27 });
    await cdp.send('Input.dispatchKeyEvent', { type: 'keyUp', key: 'Escape', code: 'Escape', windowsVirtualKeyCode: 27 });
    await wait(`!t.overlay()`, 8000, 'overlay closed');
    assertTrue(await H(`t.textarea().value === '这是一个草稿'`), 'draft preserved');
    const scrollAfter = await H(`(() => { const tr = t.transcript(); return tr ? tr.scrollTop : -1; })()`);
    assertTrue(scrollBefore === scrollAfter, `scroll preserved (${scrollBefore} vs ${scrollAfter})`);
    assertTrue(
      await H(`document.activeElement === t.byLabel('查看上下文')`),
      'focus returned to the context entry control',
    );
    ok();

    // ---- 10. header '查看上下文构成' opens inspector context tab ----
    step('查看上下文构成 opens the inspector context tab');
    await H(`t.click(t.byLabel('查看上下文'))`);
    await wait(`!!t.overlay()`, 8000, 'overlay reopened');
    await H(`t.click(t.buttons('查看上下文构成')[0])`);
    await wait(`(() => {
      if (!t.inspectorOpen() || !t.inspector()) return false;
      const tab = [...t.inspector().querySelectorAll('[role=tab]')].find(el => el.textContent.trim() === '上下文与待办');
      return !!tab && (tab.getAttribute('aria-selected') === 'true' || tab.getAttribute('data-state') === 'active');
    })()`, 8000, 'inspector open with the context tab selected');
    assertTrue(await H(`(() => {
      const tab = [...t.inspector().querySelectorAll('[role=tab]')].find(el => el.textContent.trim() === '上下文与待办');
      return !!tab && (tab.getAttribute('aria-selected') === 'true' || tab.getAttribute('data-state') === 'active');
    })()`), 'the context tab is the selected one');
    ok();

    // ---- 11. close overlay via back button ----
    step('back button closes the overlay');
    await H(`(() => { const b = t.byLabel('关闭上下文页'); return b ? t.click(b) : 'missing'; })()`);
    await wait(`!t.overlay()`, 8000, 'overlay closed via back');
    ok();

    // ---- 12. refresh button invalidates and refetches ----
    step('refresh re-fetches the projection');
    await H(`t.click(t.byLabel('查看上下文'))`);
    await wait(`!!t.overlay() && t.projectionShown()`, 8000, 'overlay open');
    // The projection stat must genuinely change: 2,100 before the
    // refresh, 1,750 after — not merely the same static text re-found.
    await wait(`t.statValue('投影历史') === '2,100'`, 8000, 'pre-refresh projection tokens');
    await cdp.evaluate(`window.__harness.fixture.bumpRevision()`, true);
    await H(`(() => { const b = t.byLabel('刷新上下文页'); if (!b) throw new Error('no refresh button'); return t.click(b); })()`);
    await wait(`t.statValue('投影历史') === '1,750'`, 8000, 'refreshed projection tokens');
    assertTrue(await H(`t.statValue('投影历史') === '1,750'`), 'the stats row shows the refreshed token count');
    ok();

    // ---- 12b. real mouse click on the SVG canvas → layered Esc ----
    step('mouse click on an SVG piece unwinds detail then page via Esc');
    // Point the REAL mouse at the summary rectangle of U1–A1 — no
    // programmatic focus priming anywhere: before the fix, the click
    // left focus on document.body and Esc was dead. The summary rect is
    // the unfilled-stroke rect at y=30: unique on this canvas.
    await H(`t.click(t.byLabel('查看上下文'))`);
    await wait(`!!t.overlay() && t.projectionShown()`, 8000, 'overlay open for mouse path');
    const summaryBox = await H(`(() => {
      const svg = document.querySelector('[aria-label="投影画布"] svg');
      const rect = [...svg.querySelectorAll('rect')].find(r => r.getAttribute('y') === '30' && !r.getAttribute('stroke-width'));
      if (!rect) return null;
      const box = rect.getBoundingClientRect();
      return { x: box.x + box.width / 2, y: box.y + box.height / 2 };
    })()`);
    assertTrue(!!summaryBox, 'the summary rectangle exists on the canvas');
    await cdp.send('Input.dispatchMouseEvent', { type: 'mouseMoved', x: summaryBox.x, y: summaryBox.y });
    await cdp.send('Input.dispatchMouseEvent', { type: 'mousePressed', x: summaryBox.x, y: summaryBox.y, button: 'left', clickCount: 1 });
    await cdp.send('Input.dispatchMouseEvent', { type: 'mouseReleased', x: summaryBox.x, y: summaryBox.y, button: 'left', clickCount: 1 });
    await wait(`t.detailText().includes('这是 block-001 的摘要正文') && document.body.textContent.includes('第一段对话的开始')`, 8000, 'mouse click loads members and summary');
    // The click handed keyboard focus to the piece's toolbar chip —
    // never to document.body, and without the keyboard-only ring.
    assertTrue(await H(`(() => {
      const active = document.activeElement;
      return !!active && active.tagName === 'BUTTON' && active.textContent.includes('U1');
    })()`), 'canvas click moved focus into the toolbar');
    assertTrue(await H(`(() => {
      const svg = document.querySelector('[aria-label="投影画布"] svg');
      return ![...svg.querySelectorAll('rect')].some(r => r.getAttribute('stroke-width') === '2');
    })()`), 'mouse focus paints NO keyboard focus ring');
    // First Esc unwinds the detail only, the second closes the page —
    // exactly the keyboard path's layering, now reachable by mouse users.
    await cdp.send('Input.dispatchKeyEvent', { type: 'keyDown', key: 'Escape', code: 'Escape', windowsVirtualKeyCode: 27 });
    await cdp.send('Input.dispatchKeyEvent', { type: 'keyUp', key: 'Escape', code: 'Escape', windowsVirtualKeyCode: 27 });
    await wait(`!!t.overlay() && !t.detailPanel()`, 8000, 'first Esc after mouse click unwinds the detail');
    await cdp.send('Input.dispatchKeyEvent', { type: 'keyDown', key: 'Escape', code: 'Escape', windowsVirtualKeyCode: 27 });
    await cdp.send('Input.dispatchKeyEvent', { type: 'keyUp', key: 'Escape', code: 'Escape', windowsVirtualKeyCode: 27 });
    await wait(`!t.overlay()`, 8000, 'second Esc after mouse click closes the page');
    assertTrue(await H(`document.activeElement === t.byLabel('查看上下文')`), 'focus returned to the context entry control');
    ok();

    // ---- 13. A-B-A session switching ----
    step('session switching A-B-A keeps overlays per-session sane');
    await cdp.evaluate(`window.__harness.selectSession('fixture-project', 'sess-b')`, true);
    await wait(`!t.overlay() && !!t.textarea()`, 8000, 'session B conversation view');
    // Design: the overlay state dies with the session view's unmount, so
    // nothing of A can show stale content or resurrect on return — the
    // user reopens it explicitly.
    await cdp.evaluate(`window.__harness.selectSession('fixture-project', 'sess-a')`, true);
    await wait(`!t.overlay() && !!t.byLabel('查看上下文')`, 8000, 'session A back, overlay deliberately closed');
    await H(`t.click(t.byLabel('查看上下文'))`);
    await wait(`!!t.overlay() && t.projectionShown()`, 8000, 'overlay reopened after A-B-A');
    ok();

    // ---- 14. undo event tears the view down ----
    step('turn/undone resets the open projection view');
    // Expand the pure result again so a detail IS open when the undo
    // lands; its pre-undo content must never survive the reset.
    await H(`t.click(t.buttons('U3')[0])`);
    await wait(`document.body.textContent.includes('请帮我检查 fixture 的实现')`, 8000, 'piece items before undo');
    await H(`(() => {
      const btn = t.expandButton('R2');
      if (!btn) throw new Error('no expand button on the R2 row');
      return t.click(btn);
    })()`);
    await wait(`t.detailText().includes('list_files')`, 8000, 'detail open before undo');
    await cdp.evaluate(`window.__harness.emitSessionEvent('sess-a', [{ kind: 'turn/undone', payload: { turnId: 't-1', text: 'x' } }], 2)`, true);
    // The reset drops every detail of the old era: the detail panel
    // disappears (mutation-signaled), never showing stale content.
    await wait(`!t.detailPanel()`, 8000, 'pre-undo detail dropped');
    // And convergence is automatic: the projection refetches without the
    // user touching anything, so the open page is not left blank.
    await wait(`t.projectionShown()`, 8000, 'projection reloaded after undo');
    const undoState = await H(`(() => {
      const s = window.__harness.stores.useSessions.getState();
      const t = s.timelines['sess-a'];
      return JSON.stringify({ attached: t?.attached, epoch: t?.epoch, seq: t?.seq, needsResync: t?.needsResync });
    })()`);
    console.log(`  post-undo timeline: ${undoState}`);
    ok();

    // ---- 15. narrow width: track scroll hint appears ----
    step('narrow main area: overlay keeps rendering, width honesty holds');
    // Test hygiene: the inspector opened in step 10 would squeeze the
    // main area at narrow width — close it as a user would, THEN narrow
    // the window: narrow main area, not a zero-width one.
    await H(`(() => {
      if (t.inspectorOpen()) { const b = t.byLabel('收起检查器'); if (!b) throw new Error('no collapse button'); t.click(b); }
      return true;
    })()`);
    await wait(`!t.inspectorOpen()`, 8000, 'inspector collapsed');
    // A genuinely wide projection: many pieces force the content width
    // past any narrow viewport, so the overflow affordance is exercised
    // for real instead of vacuously absent.
    await cdp.evaluate(`window.__harness.fixture.wide = true`, true);
    await H(`(() => { const b = t.byLabel('刷新上下文页'); if (!b) throw new Error('no refresh button'); t.click(b); return true; })()`);
    await wait(`t.buttons('W1–w1').length > 0`, 8000, 'wide projection pieces rendered');
    // Resize to a narrow viewport. The tracks re-measure through their
    // ResizeObserver; the assertion condition itself — hint consistency
    // at the narrow width — is what the watcher waits for, so the test
    // can never pass on a stale pre-resize layout.
    await cdp.send('Emulation.setDeviceMetricsOverride', { width: 520, height: 860, deviceScaleFactor: 1, mobile: false });
    const narrowProbe = `(() => {
      const vp = t.byLabel('投影画布');
      if (!vp || vp.clientWidth >= 700) return false;
      const flagged = vp.dataset.overflow === 'true';
      const overflow = vp.scrollWidth > vp.clientWidth + 1;
      return flagged === overflow ? 'consistent' : false;
    })()`;
    await wait(narrowProbe, 8000, 'narrow-layout consistency');
    const narrow = await H(`(() => {
      const vp = t.byLabel('投影画布');
      return { flagged: vp.dataset.overflow === 'true', overflow: vp.scrollWidth > vp.clientWidth + 1, clientWidth: vp.clientWidth, scrollWidth: vp.scrollWidth };
    })()`);
    console.log(`  narrow-width: flagged=${narrow.flagged} overflow=${narrow.overflow} vp cw=${narrow.clientWidth} sw=${narrow.scrollWidth}`);
    assertTrue(narrow.overflow === true, `the wide fixture genuinely overflows the narrow viewport (cw=${narrow.clientWidth} sw=${narrow.scrollWidth})`);
    assertTrue(narrow.flagged === narrow.overflow, `data-overflow exactly when tracks overflow (flagged=${narrow.flagged}, overflow=${narrow.overflow})`);
    assertTrue(await H(`!t.overlay().textContent.includes('横向滚动')`), 'no horizontal-scroll copy anywhere');
    assertTrue(await H(`!!t.overlay()`), 'overlay renders at narrow width');
    assertTrue(await H(`t.projectionShown()`), 'content present at narrow width');

    // Manual horizontal scrolling with an active selection must stick.
    // Before the fix the scroll-into-view effect re-ran on every render
    // (an unstable layout object) and yanked the view back to 0.
    await H(`t.click(t.buttons('U1')[0])`);
    await wait(`document.body.textContent.includes('第一段对话的开始')`, 8000, 'block selected at narrow width');
    const wheelPos = await H(`(() => {
      const vp = t.byLabel('投影画布');
      const box = vp.getBoundingClientRect();
      return { x: box.x + box.width / 2, y: box.y + box.height / 2 };
    })()`);
    await cdp.send('Input.dispatchMouseEvent', { type: 'mouseWheel', x: wheelPos.x, y: wheelPos.y, deltaX: 240, deltaY: 0 });
    await wait(`(() => {
      const vp = t.byLabel('投影画布');
      return vp && vp.scrollLeft > 0;
    })()`, 8000, 'manual horizontal scroll lands');
    // Let every consequence of the scroll settle — the edge-fade state
    // update, the mask mutation, any layout effect re-run — then the
    // position must STILL be where the user put it.
    await Promise.race([
      cdp.evaluate(`(() => {
        return new Promise(resolve => {
          const quietMs = 300;
          let timer = null;
          const finish = () => {
            observer.disconnect();
            window.removeEventListener('scroll', arm, true);
            window.removeEventListener('resize', arm, true);
            resolve(true);
          };
          const arm = () => {
            if (timer) clearTimeout(timer);
            timer = setTimeout(finish, quietMs);
          };
          const observer = new MutationObserver(arm);
          observer.observe(document, { subtree: true, childList: true, attributes: true, characterData: true });
          window.addEventListener('scroll', arm, true);
          window.addEventListener('resize', arm, true);
          arm();
        });
      })()`, true),
      new Promise((_, reject) => setTimeout(() => reject(new Error('timeout waiting for scroll consequences to settle')), 10000)),
    ]);
    const scrollState = await H(`(() => {
      const vp = t.byLabel('投影画布');
      const cs = getComputedStyle(vp);
      const mask = cs.maskImage || cs.webkitMaskImage || '';
      return { scrollLeft: vp.scrollLeft, mask: mask.slice(0, 90) };
    })()`);
    console.log(`  scroll-preservation: scrollLeft=${scrollState.scrollLeft} mask=${scrollState.mask}`);
    assertTrue(scrollState.scrollLeft > 0, `manual horizontal scroll survives with an active selection (scrollLeft=${scrollState.scrollLeft})`);
    assertTrue(scrollState.mask.includes('rgba(0, 0, 0, 0) 0px'), 'the left edge fade engages once scrolled away from the start');

    // Keyboard-focusing the LAST piece — made fully hidden by a surgical
    // state edit (the fixture itself is immutable) — must scroll its
    // real lower rectangle into the viewport, never its upper track's
    // zero-width insertion point. The surgery compresses the two pieces
    // in front of it, so the tracks genuinely diverge there: the buggy
    // insertion-point x and the real lower-rect x are measurably apart.
    await cdp.evaluate(`(() => {
      const store = window.__harness.stores.useContextView;
      const view = store.getState().views['sess-a'];
      const overview = JSON.parse(JSON.stringify(view.shown.overview));
      // Pieces 6..32 (the wide fixture's W pieces): compressed visible
      // with a large raw count — at the overflow k-floor each one still
      // diverges ~9px between tracks, so the cumulative gap between the
      // hidden piece's upper insertion point and its real lower rect is
      // far beyond the 48px scroll margin: the pre-fix targeting bug
      // leaves the rect outside the viewport measurably, not marginally.
      for (let index = 6; index <= 32; index++) {
        overview.pieces[index].blockId = 'block-divergence-probe';
        overview.pieces[index].rawTokens = 6000;
        overview.pieces[index].projectedTokens = 17;
      }
      // the last piece: fully hidden inside a phantom block
      const last = overview.pieces[overview.pieces.length - 1];
      last.blockId = 'block-hidden-probe';
      last.projectedTokens = 0;
      last.projectedClasses = [];
      store.setState({
        views: { ...store.getState().views, 'sess-a': { ...view, shown: { ...view.shown, overview } } },
      });
    })()`, true);
    await wait(`(() => {
      const svg = document.querySelector('[aria-label="投影画布"] svg');
      if (!svg) return false;
      // the stub band belongs to the hidden piece: its path starts at y 166
      // (regex-free comparison: backslash escapes do not survive the
      // nested template-literal hop into the page).
      return [...svg.querySelectorAll('path')].some(p => p.getAttribute('d').split(' ')[0].endsWith(',166'));
    })()`, 8000, 'hidden-piece stub rendered after surgery');
    await H(`(() => {
      const first = document.querySelector('[role=toolbar] button');
      first.focus();
      return true;
    })()`);
    await cdp.send('Input.dispatchKeyEvent', { type: 'keyDown', key: 'End', code: 'End', windowsVirtualKeyCode: 35 });
    await cdp.send('Input.dispatchKeyEvent', { type: 'keyUp', key: 'End', code: 'End', windowsVirtualKeyCode: 35 });
    await wait(`(() => {
      const vp = t.byLabel('投影画布');
      const svg = vp && vp.querySelector('svg');
      if (!vp || !svg) return false;
      // The farthest lower-track rectangle edge must lie inside the
      // visible window: svg coordinates share the scroller's content
      // coordinate space.
      let maxRight = 0;
      for (const r of svg.querySelectorAll('rect')) {
        if (r.getAttribute('y') === '198') {
          const right = parseFloat(r.getAttribute('x')) + parseFloat(r.getAttribute('width'));
          if (right > maxRight) maxRight = right;
        }
      }
      return maxRight > 0 && maxRight <= vp.scrollLeft + vp.clientWidth + 1;
    })()`, 8000, 'hidden piece lower rect scrolled into view');
    // The keyboard-focused chip must also be fully visible inside the
    // piece toolbar itself — focusing with preventScroll must not leave
    // it clipped outside the overflowing bar's horizontal viewport.
    await wait(`(() => {
      const bar = document.querySelector('[role=toolbar]');
      const last = bar && [...bar.querySelectorAll('button')].at(-1);
      if (!bar || !last || document.activeElement !== last) return false;
      const barRect = bar.getBoundingClientRect();
      const btnRect = last.getBoundingClientRect();
      return btnRect.left >= barRect.left - 1 && btnRect.right <= barRect.right + 1;
    })()`, 8000, 'focused end chip fully visible inside the toolbar');
    const hiddenState = await H(`(() => {
      const vp = t.byLabel('投影画布');
      const bar = document.querySelector('[role=toolbar]');
      const last = [...bar.querySelectorAll('button')].at(-1);
      return {
        scrollLeft: vp.scrollLeft,
        clientWidth: vp.clientWidth,
        focused: document.activeElement === last,
        lastText: last.textContent,
        barScrollLeft: bar.scrollLeft,
      };
    })()`);
    console.log(`  hidden-focus: scrollLeft=${hiddenState.scrollLeft} cw=${hiddenState.clientWidth} focused=${hiddenState.focused} (${hiddenState.lastText}) barScrollLeft=${hiddenState.barScrollLeft}`);
    assertTrue(hiddenState.focused, 'the End key focused the last piece chip');
    assertTrue(hiddenState.barScrollLeft > 0, `the toolbar scrolled horizontally to reveal the focused chip (barScrollLeft=${hiddenState.barScrollLeft})`);
    await cdp.send('Emulation.clearDeviceMetricsOverride', {});
    await cdp.evaluate(`window.__harness.fixture.wide = false`, true);
    ok(`flagged=${narrow.flagged} at width ${narrow.clientWidth}, scroll held at ${scrollState.scrollLeft}`);

    // ---- 16. dark mode prefers-color-scheme renders without breakage ----
    step('dark mode renders');
    // The media-change event of the page IS the emulation signal: the
    // matchMedia listener resolves exactly when the dark query flips.
    await H(`(() => {
      window.__darkProbe = new Promise(resolve => {
        const query = matchMedia('(prefers-color-scheme: dark)');
        if (query.matches) return resolve(true);
        const done = () => { if (query.matches) { query.removeEventListener('change', done); resolve(true); } };
        query.addEventListener('change', done);
      });
      return true;
    })()`);
    await cdp.send('Emulation.setEmulatedMedia', { features: [{ name: 'prefers-color-scheme', value: 'dark' }] });
    const darkApplied = await Promise.race([
      cdp.evaluate(`window.__darkProbe`, true),
      new Promise((_, reject) => setTimeout(() => reject(new Error('timeout waiting for dark media emulation')), 8000)),
    ]);
    assertTrue(darkApplied === true, 'dark media query flipped');
    const bg = await H(`getComputedStyle(document.body).backgroundColor`);
    console.log(`  dark body background: ${bg}`);
    assertTrue(await H(`!!t.overlay()`), 'overlay still present in dark mode');
    await cdp.send('Emulation.setEmulatedMedia', { features: [{ name: 'prefers-color-scheme', value: 'light' }] });
    ok(bg);

    // ---- 17. memory tab: the settled-notes fold never leaks across sessions ----
    step('session switch resets the settled-notes fold (keyed remount)');
    // The Codex P1 finding: the Inspector reuses the SAME MemoryTab
    // instance across session switches (it only updates the sessionId
    // prop), so SettledNotes must rebuild its fold state with the
    // session — key={sessionId}. Without the key a fold opened in one
    // session leaks its expanded state into the next. The leak needs
    // BOTH sessions' memory caches warm before the critical switch:
    // otherwise the entries list empties for the loading moment,
    // SettledNotes unmounts on its own and the test would pass
    // vacuously. Session A is the selection since step 13; each visit
    // activates its 记忆 tab through a REAL mouse press — Radix tabs
    // activate on mousedown/focus, never on a bare programmatic click.
    const pressMemoryTab = async () => {
      const box = await H(`(() => {
        const tab = t.inspector() && [...t.inspector().querySelectorAll('[role=tab]')].find(el => el.textContent.trim() === '记忆');
        if (!tab) return null;
        const r = tab.getBoundingClientRect();
        return { x: r.x + r.width / 2, y: r.y + r.height / 2 };
      })()`);
      assertTrue(!!box, 'the 记忆 tab trigger exists in the inspector');
      await cdp.send('Input.dispatchMouseEvent', { type: 'mouseMoved', x: box.x, y: box.y });
      await cdp.send('Input.dispatchMouseEvent', { type: 'mousePressed', x: box.x, y: box.y, button: 'left', clickCount: 1 });
      await cdp.send('Input.dispatchMouseEvent', { type: 'mouseReleased', x: box.x, y: box.y, button: 'left', clickCount: 1 });
    };
    // Close the leftover overlay of the earlier steps first: the memory
    // tab lives in the main view, not inside the overlay.
    await H(`(() => { const b = t.byLabel('关闭上下文页'); if (b) t.click(b); return true; })()`);
    await wait(`!t.overlay()`, 8000, 'overlay closed before the memory steps');
    // The inspector was collapsed in step 15 — open it again, then make
    // sure session A is the selection (it already is since step 13).
    await H(`(() => { const b = t.byLabel('打开检查器'); if (!b) throw new Error('no open-inspector button'); return t.click(b); })()`);
    await wait(`t.inspectorOpen() && !!t.inspector()`, 8000, 'inspector open for the memory steps');
    await pressMemoryTab();
    // First cache warm: session A's memory renders through the REAL
    // loadMemory → kernel_request memory/list path, per-session fixture
    // answers. Digested/invalid titles start folded away by default.
    await wait(`(() => {
      const el = t.inspector();
      return !!el && el.textContent.includes('session A active note');
    })()`, 8000, 'session A memory loaded');
    assertTrue(await H(`!t.inspector().textContent.includes('session A digested note')`), 'A digested folded by default');
    assertTrue(await H(`!t.inspector().textContent.includes('session A invalid note')`), 'A invalid folded by default');
    // Second cache warm: visit session B, activate its 记忆 tab — this
    // is what keeps the tab MEMORY on the critical return switch below.
    await cdp.evaluate(`window.__harness.selectSession('fixture-project', 'sess-b')`, true);
    // The TopBar title is DOM evidence of the SWITCHED commit itself —
    // the tab click's onValueChange must capture sess-b, never sess-a.
    await wait(`document.body.textContent.includes('会话乙')`, 8000, 'session B committed in the view');
    await pressMemoryTab();
    await wait(`(() => {
      const el = t.inspector();
      return !!el && el.textContent.includes('session B active note');
    })()`, 8000, 'session B memory loaded');
    assertTrue(await H(`!t.inspector().textContent.includes('session B digested note')`), 'B digested folded by default');
    // Back to A — both caches warm now, so the critical switch at the
    // end never sees an empty loading state. No 记忆 click needed: each
    // session remembers its own inspector tab.
    await cdp.evaluate(`window.__harness.selectSession('fixture-project', 'sess-a')`, true);
    await wait(`document.body.textContent.includes('会话甲')`, 8000, 'session A committed again');
    await wait(`(() => {
      const el = t.inspector();
      return !!el && el.textContent.includes('session A active note');
    })()`, 8000, 'session A memory re-shown');
    // Open the fold as the user does: the settled group's header button.
    await H(`(() => {
      const btn = [...t.inspector().querySelectorAll('button')].find(b => b.textContent.includes('已消化或已作废的随手记'));
      if (!btn) throw new Error('no settled-notes fold toggle');
      return t.click(btn);
    })()`);
    await wait(`(() => {
      const el = t.inspector();
      return !!el && el.textContent.includes('session A digested note') && el.textContent.includes('session A invalid note');
    })()`, 8000, 'A settled notes expanded');
    // The invalid note keeps its strike-through inside the fold.
    assertTrue(
      await H(`(() => {
        const row = [...t.inspector().querySelectorAll('span')].find(s => s.textContent.includes('session A invalid note'));
        return !!row && typeof row.className === 'string' && row.className.includes('line-through');
      })()`),
      'the invalid note keeps its strike-through once expanded',
    );
    // The critical switch: same MemoryTab instance, new sessionId prop,
    // warm cache on both sides. The fold must NOT leak open into B.
    await cdp.evaluate(`window.__harness.selectSession('fixture-project', 'sess-b')`, true);
    await wait(`(() => {
      const el = t.inspector();
      return !!el && el.textContent.includes('session B active note');
    })()`, 8000, 'session B memory shown after the critical switch');
    assertTrue(
      await H(`!t.inspector().textContent.includes('session B digested note')`),
      'B starts collapsed — the fold state must not leak across the session switch',
    );
    assertTrue(await H(`!t.inspector().textContent.includes('session B invalid note')`), 'B invalid folded too');
    assertTrue(await H(`!t.inspector().textContent.includes('session A active note')`), "A's notes are gone");
    // And the fold still WORKS in B — collapsed by default is a toggle,
    // not a wall.
    await H(`(() => {
      const btn = [...t.inspector().querySelectorAll('button')].find(b => b.textContent.includes('已消化或已作废的随手记'));
      if (!btn) throw new Error('no settled-notes fold toggle in session B');
      return t.click(btn);
    })()`);
    await wait(`(() => {
      const el = t.inspector();
      return !!el && el.textContent.includes('session B digested note') && el.textContent.includes('session B invalid note');
    })()`, 8000, 'B settled notes expand on click');
    ok('fold resets on the switch, still toggles in B');

    // ---- 18. live language switching: zh → en → zh, no reload ----
    step('settings language picker switches the UI language live');
    // The composer's context button label is production t() output: in zh
    // it is 查看上下文, in en View context. The settings page radio drives
    // ui_set_language through the real invoke boundary (fixture-backed).
    assertTrue(await H(`!!t.byLabel('查看上下文')`), 'zh baseline: composer context button is Chinese');
    // Open the settings view through the real sidebar button.
    await H(`(() => {
      const btn = t.buttons('设置').find(b => b.closest('aside'));
      if (!btn) throw new Error('no sidebar settings button');
      return t.click(btn);
    })()`);
    await wait(`document.body.textContent.includes('语言')`, 8000, 'settings page shows the language row');
    assertTrue(await H(`document.body.textContent.includes('跟随系统')`), 'zh baseline: language options render in Chinese');
    // Pick English through the real radio input of the picker.
    await H(`(() => {
      const radio = [...document.querySelectorAll('input[type=radio][name=ui-language]')].find(r => {
        const label = r.closest('label');
        return label && label.textContent.trim() === 'English';
      });
      if (!radio) throw new Error('no English radio in the language row');
      radio.click();
      return true;
    })()`);
    await wait(`document.documentElement.lang === 'en'`, 8000, 'html lang flips to en');
    // Live re-render evidence, no reload: the settings page itself now
    // speaks English, and back in the main view the composer does too.
    await wait(`document.body.textContent.includes('Follow system')`, 8000, 'settings re-renders in English');
    assertTrue(await H(`!document.body.textContent.includes('跟随系统')`), 'no Chinese option label left in English mode');
    // The preference answer went through the invoke boundary: re-reading
    // it returns the persisted choice (fixture mirror of ui-prefs.json).
    const persisted = await H(`window.__TAURI_INTERNALS__.invoke('ui_get_language')`);
    assertTrue(persisted && persisted.preference === 'en' && persisted.language === 'en', `ui_get_language reports the persisted en choice (got ${JSON.stringify(persisted)})`);
    // Back to the main view: the composer button must be English without
    // any reload — the store subscription re-rendered it.
    await H(`(() => {
      const btn = t.buttons('Settings').find(b => b.closest('aside'));
      if (!btn) throw new Error('no sidebar settings button in en');
      return t.click(btn);
    })()`);
    await wait(`!!t.byLabel('View context')`, 8000, 'composer context button in English');
    assertTrue(await H(`!t.byLabel('查看上下文')`), 'no Chinese composer label left in English mode');
    assertTrue(await H(`document.body.textContent.includes('Memory') || !!t.byLabel('View context')`), 'en main view renders');
    // And back to Chinese: the round trip restores every label.
    await H(`(() => {
      const btn = t.buttons('Settings').find(b => b.closest('aside'));
      if (!btn) throw new Error('no sidebar settings button in en for return');
      return t.click(btn);
    })()`);
    await wait(`document.body.textContent.includes('Language')`, 8000, 'settings page in English');
    await H(`(() => {
      const radio = [...document.querySelectorAll('input[type=radio][name=ui-language]')].find(r => {
        const label = r.closest('label');
        return label && label.textContent.trim() === '中文';
      });
      if (!radio) throw new Error('no 中文 radio in the language row');
      radio.click();
      return true;
    })()`);
    await wait(`document.documentElement.lang === 'zh-Hans'`, 8000, 'html lang back to zh-Hans');
    await H(`(() => {
      const btn = t.buttons('设置').find(b => b.closest('aside'));
      if (!btn) throw new Error('no sidebar settings button in zh again');
      return t.click(btn);
    })()`);
    await wait(`!!t.byLabel('查看上下文')`, 8000, 'composer context button back in Chinese');
    ok('zh → en → zh round trip with persisted preference');

    // ---- 21. appearance picker: pins override the system, system follows live ----
    // The cascade itself is the production CSS of tokens.css: the media
    // query drives :root:not(.light), the pins are the root dark/light
    // classes toggled by src/appearance.ts. Every wait below resolves on
    // the consequence (class flip, computed color) through the watcher —
    // never a fixed sleep.
    step('settings appearance picker overrides and follows the system');
    const emulate = async value => {
      // Event-confirmed emulation: the probe resolves on the media
      // query's change event — or immediately when the page ALREADY is
      // in the target state (a no-op emulation never fires an event,
      // and waiting for one would be a mutual-wait deadlock).
      await H(`(() => {
        const target = '${value}';
        window.__mediaFlip = new Promise(resolve => {
          const query = matchMedia('(prefers-color-scheme: dark)');
          const want = target === 'dark';
          if (query.matches === want) return resolve(true);
          const done = () => { if (query.matches === want) { query.removeEventListener('change', done); resolve(true); } };
          query.addEventListener('change', done);
        });
        return true;
      })()`);
      await cdp.send('Emulation.setEmulatedMedia', { features: [{ name: 'prefers-color-scheme', value }] });
      await Promise.race([
        cdp.evaluate(`window.__mediaFlip`, true),
        new Promise((_, reject) => setTimeout(() => reject(new Error(`timeout waiting for ${value} media emulation`)), 8000)),
      ]);
    };
    // The shark backdrop is the one canvas consumer of the effective
    // appearance: its stage pixels are the palette truth (dark #000,
    // light #f7f6f3), sampled inline below. Selection 'none' mounts it
    // in the main view.
    // The canvas consumer probe: SharkPlate's inline background IS the
    // stage colour chosen through useEffectiveDark() — the same hook the
    // shark backdrop renders from — and it is plain DOM (attribute
    // mutations signal the watcher). Plate colours: dark rgba(0,0,0,…),
    // light rgba(247,246,243,…). It mounts whenever nothing/a draft is
    // selected; the settings page unmounts it.
    const plateDark = `!!document.querySelector('div[style*="rgba(0, 0, 0, 0.94)"]')`;
    const plateLight = `!!document.querySelector('div[style*="rgba(247, 246, 243, 0.94)"]')`;
    // Deterministic start: light system, main view. (The run ends the
    // language round trip in the main view with session A selected.)
    await emulate('light');
    await wait(`getComputedStyle(document.body).backgroundColor === 'rgb(255, 255, 255)'`, 8000, 'light baseline body');
    await cdp.evaluate(`window.__harness.stores.useSessions.setState({ selection: { kind: 'none' } })`, false);
    await wait(plateLight, 8000, 'shark plate light at baseline');
    // Open the settings through the sidebar; the appearance row mirrors
    // the language row: 跟随系统 / 浅色 / 深色.
    await H(`(() => {
      const btn = t.buttons('设置').find(b => b.closest('aside'));
      if (!btn) throw new Error('no sidebar settings button');
      return t.click(btn);
    })()`);
    await wait(`[...document.querySelectorAll('input[type=radio][name=ui-appearance]')].length === 3`, 8000, 'three appearance radios');
    const radios = await H(`[...document.querySelectorAll('input[type=radio][name=ui-appearance]')].map(r => ({ label: r.closest('label').textContent.trim(), checked: r.checked, disabled: r.disabled }))`);
    assertTrue(JSON.stringify(radios.map(r => r.label)) === JSON.stringify(['跟随系统', '浅色', '深色']), `the appearance options in order (got ${JSON.stringify(radios)})`);
    assertTrue(radios[0].checked === true && !radios[0].disabled, `system checked and enabled at boot (got ${JSON.stringify(radios)})`);
    // Pin dark on the LIGHT system: class + computed colors must move,
    // and the ui_set_appearance call went through the real boundary.
    await H(`(() => {
      const radio = [...document.querySelectorAll('input[type=radio][name=ui-appearance]')].find(r => r.closest('label').textContent.trim() === '深色');
      radio.click();
      return true;
    })()`);
    await wait(`document.documentElement.classList.contains('dark') && getComputedStyle(document.body).backgroundColor === 'rgb(24, 24, 24)'`, 8000, 'pinned dark overrides the light system');
    const persistedDark = await H(`window.__TAURI_INTERNALS__.invoke('ui_get_appearance')`);
    assertTrue(persistedDark && persistedDark.preference === 'dark', `the pin persisted through the invoke boundary (got ${JSON.stringify(persistedDark)})`);
    // Back to the main view: the plate is the dark stage colour — the
    // hook consumer followed the pin, not the (light) media query.
    await H(`(() => {
      const btn = t.buttons('设置').find(b => b.closest('aside'));
      if (!btn) throw new Error('no sidebar settings button for return');
      return t.click(btn);
    })()`);
    await wait(plateDark, 8000, 'dark shark plate under the pin');
    ok('pin dark on a light system: cascade + hook consumer + persistence');

    step('pin light suppresses a dark system');
    // Flip the SYSTEM to dark while the pin is dark: nothing may change
    // visually (dark already), so go straight to the real experiment —
    // pin light while the system is dark. The body must go white.
    await emulate('dark');
    await wait(`matchMedia('(prefers-color-scheme: dark)').matches`, 8000, 'system dark emulated');
    await H(`(() => {
      const btn = t.buttons('设置').find(b => b.closest('aside'));
      if (!btn) throw new Error('no sidebar settings button');
      return t.click(btn);
    })()`);
    await wait(`[...document.querySelectorAll('input[type=radio][name=ui-appearance]')].length === 3`, 8000, 'settings appearance row again');
    await H(`(() => {
      const radio = [...document.querySelectorAll('input[type=radio][name=ui-appearance]')].find(r => r.closest('label').textContent.trim() === '浅色');
      radio.click();
      return true;
    })()`);
    await wait(`document.documentElement.classList.contains('light') && getComputedStyle(document.body).backgroundColor === 'rgb(255, 255, 255)'`, 8000, 'pinned light suppresses the dark system');
    // The :root token proof, not only the body: the panel variable is
    // the light value while the media query still matches dark.
    assertTrue(await H(`(() => {
      if (!matchMedia('(prefers-color-scheme: dark)').matches) return false;
      return getComputedStyle(document.documentElement).getPropertyValue('--ds-panel').trim() === '#fafafa';
    })()`), 'light tokens win while the system stays dark');
    ok('pin light on a dark system: media query overridden');

    step('follow-system tracks live system appearance changes');
    // Back to 跟随系统 under the dark system: the follower must turn
    // dark — the effective dark class on <html>, same mechanism as the
    // pins (the media-query branch agreeing behind it).
    await H(`(() => {
      const radio = [...document.querySelectorAll('input[type=radio][name=ui-appearance]')].find(r => r.closest('label').textContent.trim() === '跟随系统');
      radio.click();
      return true;
    })()`);
    await wait(`document.documentElement.classList.contains('dark') && !document.documentElement.classList.contains('light') && getComputedStyle(document.body).backgroundColor === 'rgb(24, 24, 24)'`, 8000, 'follow system adopts the dark system');
    const persistedSystem = await H(`window.__TAURI_INTERNALS__.invoke('ui_get_appearance')`);
    assertTrue(persistedSystem && persistedSystem.preference === 'system', `follow-system persisted (got ${JSON.stringify(persistedSystem)})`);
    // THE live-following experiment: flip the emulated system WITHOUT
    // touching the picker. The cascade repaints and the store's
    // matchMedia listener flips the hook consumer — observed after
    // returning to the main view, plate light again.
    await emulate('light');
    await wait(`document.documentElement.classList.contains('light') && !document.documentElement.classList.contains('dark') && getComputedStyle(document.body).backgroundColor === 'rgb(255, 255, 255)'`, 8000, 'body and classes follow the system flip live');
    await H(`(() => {
      const btn = t.buttons('设置').find(b => b.closest('aside'));
      if (!btn) throw new Error('no sidebar settings button for return');
      return t.click(btn);
    })()`);
    await wait(plateLight, 8000, 'shark plate follows the system flip live');
    // Sanity: the language persisted from step 20 is untouched by all
    // the appearance writes — ui-prefs carries both fields.
    const languageAfter = await H(`window.__TAURI_INTERNALS__.invoke('ui_get_language')`);
    assertTrue(languageAfter && languageAfter.preference === 'zh', `the appearance writes never touched the language preference (got ${JSON.stringify(languageAfter)})`);
    ok('system flip repaints css + canvas live; language pref intact');

    assertTrue(consoleErrors.length === 0, `no page exceptions (got: ${consoleErrors.join('; ')})`);

    console.log(`\nbrowser harness: ${results.length}/${results.length} checks passed`);
    cleanup();
    process.exit(0);
  } catch (error) {
    console.error(`\nFAIL in step "${current}": ${error.message ?? error}`);
    if (viteErr) console.error(`vite stderr tail: ${viteErr.slice(-300)}`);
    if (chromeErr) console.error(`chrome stderr tail: ${chromeErr.slice(-400)}`);
    cleanup();
    process.exit(1);
  }
}

await main();

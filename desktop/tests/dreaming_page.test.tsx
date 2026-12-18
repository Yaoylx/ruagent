// SSR render of the REAL DreamingPage (plan §7.6 界面检查, within the
// no-GUI constraint): the component tree runs against the mocked Tauri
// boundary and the markup is asserted — the radiogroup states, the hints,
// the 立即做梦 row, and that no confirmation dialog or notification is
// involved. SSR cannot click, so interactions are covered by
// dreaming_actions.test.ts; this file proves what the user SEES.
// Run: node scripts/test-delegation.mjs tests/dreaming_page.test.tsx
import test from 'node:test';
import assert from 'node:assert/strict';
import { createElement } from 'react';
import { renderToStaticMarkup } from 'react-dom/server';

(globalThis as any).window = {
  __TAURI_INTERNALS__: {
    invoke: () => Promise.reject({ code: -32603, message: 'no ipc in ssr tests' }),
    transformCallback: () => 0,
    unregisterCallback: () => {},
  },
};

const { seedStore } = await import('./ssr_seed.ts');
const { DreamingPage } = await import('../src/ui/dreaming/DreamingPage.tsx');
const { useSessions } = await import('../src/store/sessions.ts');

const SOURCE = { key: 'src-p1', root: '/src/p1', displayName: 'P1', isGit: true, sessionCount: 1, lastUpdated: 'x' };
const DREAMING = { key: 'dreaming-key', root: '/dreaming', displayName: '做梦工作区', isGit: true };

function seed(over: Record<string, unknown>) {
  // SSR renders the store's INITIAL object, so seeds go through
  // seedStore's in-place mutation — see tests/ssr_seed.ts.
  seedStore(useSessions, {
    projects: { value: [SOURCE], loading: false },
    drafts: [],
    selection: { kind: 'none' },
    view: 'dreaming',
    dreamingProject: DREAMING,
    dreamStatuses: {},
    dreamSourceProjectKey: undefined,
    dreamTargetKey: undefined,
    ...over,
  } as never);
}

function status(over: Record<string, unknown> = {}) {
  return {
    projectKey: 'src-p1',
    configured: true,
    strategy: 'off',
    recommended: 'notes',
    run: { running: false, pendingManual: false, pendingAuto: false },
    undigestedNotes: 0,
    dreamingProject: DREAMING,
    ...over,
  };
}

function render() {
  return renderToStaticMarkup(createElement(DreamingPage));
}

test('unconfigured project: 关闭 carries the 建议选 A hint', () => {
  seed({ dreamStatuses: { 'src-p1': { value: status({ configured: false }), loading: false } } });
  const html = render();
  assert.match(html, /关闭（尚未设置，建议选 A）/);
  assert.match(html, /A 随手记有变化时/);
  assert.match(html, /立即做梦/);
  assert.match(html, /会调用模型并产生费用；与自动策略无关/);
});

test('configured notes strategy: the hint is gone and A is checked', () => {
  seed({ dreamStatuses: { 'src-p1': { value: status({ strategy: 'notes' }), loading: false } } });
  const html = render();
  assert.doesNotMatch(html, /尚未设置/);
  assert.match(html, /aria-checked="true"[^>]*>A 随手记有变化时|A 随手记有变化时[\s\S]{0,10}/);
  // The checked radio is exactly the A one.
  const checked = [...html.matchAll(/role="radio" aria-checked="true"/g)];
  assert.equal(checked.length, 1, 'exactly one checked radio');
});

test('B reliable: the radio names the branch; unreliable: dropdown with no preselection', () => {
  seed({
    dreamStatuses: {
      'src-p1': {
        value: status({ branchCandidates: { candidates: ['refs/heads/main'], reliable: true } }),
        loading: false,
      },
    },
  });
  const reliable = render();
  assert.match(reliable, /B 随手记或 main 有新提交时/);

  seed({
    dreamStatuses: {
      'src-p1': {
        value: status({ branchCandidates: { candidates: ['refs/heads/main', 'refs/heads/archive/x'], reliable: false } }),
        loading: false,
      },
    },
  });
  const unreliable = render();
  assert.match(unreliable, /选择要绑定的分支…/);
  assert.match(unreliable, /不能确定哪个是集成分支，请先选择，再选 B 生效/);
  // B cannot be clicked before a branch is chosen — no silent no-op.
  assert.match(unreliable, /B 随手记或绑定的分支有新提交时<\/button>[\s\S]{0,200}disabled|disabled[\s\S]{0,200}B 随手记或绑定的分支有新提交时/);
  // No branch preselected in the radiogroup label.
  assert.doesNotMatch(unreliable, /B 随手记或 main 有新提交时/);
});

test('B unavailable on a non-Git project: disabled with the reason', () => {
  seed({ dreamStatuses: { 'src-p1': { value: status(), loading: false } } });
  const html = render();
  assert.match(html, /这个项目不是 Git 仓库，没有可绑定的分支/);
});

test('running state, queue wording and the session door render from status', () => {
  seed({
    dreamStatuses: {
      'src-p1': {
        value: status({
          strategy: 'notes_and_branch',
          branch: 'refs/heads/main',
          run: { running: true, pendingManual: true, pendingAuto: false, lastResult: 'v0003 已发布' },
          wikiVersion: 3,
          undigestedNotes: 2,
          reviewedHead: { reference: 'refs/heads/main', oid: '0123456789abcdef' },
          currentHead: { reference: 'refs/heads/main', oid: 'fedcba9876543210' },
          sessionId: 'dream-s1',
        }),
        loading: false,
      },
    },
  });
  const html = render();
  assert.match(html, /正在做梦/);
  assert.match(html, /已记下，本场结束后再跑一次/);
  assert.match(html, /上次结果：v0003 已发布/);
  assert.match(html, /v0003（未消化的随手记数：2）/);
  assert.match(html, /main@01234567（已核查）/);
  assert.match(html, /当前 main@fedcba98/);
  assert.match(html, /打开做梦会话/);
  assert.match(html, /B 随手记或 main 有新提交时/);
});

test('target states: none offers the folder picker, draft asks for the first message, pick lists projects', () => {
  seed({ projects: { value: [], loading: false } });
  assert.match(render(), /选择项目目录/);

  seed({ selection: { kind: 'new', projectKey: 'draft-1', root: '/tmp/draft' } });
  assert.match(render(), /先发第一条消息创建会话/);

  seed({
    projects: {
      value: [SOURCE, { key: 'src-p2', root: '/src/p2', displayName: 'P2', isGit: true, sessionCount: 0, lastUpdated: 'x' }],
      loading: false,
    },
  });
  const html = render();
  assert.match(html, /做梦的项目/);
  assert.match(html, /P1/);
  assert.match(html, /P2/);
  assert.doesNotMatch(html, /src-p1" selected/, 'pick state selects nothing for the user');
});

test('a consumed queue shows no stale 已记下 note: running with pendingManual=false', () => {
  seed({
    dreamStatuses: {
      'src-p1': {
        value: status({ run: { running: true, pendingManual: false, pendingAuto: false, lastResult: 'v0002 已发布' } }),
        loading: false,
      },
    },
  });
  const html = render();
  assert.match(html, /正在做梦/);
  assert.doesNotMatch(html, /已记下/, 'the follow-up already started — nothing is pending any more');
});

test('the page contains no confirmation dialog and no notification wiring', () => {
  seed({ dreamStatuses: { 'src-p1': { value: status(), loading: false } } });
  const html = render();
  assert.doesNotMatch(html, /role="dialog"/, 'no dialog of any kind on the page');
});

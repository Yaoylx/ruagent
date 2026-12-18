import { useEffect, useState, type ReactNode } from 'react';
import { pickProject, viewDreamSession } from '../../kernel/actions';
import { describeError } from '../../kernel/client';
import { configureDream, dreamBranchState, dreamStrategyOptions, dreamTargetOf, loadDreamStatus, runDream, type DreamTarget } from '../../kernel/dreaming';
import type { DreamStatusResult } from '../../protocol/generated/DreamStatusResult';
import type { DreamStrategyWire } from '../../protocol/generated/DreamStrategyWire';
import { useSessions } from '../../store/sessions';
import { Button, cx, EmptyState, ErrorText, Spinner } from '../common/ui';
import { t, useT } from '../../l10n/t';

function Section({ title, children }: { title: string; children: ReactNode }) {
  useT();
  return (
    <section className="mt-8">
      <h2 className="mb-2 text-sm font-medium text-ink-3">{title}</h2>
      <div className="divide-y divide-line rounded-md bg-tile">{children}</div>
    </section>
  );
}

function Row({ label, children }: { label: string; children: ReactNode }) {
  useT();
  return (
    <div className="flex min-h-10 items-start gap-4 px-4 py-2.5 text-sm">
      <div className="w-36 shrink-0 text-ink-3">{label}</div>
      <div className="selectable min-w-0 flex-1 break-words text-ink">{children}</div>
    </div>
  );
}

const shortRef = (ref: string) => ref.replace(/^refs\/heads\//, '');
const shortOid = (oid: string) => oid.slice(0, 8);

/// Which project the dreaming page targets right now — the store shape
/// reduced to the pure function's plain inputs. The result MUST be a
/// stable reference across unchanged inputs: `useSyncExternalStore`
/// re-reads the selector after every render and treats a fresh object
/// as a changed snapshot — an uncached resolver is an infinite render
/// loop in the real app (React error #185) even though SSR never sees it.
let targetCache: { fingerprint: string; target: DreamTarget } | null = null;
function targetFor(s: {
  selection: { kind: string; projectKey?: string };
  projects: { value?: { key: string }[] };
  dreamingProject?: { key: string };
  dreamSourceProjectKey?: string;
  dreamTargetKey?: string;
}): DreamTarget {
  const selectionKey =
    s.selection.kind === 'none' ? 'none' : `${s.selection.kind}:${s.selection.projectKey ?? ''}`;
  const keys = (s.projects.value ?? []).map(p => p.key).join(',');
  const fingerprint = [selectionKey, keys, s.dreamingProject?.key ?? '', s.dreamSourceProjectKey ?? '', s.dreamTargetKey ?? ''].join('|');
  if (targetCache?.fingerprint === fingerprint) return targetCache.target;
  const target = dreamTargetOf(s);
  targetCache = { fingerprint, target };
  return target;
}

function useDreamTarget(): DreamTarget {
  return useSessions(targetFor);
}

function StrategyPicker({ projectKey, status }: { projectKey: string; status: DreamStatusResult }) {
  useT();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  /// The branch the user confirmed in the dropdown. Choosing it is only
  /// the confirmation — it never configures anything by itself; picking
  /// the B radio afterwards is what enables the strategy.
  const [chosenBranch, setChosenBranch] = useState<string | null>(null);
  const branch = dreamBranchState(status);
  // The choice is validated against the CURRENT candidates every time
  // the status refreshes: a branch deleted upstream is no longer
  // bindable, so it must leave the radio label AND any configure call —
  // the page falls back to the reliable candidate or asks for a fresh
  // choice. The existing binding (`status.branch` while B is on) is the
  // daemon's own fact and is never validated away: it is what is
  // actually in effect.
  const branchCandidatesNow = branch.kind === 'reliable' || branch.kind === 'unreliable' ? branch.candidates : [];
  const chosenValid = chosenBranch && branchCandidatesNow.includes(chosenBranch) ? chosenBranch : null;
  const configure = async (next: DreamStrategyWire, branchRef?: string) => {
    setBusy(true);
    setError(null);
    try {
      await configureDream(projectKey, next, branchRef);
    } catch (cause) {
      setError(describeError(cause));
    } finally {
      setBusy(false);
    }
  };
  // The radio label names exactly the branch a click would bind — the
  // confirmed choice first — so the words and the wire never disagree.
  const { checked, options } = dreamStrategyOptions({ ...status, ...(chosenValid ? { chosenBranch: chosenValid } : {}) });
  // B's effective branch: the confirmed choice first, then the existing
  // binding, then a reliable preselection. Unreliable and never chosen:
  // B stays disabled — a clickable radio that does nothing is a trap.
  const boundRef = status.strategy === 'notes_and_branch' ? status.branch : undefined;
  const bRef = chosenValid ?? boundRef ?? (branch.kind === 'reliable' ? branch.ref : undefined);
  const branchCandidates = branchCandidatesNow;
  const showBranchPicker = branchCandidates.length > 0 && (branch.kind === 'unreliable' || status.strategy === 'notes_and_branch');
  return (
    <div className="flex flex-col gap-1.5">
      <div className="flex flex-wrap gap-1" role="radiogroup" aria-label={t('做梦策略')}>
        {options.map(option => {
          const isB = option.value === 'notes_and_branch';
          const disabled = busy || !!option.disabledReason || (isB && !bRef);
          const title = option.disabledReason ?? (isB && !bRef ? t('先在下面选择要绑定的分支') : undefined);
          return (
            <button
              key={option.value}
              type="button"
              role="radio"
              aria-checked={checked === option.value}
              disabled={disabled}
              title={title}
              onClick={() => {
                if (option.value === checked && !isB) return;
                if (!isB) {
                  void configure(option.value);
                  return;
                }
                // B: the branch is confirmed (dropdown choice, existing
                // binding or reliable preselection) — clicking the radio
                // is the act that enables it, never the dropdown alone.
                if (bRef) void configure('notes_and_branch', bRef);
              }}
              className={cx(
                'h-7 rounded-2xs px-2.5 text-xs disabled:opacity-40',
                checked === option.value ? 'bg-raised text-ink shadow-raised' : 'bg-tile-hover text-ink-3 hover:text-ink',
              )}
            >
              {option.label}
            </button>
          );
        })}
      </div>
      {showBranchPicker && (
        <div className="flex flex-wrap items-center gap-2">
          <select
            aria-label={t('绑定分支')}
            disabled={busy}
            value={chosenValid ?? boundRef ?? ''}
            onChange={e => {
              // Only the confirmation — never a configure by itself.
              if (e.target.value) setChosenBranch(e.target.value);
            }}
            className="h-7 rounded-xs bg-tile-hover px-2 text-xs text-ink outline-none"
          >
            <option value="" disabled>
              {t('选择要绑定的分支…')}
            </option>
            {branchCandidates.map(ref => (
              <option key={ref} value={ref}>
                {shortRef(ref)}
              </option>
            ))}
          </select>
          <span className="text-xs text-ink-4">
            {chosenValid && chosenValid !== boundRef
              ? t('再选 B 生效')
              : boundRef
                ? t("已绑定 {{v0}}；换分支后选 B 重新绑定", { v0: shortRef(boundRef) })
                : t('不能确定哪个是集成分支，请先选择，再选 B 生效')}
          </span>
        </div>
      )}
      {error && <ErrorText className="text-xs">{error}</ErrorText>}
    </div>
  );
}

function RunButton({ projectKey, status }: { projectKey: string; status: DreamStatusResult }) {
  useT();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  // The note is derived from the daemon's own status and nothing else:
  // `pendingManual` is true exactly while the daemon still owes the
  // follow-up run. The moment the queued run is consumed it is false —
  // a running follow-up is already happening, never still pending — and
  // no local memory of the click may pretend otherwise. The one-click
  // gap between the request and the status refresh it triggers is
  // covered by the button's own busy state.
  const queued = status.run.pendingManual;
  return (
    <div className="flex flex-col gap-1.5">
      <div className="flex items-center gap-2">
        <Button
          variant="primary"
          busy={busy}
          onClick={() => {
            setBusy(true);
            setError(null);
            void runDream(projectKey)
              .catch(cause => setError(describeError(cause)))
              .finally(() => setBusy(false));
          }}
        >
          {t('立即做梦')}
        </Button>
        <span className="text-xs text-ink-4">{t('会调用模型并产生费用；与自动策略无关')}</span>
      </div>
      {queued && <div className="text-xs text-ink-3">{t('已记下，本场结束后再跑一次')}</div>}
      {error && <ErrorText className="text-xs">{error}</ErrorText>}
    </div>
  );
}

function StatusRows({ projectKey, status }: { projectKey: string; status: DreamStatusResult }) {
  useT();
  const [error, setError] = useState<string | null>(null);
  const [opening, setOpening] = useState(false);
  const run = status.run;
  const runText = run.running
    ? t('正在做梦')
    : run.pendingManual
      ? t('排队中（手动）')
      : run.pendingAuto
        ? t('排队中（自动）')
        : t('空闲');
  const dreamingKey = status.dreamingProject?.key;
  return (
    <>
      <Row label={t('运行状态')}>
        <div className="flex flex-col gap-1">
          <span>{runText}</span>
          {run.lastResult && <span className="text-xs text-ink-3">{t("上次结果：{{v0}}", { v0: run.lastResult })}</span>}
        </div>
      </Row>
      <Row label={'wiki'}>
        {status.wikiVersion !== undefined
          ? t("v{{v0}}（未消化的随手记数：{{v1}}）", { v0: String(status.wikiVersion).padStart(4, '0'), v1: status.undigestedNotes })
          : t("还没有 wiki，首次做梦会从头构建（未消化的随手记数：{{v0}}）", { v0: status.undigestedNotes })}
      </Row>
      {status.strategy === 'notes_and_branch' && (
        <Row label={t('绑定分支')}>
          <div className="flex flex-col gap-1 font-mono text-xs">
            {status.reviewedHead ? (
              <span>{t("{{v0}}@{{v1}}（已核查）", { v0: shortRef(status.reviewedHead.reference), v1: shortOid(status.reviewedHead.oid) })}</span>
            ) : (
              <span>{t('还没有核查过')}</span>
            )}
            {status.currentHead ? (
              <span>{t("当前 {{v0}}@{{v1}}", { v0: shortRef(status.currentHead.reference), v1: shortOid(status.currentHead.oid) })}</span>
            ) : (
              <span className="text-warning">{t('绑定的分支现在不存在')}</span>
            )}
          </div>
        </Row>
      )}
      <Row label={t('做梦会话')}>
        {status.sessionId && dreamingKey ? (
          <div className="flex flex-col items-start gap-1">
            <Button
              busy={opening}
              onClick={() => {
                setOpening(true);
                setError(null);
                void viewDreamSession(projectKey, dreamingKey, status.sessionId!)
                  .catch(cause => setError(describeError(cause)))
                  .finally(() => setOpening(false));
              }}
            >
              {t('打开做梦会话')}
            </Button>
            {error && <ErrorText className="text-xs">{error}</ErrorText>}
          </div>
        ) : (
          <span className="text-ink-4">{t('第一场做梦开始后创建；打开后可以像普通会话一样交互')}</span>
        )}
      </Row>
    </>
  );
}

function ProjectDreaming({ projectKey }: { projectKey: string }) {
  useT();
  const entry = useSessions(s => s.dreamStatuses[projectKey]);
  useEffect(() => {
    void loadDreamStatus(projectKey);
  }, [projectKey]);
  if (entry?.error) return <ErrorText className="mt-8">{t("做梦状态读取失败：{{v0}}", { v0: entry.error })}</ErrorText>;
  if (!entry?.value) {
    return (
      <div className="mt-8">
        <Spinner label={t('读取做梦状态')} />
      </div>
    );
  }
  const status = entry.value;
  const name = useSessions.getState().projects.value?.find(p => p.key === projectKey)?.displayName ?? projectKey;
  return (
    <>
      <div className="mt-2 text-sm text-ink-3">{t("项目：{{v0}}", { v0: name })}</div>
      <Section title={t('自动做梦策略')}>
        <div className="px-4 py-2.5">
          <StrategyPicker projectKey={projectKey} status={status} />
        </div>
      </Section>
      <Section title={t('手动')}>
        <div className="px-4 py-2.5">
          <RunButton projectKey={projectKey} status={status} />
        </div>
      </Section>
      <Section title={t('状态')}>
        <StatusRows projectKey={projectKey} status={status} />
      </Section>
    </>
  );
}

function ProjectPicker({ projectKeys, currentKey }: { projectKeys: string[]; currentKey?: string }) {
  useT();
  const projects = useSessions(s => s.projects.value ?? []);
  return (
    <div className="mt-2 flex items-center gap-2">
      <span className="text-sm text-ink-3">{t('项目：')}</span>
      <select
        aria-label={t('做梦的项目')}
        value={currentKey ?? ''}
        onChange={e => {
          if (e.target.value) useSessions.setState({ dreamTargetKey: e.target.value });
        }}
        className="h-7 rounded-xs bg-tile-hover px-2 text-sm text-ink outline-none"
      >
        {!currentKey && (
          <option value="" disabled>
            {t('选择…')}
          </option>
        )}
        {projectKeys.map(key => (
          <option key={key} value={key}>
            {projects.find(p => p.key === key)?.displayName ?? key}
          </option>
        ))}
      </select>
    </div>
  );
}

/// The dreaming page (§5): one source project's strategy, manual run,
/// status and the door into the continuous dream session. No badges, no
/// system notifications — dream/changed only refreshes these facts.
export function DreamingPage() {
  useT();
  const target = useDreamTarget();
  const projects = useSessions(s => s.projects.value);
  const projectKeys = projects?.map(p => p.key) ?? [];
  const [error, setError] = useState<string | null>(null);
  return (
    <div className="scroll min-h-0 flex-1 px-6 pb-10">
      <div className="mx-auto w-full max-w-[680px]">
        <h1 className="text-xl font-semibold text-ink">{t('做梦')}</h1>
        {target.kind === 'none' && (
          <EmptyState
            title={t('还没有项目')}
            action={
              <Button variant="primary" onClick={() => pickProject().catch(e => setError(describeError(e)))}>
                {t('选择项目目录')}
              </Button>
            }
          >
            {t('做梦属于一个项目。选择项目目录后，发第一条消息时创建项目。')}
          </EmptyState>
        )}
        {error && <ErrorText className="mt-2">{error}</ErrorText>}
        {target.kind === 'draft' && (
          <EmptyState title={t('这个项目还没有开始')}>
            {t('草稿目录还不存在项目：先发第一条消息创建会话，做梦才能为它工作。')}
          </EmptyState>
        )}
        {projectKeys.length > 1 && (
          <ProjectPicker projectKeys={projectKeys} currentKey={target.kind === 'project' ? target.projectKey : undefined} />
        )}
        {/* key=projectKey: the per-project UI state (the confirmed
            branch choice, errors, busy flags) is per component instance
            — React would otherwise REUSE the same instance across a
            project switch, leaking one project's choices into the next. */}
        {target.kind === 'project' && <ProjectDreaming key={target.projectKey} projectKey={target.projectKey} />}
      </div>
    </div>
  );
}

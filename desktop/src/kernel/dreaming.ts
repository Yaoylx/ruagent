// Dreaming (plan §5): the source-project selection of the dreaming page,
// the `dream/*` requests and the `dream/changed` refresh. Pure helpers
// take plain inputs so the target/branch logic is unit-tested without
// the store; the actions drive the production stores exactly like the
// page does.
import type { DreamRunAdmission } from '../protocol/generated/DreamRunAdmission';
import type { DreamStrategyWire } from '../protocol/generated/DreamStrategyWire';
import { useSessions } from '../store/sessions';
import { describeError, request } from './client';
import { t } from '../l10n/t';

/// Which project the dreaming page operates on (§5): an explicitly
/// selected session or registered draft project wins; a draft folder that
/// is not a project yet cannot dream — its first message creates the
/// project; a dream session returns to the source project it was opened
/// from; the page's own picker follows; one lone project is used without
/// picking; several projects demand an in-page choice.
export type DreamTarget =
  | { kind: 'project'; projectKey: string }
  | { kind: 'pick'; projectKeys: string[] }
  | { kind: 'draft' }
  | { kind: 'none' };

export function resolveDreamTarget(input: {
  selection: { kind: 'none' } | { kind: 'new'; projectKey: string } | { kind: 'session'; projectKey: string };
  registeredKeys: string[];
  dreamingKey?: string;
  dreamSourceKey?: string;
  manualKey?: string;
}): DreamTarget {
  const { selection, registeredKeys, dreamingKey, dreamSourceKey, manualKey } = input;
  const registered = (key: string) => registeredKeys.includes(key);
  // The in-page picker is the most recent EXPLICIT choice and wins over
  // everything else for the rest of this page visit — otherwise picking
  // once would make the picker useless for switching. Its lifetime is
  // the visit itself (see the subscription below): navigation outside
  // the page clears it, so a re-entry follows what is selected THEN,
  // never the stale pick of an earlier visit.
  if (manualKey && registered(manualKey)) return { kind: 'project', projectKey: manualKey };
  if (selection.kind === 'session' && selection.projectKey === dreamingKey && dreamSourceKey && registered(dreamSourceKey)) {
    // Looking at the dream session itself: the page belongs to the
    // source project it was opened from.
    return { kind: 'project', projectKey: dreamSourceKey };
  }
  if ((selection.kind === 'session' || selection.kind === 'new') && selection.projectKey !== dreamingKey) {
    if (registered(selection.projectKey)) return { kind: 'project', projectKey: selection.projectKey };
    // A draft folder: dreaming needs a project, which its first message
    // creates.
    return { kind: 'draft' };
  }
  if (registeredKeys.length === 1) return { kind: 'project', projectKey: registeredKeys[0]! };
  if (registeredKeys.length === 0) return { kind: 'none' };
  return { kind: 'pick', projectKeys: registeredKeys };
}

/// The B radio's three states (§5, §7.6): unselectable for a non-Git
/// project (no candidates at all), preselectable when exactly one remote
/// HEAD or exactly one candidate exists, otherwise the dropdown with no
/// preselection — the user must pick the branch before B can be chosen.
export type DreamBranchState =
  | { kind: 'unavailable' }
  /// A Git repository with no branches at all: B is disabled with the
  /// reason, distinct from a non-Git project.
  | { kind: 'empty' }
  | { kind: 'reliable'; ref: string; candidates: string[] }
  | { kind: 'unreliable'; candidates: string[] };

export function dreamBranchState(status: {
  branchCandidates?: { candidates: string[]; reliable: boolean };
  branch?: string;
}): DreamBranchState {
  const candidates = status.branchCandidates;
  if (!candidates) return { kind: 'unavailable' };
  if (candidates.candidates.length === 0) return { kind: 'empty' };
  if (candidates.reliable) return { kind: 'reliable', ref: status.branch ?? candidates.candidates[0]!, candidates: candidates.candidates };
  return { kind: 'unreliable', candidates: candidates.candidates };
}

/// The strategy radiogroup (§5): three mutually exclusive options. An
/// unconfigured project checks 关闭 with the 建议选 A hint; B carries the
/// bound or preselected branch name when one exists, and is disabled
/// with the reason for a non-Git project.
export type DreamStrategyOption = {
  value: DreamStrategyWire;
  label: string;
  /// B不可靠 / 不可选时的禁用原因（title）；undefined 表示可选。
  disabledReason?: string;
};

export function dreamStrategyOptions(status: {
  configured: boolean;
  strategy: DreamStrategyWire;
  branch?: string;
  branchCandidates?: { candidates: string[]; reliable: boolean };
  /// The branch confirmed in the dropdown this visit: the label must
  /// name exactly the branch a click on B would bind, never the
  /// preselection of some other state.
  chosenBranch?: string;
}): { checked: DreamStrategyWire; options: DreamStrategyOption[] } {
  const branch = dreamBranchState(status);
  const short = (ref: string) => ref.replace(/^refs\/heads\//, '');
  const checked: DreamStrategyWire = status.configured ? status.strategy : 'off';
  const effective =
    status.chosenBranch ??
    (status.strategy === 'notes_and_branch' ? status.branch : undefined) ??
    (branch.kind === 'reliable' ? branch.ref : undefined);
  const bLabel = effective
    ? t("B 随手记或 {{v0}} 有新提交时", { v0: short(effective) })
    : t('B 随手记或绑定的分支有新提交时');
  return {
    checked,
    options: [
      { value: 'off', label: status.configured ? t('关闭') : t('关闭（尚未设置，建议选 A）') },
      { value: 'notes', label: t('A 随手记有变化时') },
      {
        value: 'notes_and_branch',
        label: bLabel,
        disabledReason:
          branch.kind === 'unavailable'
            ? t('这个项目不是 Git 仓库，没有可绑定的分支')
            : branch.kind === 'empty'
              ? t('仓库还没有任何分支，没有可绑定的分支')
              : undefined,
      },
    ],
  };
}

// Replies of `dream/status` race each other (an in-flight initial pull
// vs the refresh `dream/configure` or `dream/changed` started): only the
// NEWEST request per project may write the store — a stale reply must
// never paint an already-effective strategy back to 关闭.
const dreamStatusSeq = new Map<string, number>();

export async function loadDreamStatus(projectKey: string): Promise<void> {
  const seq = (dreamStatusSeq.get(projectKey) ?? 0) + 1;
  dreamStatusSeq.set(projectKey, seq);
  useSessions.setState(state => ({
    dreamStatuses: { ...state.dreamStatuses, [projectKey]: { ...state.dreamStatuses[projectKey], loading: true } },
  }));
  const stale = () => dreamStatusSeq.get(projectKey) !== seq;
  try {
    const value = await request('dream/status', { projectKey });
    if (stale()) return;
    useSessions.setState(state => ({
      dreamingProject: value.dreamingProject ?? state.dreamingProject,
      dreamStatuses: { ...state.dreamStatuses, [projectKey]: { value, loading: false } },
    }));
  } catch (error) {
    if (stale()) return;
    useSessions.setState(state => ({
      dreamStatuses: {
        ...state.dreamStatuses,
        [projectKey]: { ...state.dreamStatuses[projectKey], loading: false, error: describeError(error) },
      },
    }));
  }
}

export async function configureDream(projectKey: string, strategy: DreamStrategyWire, branch?: string): Promise<void> {
  await request('dream/configure', { projectKey, strategy, ...(branch ? { branch } : {}) });
  await loadDreamStatus(projectKey);
}

/// One click, one request (§5): no confirmation dialog, no client-side
/// suppression — the daemon answers `started` or `queued` and the page
/// words the outcome.
export async function runDream(projectKey: string): Promise<DreamRunAdmission> {
  const result = await request('dream/run', { projectKey });
  void loadDreamStatus(projectKey);
  return result.result;
}

/// `dream/changed` only refreshes the facts (§5): never a notification.
/// The refresh triggers when the page ever loaded this project's status
/// — including a first load still in flight, whose older reply the
/// sequence guard would otherwise let land last.
export async function onDreamChanged(projectKey: string): Promise<void> {
  const entry = useSessions.getState().dreamStatuses[projectKey];
  if (entry) void loadDreamStatus(projectKey);
}

/// `dreamTargetKey` is the explicit choice of the CURRENT dreaming-page
/// visit and nothing more: the moment the user leaves the page — for
/// settings, a session or a draft — the pick stops deciding anything,
/// so the next entry resolves from whatever is selected THEN. An
/// explicitly opened ordinary session or draft can never end up with
/// the operations of a project the user picked in an earlier visit.
useSessions.subscribe(state => {
  if (state.view !== 'dreaming' && state.dreamTargetKey !== undefined) {
    useSessions.setState({ dreamTargetKey: undefined });
  }
});

/// The store reduced to the target decision's plain inputs (shared by
/// the page and `viewDreamSession`, which must never open the session
/// of a target the user has already navigated away from).
export function dreamTargetOf(state: {
  selection: { kind: string; projectKey?: string };
  projects: { value?: { key: string }[] };
  dreamingProject?: { key: string };
  dreamSourceProjectKey?: string;
  dreamTargetKey?: string;
}): DreamTarget {
  return resolveDreamTarget({
    selection:
      state.selection.kind === 'new'
        ? { kind: 'new', projectKey: state.selection.projectKey! }
        : state.selection.kind === 'session'
          ? { kind: 'session', projectKey: state.selection.projectKey! }
          : { kind: 'none' },
    registeredKeys: (state.projects.value ?? []).map(p => p.key),
    dreamingKey: state.dreamingProject?.key,
    dreamSourceKey: state.dreamSourceProjectKey,
    manualKey: state.dreamTargetKey,
  });
}

import { useSessions } from '../../store/sessions';
import { t, useT } from '../../l10n/t';

/// The draft-only isolation toggle. It lives with the model pick in the
/// pre-first-message composer: once the session exists its location is
/// permanent, so there is no toggle on live sessions.
export function DraftIsolationToggle({ projectKey }: { projectKey: string }) {
  useT();
  const isolation = useSessions(s =>
    s.selection.kind === 'new' && s.selection.projectKey === projectKey ? s.selection.isolation : undefined,
  );
  const isGit = useSessions(s => s.projects.value?.find(p => p.key === projectKey)?.isGit);
  // Non-git projects cannot create isolated sessions; the toggle stays
  // hidden rather than offering a creation the kernel will refuse.
  if (isGit === false) return null;
  const on = isolation === 'worktree';
  return (
    <button
      type="button"
      role="switch"
      aria-checked={on}
      aria-label={t("隔离检出")}
      title={
        on
          ? t("新会话在托管的 worktree 中运行（ruagent/ 分支）：从主目录当前 HEAD 的已提交内容开始，以项目根为根，未提交的改动不会带过去")
          : t("开启后新会话在托管的 worktree 中运行：从主目录当前 HEAD 的已提交内容开始，未提交的改动不会带过去")
      }
      onClick={() =>
        useSessions.setState(state =>
          state.selection.kind === 'new'
            ? { selection: { ...state.selection, isolation: on ? undefined : 'worktree' } }
            : {},
        )
      }
      className={
        on
          ? 'flex h-7 items-center gap-1 rounded-2xs bg-accent/15 px-2 text-xs text-accent'
          : 'flex h-7 items-center gap-1 rounded-2xs px-2 text-xs text-ink-3 hover:text-ink'
      }
    >
      {on ? t("隔离检出：开") : t("隔离检出")}
    </button>
  );
}

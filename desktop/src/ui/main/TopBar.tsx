import { GitFork, PanelRight } from 'lucide-react';
import * as DropdownMenu from '@radix-ui/react-dropdown-menu';
import { useState } from 'react';
import { forkSession, rename } from '../../kernel/actions';
import { describeError } from '../../kernel/client';
import { ContextCapsule } from '../inspector/ContextBudget';
import { usePrefs } from '../../store/prefs';
import { projectByKey, useSessions } from '../../store/sessions';
import { cx, ErrorText, IconButton } from '../common/ui';
import { CloseSessionButton } from './CloseSession';
import { t, useT } from '../../l10n/t';

function Title({ projectKey, sessionId, title }: { projectKey: string; sessionId: string; title: string }) {
  useT();
  const [editing, setEditing] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const save = async () => {
    if (editing === null) return;
    const next = editing.trim();
    if (!next || next === title) {
      setEditing(null);
      return;
    }
    setBusy(true);
    try {
      await rename(projectKey, sessionId, next);
      setEditing(null);
      setError(null);
    } catch (e) {
      setError(describeError(e));
    } finally {
      setBusy(false);
    }
  };
  if (editing !== null) {
    return (
      <div className="flex min-w-0 items-center gap-2">
        <input
          autoFocus
          value={editing}
          disabled={busy}
          onChange={e => setEditing(e.target.value)}
          onBlur={() => void save()}
          onKeyDown={e => {
            if (e.key === 'Enter' && !e.nativeEvent.isComposing) void save();
            if (e.key === 'Escape') setEditing(null);
          }}
          className="selectable h-7 w-72 rounded-xs bg-tile-hover px-2 text-sm text-ink outline-none"
        />
        {error && <ErrorText className="truncate text-xs">{error}</ErrorText>}
      </div>
    );
  }
  return (
    <button
      type="button"
      className="min-w-0 truncate rounded-xs px-1.5 py-0.5 text-sm font-medium text-ink hover:bg-tile-hover"
      title={t("点击改名")}
      onClick={() => setEditing(title)}
    >
      {title || t("未命名会话")}
    </button>
  );
}

/// Tail-fork of the session at its current end. The plain fork's child
/// runs in the PROJECT MAIN DIRECTORY — for a main-directory source that
/// is the same directory, for an isolated source the child leaves the
/// checkout (both share one working tree with the rest of the project;
/// they are not isolated from each other's on-disk effects). The
/// isolated variant forks into a fresh managed checkout from the current
/// branch tip; only committed content travels. Non-git projects cannot
/// fork isolated — the entry is disabled with the reason.
function ForkMenu({ projectKey, sessionId }: { projectKey: string; sessionId: string }) {
  useT();
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const summary = useSessions(s => s.sessions[projectKey]?.value?.find(x => x.id === sessionId));
  const isGit = useSessions(s => projectByKey(s, projectKey)?.isGit) ?? false;
  const isolatedSource = !!summary?.isolation;
  const run = async (isolation?: 'worktree') => {
    setBusy(true);
    setError(null);
    try {
      await forkSession(projectKey, sessionId, isolation);
    } catch (cause) {
      setError(cause instanceof Error ? cause.message : String(cause));
    } finally {
      setBusy(false);
    }
  };
  return (
    <span className="flex items-center">
      <DropdownMenu.Root>
        <DropdownMenu.Trigger asChild>
          <button
            type="button"
            aria-label={t("分叉会话")}
            disabled={busy}
            className="flex h-7 items-center gap-1.5 rounded-sm px-2 text-xs text-ink-3 hover:bg-tile-hover hover:text-ink disabled:opacity-50"
          >
            <GitFork size={13} />
            {t("分叉")}
          </button>
        </DropdownMenu.Trigger>
        <DropdownMenu.Portal>
          <DropdownMenu.Content align="end" sideOffset={4} className="z-50 min-w-56 rounded-sm border border-line bg-raised p-1 shadow-raised">
            <DropdownMenu.Item
              className="cursor-pointer rounded-2xs px-2 py-1.5 text-sm text-ink outline-none data-highlighted:bg-tile-hover"
              onSelect={() => void run()}
            >
              <div>{t("分叉到项目主目录")}</div>
              <div className="text-2xs text-ink-3">
                {isolatedSource
                  ? t("子会话离开隔离检出，在项目主目录继续；与项目共用一个工作区")
                  : t("子会话在同一目录继续；两个会话共用一个工作区")}
              </div>
            </DropdownMenu.Item>
            <DropdownMenu.Item
              disabled={!isGit}
              className="cursor-pointer rounded-2xs px-2 py-1.5 text-sm text-ink outline-none data-highlighted:bg-tile-hover data-disabled:cursor-default data-disabled:opacity-50"
              onSelect={() => void run('worktree')}
            >
              <div>{t("分叉到隔离检出")}</div>
              <div className="text-2xs text-ink-3">
                {isGit
                  ? isolatedSource
                    ? t("新建托管 worktree，从当前分支 tip 的已提交内容开始，未提交的改动不会带过去")
                    : t("新建托管 worktree，从主目录当前 HEAD 的已提交内容开始，未提交的改动不会带过去")
                  : t("需要 Git 仓库")}
              </div>
            </DropdownMenu.Item>
          </DropdownMenu.Content>
        </DropdownMenu.Portal>
      </DropdownMenu.Root>
      {error && (
        <span className="max-w-56 truncate text-2xs text-error" title={error}>
          {error}
        </span>
      )}
    </span>
  );
}

export function TopBar({ projectKey, sessionId }: { projectKey: string; sessionId: string }) {
  useT();
  const summary = useSessions(s => s.sessions[projectKey]?.value?.find(x => x.id === sessionId));
  const tl = useSessions(s => s.timelines[sessionId]);
  const inspectorOpen = usePrefs(s => s.inspectorOpen);
  const owner = summary?.owner;
  const hosted = !!tl?.attached;
  const ownerText = hosted
    ? t("本应用")
    : owner?.kind === 'process'
      ? t("终端 pid {{v0}}（只读）", { v0: owner.pid })
      : owner?.kind === 'otherHost'
        ? t("主机 {{v0}}（只读）", { v0: owner.hostname })
        : null;
  return (
    <header data-tauri-drag-region className="flex h-[var(--ds-toolbar-height)] shrink-0 items-center gap-2 px-3">
      {/* The title takes the free width and truncates only when it must. */}
      <div data-tauri-drag-region className="flex min-w-0 flex-1 items-center gap-2">
        <Title projectKey={projectKey} sessionId={sessionId} title={summary?.title ?? ''} />
        {ownerText && (
          <span className="shrink-0 text-xs text-ink-4" title={hosted ? t("内核 pid {{v0}}", { v0: tl?.hostPid }) : undefined}>
            {ownerText}
          </span>
        )}
      </div>
      {hosted && tl?.context && <ContextCapsule status={tl.context} />}
      {hosted && tl?.checkout && (
        <span className="shrink-0 rounded-2xs bg-tile px-1.5 py-0.5 text-2xs text-ink-3" title={tl.checkout.path ? t("隔离检出 {{v0}}", { v0: tl.checkout.path }) : t("隔离检出，分支 {{v0}}", { v0: tl.checkout.branch })}>
          {tl.checkout.branch}
        </span>
      )}
      {hosted && <ForkMenu projectKey={projectKey} sessionId={sessionId} />}
      {hosted && <CloseSessionButton sessionId={sessionId} />}
      <IconButton
        label={inspectorOpen ? t("收起检查器") : t("打开检查器")}
        onClick={() => usePrefs.setState({ inspectorOpen: !inspectorOpen })}
        className={cx(inspectorOpen && 'text-ink')}
      >
        <PanelRight size={16} />
      </IconButton>
    </header>
  );
}

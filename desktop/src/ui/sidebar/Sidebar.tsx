import { ChevronRight, FolderPlus, Moon, PanelLeft, Settings, SquarePen } from 'lucide-react';
import { useState } from 'react';
import { describeError } from '../../kernel/client';
import { newSession } from '../../kernel/sync';
import { pickProject } from '../../kernel/actions';
import { toggleProject, usePrefs } from '../../store/prefs';
import { useSessions } from '../../store/sessions';
import { kernelRunning, useConnection } from '../../store/connections';
import { Button, cx, ErrorText, IconButton } from '../common/ui';
import { SessionRow } from './SessionRow';
import { t, useT } from '../../l10n/t';

function NewProjectButton({ onError }: { onError: (message: string | null) => void }) {
  useT();
  const ready = useConnection(kernelRunning);
  return (
    <IconButton
      label={t("添加项目目录")}
      disabled={!ready}
      onClick={() => {
        onError(null);
        pickProject().catch(error => onError(describeError(error)));
      }}
    >
      <FolderPlus size={15} />
    </IconButton>
  );
}

function ProjectGroup({ projectKey, name, root, count }: { projectKey: string; name: string; root: string; count: number | null }) {
  useT();
  const ready = useConnection(kernelRunning);
  const collapsed = usePrefs(s => s.collapsedProjects.includes(projectKey));
  const narrow = usePrefs(s => s.sidebarNarrow);
  const list = useSessions(s => s.sessions[projectKey]);
  const selection = useSessions(s => s.selection);
  const drafting = selection.kind === 'new' && selection.projectKey === projectKey;
  return (
    <div className="mb-1.5">
      <div className="group flex h-7 items-center gap-1 rounded-sm pe-1 ps-1.5 text-sm text-ink-3 hover:bg-tile">
        <button
          type="button"
          className="flex min-w-0 flex-1 items-center gap-1 text-start"
          onClick={() => toggleProject(projectKey)}
          title={narrow ? `${name} · ${root}` : root}
        >
          <ChevronRight size={13} className={cx('shrink-0 transition-transform', !collapsed ? 'rotate-90' : '')} />
          <span className="truncate font-medium text-ink-2">{name}</span>
          {!narrow && count !== null && <span className="text-xs text-ink-4">{count}</span>}
        </button>
        {!narrow && (
          <IconButton
            label={t("在 {{v0}} 中新建会话", { v0: name })}
            disabled={!ready}
            className="size-6 opacity-0 group-hover:opacity-100 focus-visible:opacity-100"
            onClick={() => useSessions.setState({ selection: { kind: 'new', projectKey, root }, view: 'main', createError: null })}
          >
            <SquarePen size={13} />
          </IconButton>
        )}
      </div>
      {!collapsed && (
        <div className="mt-0.5 flex flex-col gap-px">
          {drafting && !narrow && (
            <div className="flex h-7 items-center rounded-sm bg-tile-active ps-7 text-sm text-ink">
              {t("新会话")}
            </div>
          )}
          {list?.error && !narrow && <ErrorText className="px-7 py-1 text-xs">{t("会话列表读取失败：")}{list.error}</ErrorText>}
          {list?.loading && !list.value && <div className={cx('skeleton my-1 h-4', narrow ? 'mx-2' : 'mx-7')} />}
          {list?.value?.map(session => <SessionRow key={session.id} projectKey={projectKey} session={session} />)}
          {list?.value?.length === 0 && !drafting && !narrow && <div className="px-7 py-1 text-xs text-ink-4">{t("还没有会话")}</div>}
          {count === null && !drafting && !narrow && <div className="px-7 py-1 text-xs text-ink-4">{t("还没有会话，发第一条消息时创建")}</div>}
        </div>
      )}
    </div>
  );
}

export function Sidebar() {
  useT();
  const ready = useConnection(kernelRunning);
  const projects = useSessions(s => s.projects);
  const drafts = useSessions(s => s.drafts);
  const view = useSessions(s => s.view);
  const narrow = usePrefs(s => s.sidebarNarrow);
  const [error, setError] = useState<string | null>(null);
  const empty = projects.value?.length === 0 && drafts.length === 0;
  return (
    <aside className={cx('flex h-full shrink-0 flex-col bg-sidebar', narrow ? 'w-[calc(var(--ds-sidebar-width)/2)]' : 'w-[var(--ds-sidebar-width)]')}>
      <div data-tauri-drag-region className="flex h-[var(--ds-toolbar-height)] shrink-0 items-center justify-end gap-0.5 pe-2 ps-[var(--ds-traffic-lights)]">
        {!narrow && <NewProjectButton onError={setError} />}
        {!narrow && (
          <IconButton label={t("新会话 (⌘N)")} disabled={!ready} onClick={newSession}>
            <SquarePen size={15} />
          </IconButton>
        )}
        <IconButton
          label={narrow ? t("展开侧栏") : t("收起侧栏")}
          onClick={() => usePrefs.setState({ sidebarNarrow: !narrow })}
          className={cx(narrow && 'text-ink')}
        >
          <PanelLeft size={15} />
        </IconButton>
      </div>
      <div className={cx('scroll min-h-0 flex-1 pb-2', narrow ? 'px-1' : 'px-2')}>
        {error && !narrow && <ErrorText className="px-2 pb-2 text-xs">{error}</ErrorText>}
        {projects.error && !narrow && <ErrorText className="px-2 pb-2 text-xs">{t("项目列表读取失败：")}{projects.error}</ErrorText>}
        {projects.loading && !projects.value && (
          <div className="flex flex-col gap-2 px-2 pt-1">
            {[0, 1, 2].map(i => (
              <div key={i} className="skeleton h-5" />
            ))}
          </div>
        )}
        {empty && !narrow && (
          <div className="px-3 pt-6 text-sm leading-body text-ink-3">
            {t("还没有项目。选择一个项目目录，第一条消息会在那里创建会话。")}
            <Button className="mt-3" disabled={!ready} onClick={() => pickProject().catch(e => setError(describeError(e)))}>
              <FolderPlus size={14} />
              {t("选择项目目录")}
            </Button>
          </div>
        )}
        {drafts.map(draft => (
          <ProjectGroup key={draft.key} projectKey={draft.key} name={draft.displayName} root={draft.root} count={null} />
        ))}
        {projects.value?.map(project => (
          <ProjectGroup
            key={project.key}
            projectKey={project.key}
            name={project.displayName}
            root={project.root ?? ''}
            count={project.sessionCount}
          />
        ))}
      </div>
      <div className="shrink-0 px-2 pb-2">
        {/* 做梦 sits directly above 设置 as its peer (§5) — no badge, no
            notification; the page pulls dream/status itself. */}
        <button
          type="button"
          onClick={() => useSessions.setState({ view: view === 'dreaming' ? 'main' : 'dreaming' })}
          title={t("做梦")}
          disabled={!ready}
          className={cx(
            'flex h-8 w-full items-center gap-2 rounded-sm px-2 text-sm text-ink-2 hover:bg-tile-hover hover:text-ink',
            view === 'dreaming' && 'bg-tile-active text-ink',
          )}
        >
          <Moon size={15} />
          {t("做梦")}
        </button>
        <button
          type="button"
          onClick={() => useSessions.setState({ view: view === 'settings' ? 'main' : 'settings' })}
          title={t("设置")}
          className={cx(
            'flex h-8 w-full items-center gap-2 rounded-sm px-2 text-sm text-ink-2 hover:bg-tile-hover hover:text-ink',
            view === 'settings' && 'bg-tile-active text-ink',
          )}
        >
          <Settings size={15} />
          {t("设置")}
        </button>
      </div>
    </aside>
  );
}

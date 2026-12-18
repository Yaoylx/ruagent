import * as Tabs from '@radix-ui/react-tabs';
import { setInspector, useInspector, type InspectorTab } from '../../store/inspector';
import { useSessions } from '../../store/sessions';
import { EmptyState } from '../common/ui';
import { ContextTab } from './ContextTab';
import { MemoryTab } from './MemoryTab';
import { PlansTab } from './PlansTab';
import { WorkersTab } from './WorkersTab';
import { t, useT } from '../../l10n/t';

// Labels are the Chinese source keys; t() resolves them at render time.
const TABS: { value: InspectorTab; label: string }[] = [
  { value: 'workers', label: 'Workers' },
  { value: 'plans', label: "计划" },
  { value: 'context', label: "上下文与待办" },
  { value: 'memory', label: "记忆" },
];

/// The right panel; it opens only when the user asks (the toggle or a
/// delegation card), and each session keeps its tab and task.
export function Inspector() {
  useT();
  const selection = useSessions(s => s.selection);
  const view = useSessions(s => s.view);
  const sessionId = selection.kind === 'session' ? selection.sessionId : null;
  const tab = useInspector(s => (sessionId ? (s.bySession[sessionId]?.tab ?? 'workers') : 'workers'));
  if (view !== 'main') return null;
  return (
    <aside className="flex h-full w-[var(--ds-inspector-width)] shrink-0 flex-col border-s border-line bg-panel">
      {sessionId && selection.kind === 'session' ? (
        <Tabs.Root
          value={tab}
          onValueChange={value => setInspector(sessionId, { tab: value as InspectorTab })}
          className="flex min-h-0 flex-1 flex-col"
        >
          <Tabs.List data-tauri-drag-region className="flex h-[var(--ds-toolbar-height)] shrink-0 items-center gap-1 px-3">
            {TABS.map(item => (
              <Tabs.Trigger
                key={item.value}
                value={item.value}
                className="h-7 rounded-xs px-2.5 text-sm text-ink-3 hover:text-ink data-[state=active]:bg-tile-active data-[state=active]:text-ink"
              >
                {t(item.label)}
              </Tabs.Trigger>
            ))}
          </Tabs.List>
          <Tabs.Content value="workers" className="min-h-0 flex-1 focus:outline-none">
            <WorkersTab projectKey={selection.projectKey} sessionId={sessionId} />
          </Tabs.Content>
          <Tabs.Content value="plans" className="min-h-0 flex-1 focus:outline-none">
            <PlansTab projectKey={selection.projectKey} sessionId={sessionId} />
          </Tabs.Content>
          <Tabs.Content value="context" className="min-h-0 flex-1 focus:outline-none">
            <ContextTab sessionId={sessionId} />
          </Tabs.Content>
          <Tabs.Content value="memory" className="min-h-0 flex-1 focus:outline-none">
            <MemoryTab sessionId={sessionId} />
          </Tabs.Content>
        </Tabs.Root>
      ) : (
        <>
          <div data-tauri-drag-region className="h-[var(--ds-toolbar-height)] shrink-0" />
          <EmptyState title={t("没有选中会话")}>{t("检查器显示当前会话的 worker、计划、上下文和记忆。")}</EmptyState>
        </>
      )}
    </aside>
  );
}


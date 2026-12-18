import { FolderOpen } from 'lucide-react';
import { useEffect, useRef, useState } from 'react';
import { pickProject } from '../../kernel/actions';
import { describeError } from '../../kernel/client';
import { useContextPageOpen } from '../../store/context-page-open';
import { kernelRunning, useConnection } from '../../store/connections';
import { connected } from '../../kernel/sync';
import { projectByKey, useSessions } from '../../store/sessions';
import { Composer } from '../composer/Composer';
import { ContextPage } from '../context/ContextPage';
import { Button, EmptyState, ErrorText, Spinner } from '../common/ui';
import { DreamingPage } from '../dreaming/DreamingPage';
import { Settings } from '../settings/Settings';
import { ServicePanel } from '../settings/Service';
import { Transcript } from '../transcript/Transcript';
import { ConfigError } from './ConfigError';
import { SharkBackdrop, SharkPlate } from './SharkBackdrop';
import { TopBar } from './TopBar';
import { DeleteNotices, ErrorBanners } from './Banners';
import { t, useT } from '../../l10n/t';

function DragBar() {
  useT();
  return <div data-tauri-drag-region className="h-[var(--ds-toolbar-height)] shrink-0" />;
}

function Nothing() {
  useT();
  const hasProjects = useSessions(s => (s.projects.value?.length ?? 0) + s.drafts.length > 0);
  const loading = useSessions(s => s.projects.loading && !s.projects.value);
  const [error, setError] = useState<string | null>(null);
  if (loading) {
    return (
      <div className="flex flex-1 items-center justify-center">
        <div className="relative px-4 py-3">
          <SharkPlate />
          <Spinner label={t("读取项目")} />
        </div>
      </div>
    );
  }
  return (
    <div className="flex flex-1 flex-col items-center justify-center">
      <div className="relative flex flex-col items-center">
        <SharkPlate />
        {hasProjects ? (
          <EmptyState title={t("选择一个会话")}>{t("从左侧打开会话，或用 ⌘N 新建。")}</EmptyState>
        ) : (
          <EmptyState
            title={t("选择项目目录开始")}
            action={
              <Button variant="primary" onClick={() => pickProject().catch(e => setError(describeError(e)))}>
                <FolderOpen size={14} />
                {t("选择项目目录")}
              </Button>
            }
          >
            {t("会话属于一个项目目录（git 仓库按仓库根目录归组）。选好目录后，发第一条消息时才创建会话。")}
          </EmptyState>
        )}
        {error && <ErrorText className="mt-2">{error}</ErrorText>}
      </div>
    </div>
  );
}

function NewSession({ projectKey, root }: { projectKey: string; root: string }) {
  useT();
  const config = useSessions(s => s.configs[root]);
  const createError = useSessions(s => (s.createError?.root === root ? s.createError.message : null));
  const name = useSessions(
    s => s.projects.value?.find(p => p.key === projectKey)?.displayName ?? s.drafts.find(d => d.key === projectKey)?.displayName,
  );
  const loadError = config?.value?.error;
  return (
    <>
      <DragBar />
      <div className="scroll flex min-h-0 flex-1 flex-col items-center justify-center px-6">
        <div className="w-full max-w-[var(--ds-column)]">
          <div className="relative w-fit max-w-full">
            <SharkPlate />
            <div className="text-xl font-semibold text-ink">{t("在 {{v0}} 中开始", { v0: name ?? root })}</div>
            <div className="selectable mt-1 font-mono text-xs text-ink-4">{root}</div>
            <div className="mt-3 text-sm leading-body text-ink-3">
              {t("第一条消息会创建会话。默认模型 {{v0}}，默认 worker {{v1}}。", { v0: config?.value?.effective?.model ?? '…', v1: config?.value?.effective ? (config.value.effective.defaultWorker ?? t('未配置')) : '…' })}
            </div>
            {config?.error && <ErrorText className="mt-3">{t("读取配置失败：{{v0}}", { v0: config.error })}</ErrorText>}
          </div>
          {(createError || loadError) && (
            <div className="relative mt-5">
              <SharkPlate />
              <ConfigError message={createError ?? loadError ?? ''} config={config?.value} />
            </div>
          )}
        </div>
      </div>
      <Composer projectKey={projectKey} sessionId={null} root={root} />
    </>
  );
}

/// The context projection overlays the session without unmounting it:
/// Transcript and Composer stay mounted (and inert) underneath, so the
/// composer draft, its undo-restored text and the transcript scroll
/// position are the same after closing. Opening/closing must not remount
/// anything — no key derives from the overlay state.
function SessionView({ projectKey, sessionId }: { projectKey: string; sessionId: string }) {
  useT();
  const root = useSessions(s => projectByKey(s, projectKey)?.root ?? '');
  const contextOpen = useContextPageOpen(s => s.open[sessionId] === true);
  const entryRef = useRef<HTMLButtonElement | null>(null);
  // Session switches leave the overlay of the other session behind: the
  // page reads this session only, and its per-session view state dies
  // with the unmount (no cross-session leakage). The store key goes with
  // the view so nothing resurrects on return.
  useEffect(() => {
    return () => useContextPageOpen.getState().closeSession(sessionId);
  }, [sessionId]);
  const close = () => useContextPageOpen.getState().setOpen(sessionId, false);
  // Focus returns to the composer's context entry when the overlay lifts:
  // as an effect it runs AFTER the inert attribute is gone — a synchronous
  // focus call during the close click would no-op inside the inert subtree.
  const wasOpen = useRef(false);
  useEffect(() => {
    if (wasOpen.current && !contextOpen) entryRef.current?.focus();
    wasOpen.current = contextOpen;
  }, [contextOpen]);
  return (
    <>
      {/* The TopBar stays outside both the inert region and the overlay:
          it remains visible and interactive while the page is open
          (plan §0.1/§3). The overlay only covers the shared positioning
          parent of Transcript and Composer. */}
      <TopBar projectKey={projectKey} sessionId={sessionId} />
      <div className="relative flex min-h-0 flex-1 flex-col">
        <div inert={contextOpen} className="flex min-h-0 flex-1 flex-col">
          <Transcript key={sessionId} projectKey={projectKey} sessionId={sessionId} />
          <Composer
            projectKey={projectKey}
            sessionId={sessionId}
            root={root}
            onOpenContext={() => useContextPageOpen.getState().setOpen(sessionId, true)}
            entryRef={entryRef}
          />
        </div>
        {contextOpen && (
          <ContextPage projectKey={projectKey} sessionId={sessionId} onClose={close} />
        )}
      </div>
    </>
  );
}

export function ConnectionRestoreNotice() {
  useT();
  const restoring = useConnection(s => s.restoring);
  const restoreError = useConnection(s => s.restoreError);
  if (!restoreError) return null;
  return <div role="alert" className="shrink-0 px-4 py-3">
    <ErrorText>{t("目录恢复失败：{{v0}}", { v0: restoreError })}</ErrorText>
    <Button className="mt-2" busy={restoring} onClick={() => void connected()}>{t("重试恢复目录")}</Button>
  </div>;
}

export function Main() {
  useT();
  const ready = useConnection(kernelRunning);
  const kernel = useConnection(s => s.kernel);
  const subscribeError = useConnection(s => s.subscribeError);
  const selection = useSessions(s => s.selection);
  const view = useSessions(s => s.view);
  return (
    <main className="relative isolate flex min-w-0 flex-1 flex-col bg-bg">
      {/* One background for the screens without a session, so moving between them does not restart it. */}
      {ready && view !== 'settings' && selection.kind !== 'session' && <SharkBackdrop />}
      {view === 'settings' ? (
        <Settings />
      ) : !ready ? (
        <>
          <DragBar />
          <div className="scroll min-h-0 flex-1 p-6">
            <div className="mx-auto flex max-w-xl flex-col gap-4 py-8">
              {subscribeError && <ErrorText>{t("初始化失败：{{v0}}", { v0: subscribeError })}</ErrorText>}
              {kernel?.state === 'failed' && kernel.message !== subscribeError && <ErrorText>{kernel.message}</ErrorText>}
              {!kernel || kernel.state === 'connecting' || kernel.state === 'running' ? <Spinner label={t("正在启动并核对后台")} /> : <ServicePanel compact />}
            </div>
          </div>
        </>
      ) : view === 'dreaming' ? (
        <>
          <DragBar />
          <DreamingPage />
        </>
      ) : selection.kind === 'none' ? (
        <>
          <DragBar />
          <Nothing />
        </>
      ) : selection.kind === 'new' ? (
        <NewSession projectKey={selection.projectKey} root={selection.root} />
      ) : (
        <SessionView projectKey={selection.projectKey} sessionId={selection.sessionId} />
      )}
      {ready && <ConnectionRestoreNotice />}
      <ErrorBanners />
      <DeleteNotices />
    </main>
  );
}

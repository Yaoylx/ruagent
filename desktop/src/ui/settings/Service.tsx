import { useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { describeError, ensureConnected } from '../../kernel/client';
import { applyStatus, connected } from '../../kernel/sync';
import { PROTOCOL_VERSION } from '../../protocol/generated/protocolVersion';
import { kernelRunning, useConnection } from '../../store/connections';
import { Button, Disclosure, ErrorText, Spinner } from '../common/ui';
import { t, useT } from '../../l10n/t';

export type ServiceState = {
  platform: string;
  registration: string;
  registrationDetail: string | null;
  running: string;
  daemonPid: number | null;
  daemonVersion: string | null;
  daemonProtocolVersion: number | null;
  daemonBuildId: string | null;
  expectedBuildId: string | null;
  desktopVersion: string;
  compatibility: string;
  diagnostic: string | null;
  draining: boolean;
  managementPhase: string | null;
  managementDiagnostic: string | null;
  startupError: string | null;
  jobIdentity: string;
  managedInstance: boolean;
  instanceDiagnostic: string | null;
  launchAtLogin: boolean;
  home: string | null;
  homeConflict: string | null;
  prefsCorrupt: string | null;
  lastError: string | null;
};

type Recovery = { reason: string; label: string; command: string };

export function serviceCanReregister(state: ServiceState): boolean {
  return state.platform === 'supported' && ['ours', 'none'].includes(state.jobIdentity)
    && ['enabled', 'notRegistered', 'notFound'].includes(state.registration)
    && !state.prefsCorrupt && !state.homeConflict && !state.draining
    && (state.running === 'stopped' || (state.running === 'running' && state.managedInstance));
}

export function serviceRecovery(state: ServiceState, connectionReady = false): Recovery | null {
  const check = { label: t('重新检查'), command: 'check' };
  const owned = state.platform === 'supported' && ['ours', 'none'].includes(state.jobIdentity);
  const missingJob = state.jobIdentity === 'none' && state.running === 'stopped' && state.registration === 'enabled';
  const update = state.compatibility === 'updateRequired'
    || (state.jobIdentity === 'ours' && state.running === 'stopped' && ['notRegistered', 'notFound'].includes(state.registration))
    || missingJob;
  if (state.prefsCorrupt) return { reason: t('后台配置损坏，请在设置中修复配置。'), ...check };
  if (state.homeConflict) return { reason: state.homeConflict, ...check };
  if (['foreign', 'unknown'].includes(state.jobIdentity) && state.platform === 'supported') {
    return { reason: state.diagnostic ?? state.instanceDiagnostic ?? t('无法确认后台归属，服务管理已暂停。'), ...check };
  }
  if (state.running === 'running' && state.compatibility === 'current' && !state.draining) {
    if (connectionReady) return null;
    return { reason: state.managedInstance ? t('后台已就绪，可以恢复连接。') : t("后台已就绪，可连接使用。{{v0}}", { v0: state.instanceDiagnostic ?? t('当前实例不由本应用管理。') }), label: t('连接后台'), command: 'connect' };
  }
  if (state.registration === 'requiresApproval') {
    return { reason: t('需要在系统设置中允许 ruagent 后台运行。批准后返回，继续启动。'), label: t('打开系统设置'), command: 'service_open_login_items' };
  }
  if (state.draining) return { reason: t('后台正在收尾，请稍后重新检查。'), ...check };
  if (update) {
    if (serviceCanReregister(state)) {
      return {
        reason: missingJob ? t('后台已登记，但系统启动任务已丢失，需要重新登记修复。') : state.running === 'stopped'
          ? t('后台启动失败，需要重新登记修复签名或更新记录。')
          : t('后台需要更新，旧进程仍在运行。更新前会检查活动并请你确认。'),
        label: t('更新并启动后台…'), command: 'service_reregister',
      };
    }
    return { reason: t('后台需要更新。请通过原启动方式退出旧实例，再用当前版本启动。') + (state.instanceDiagnostic ?? ''), ...check };
  }
  if (owned && state.running === 'stopped' && ['enabled', 'notRegistered', 'notFound'].includes(state.registration)) {
    const continuation = ['firstAttempt', 'firstApprovalPending'].includes(state.managementPhase ?? '');
    return { reason: continuation ? t('系统批准已完成，继续启动后台。') : t('后台已停止。只有点击启动后才会再次运行。'), label: continuation ? t('继续启动') : t('启动后台'), command: 'service_request_start' };
  }
  return { reason: state.diagnostic ?? state.instanceDiagnostic ?? t('后台尚未就绪，请检查原启动方式或服务登记状态。'), ...check };
}

export function ServicePanel({ compact = false }: { compact?: boolean }) {
  useT();
  const kernel = useConnection(s => s.kernel);
  const ready = useConnection(kernelRunning);
  const [state, setState] = useState<ServiceState | null>(() => kernel?.state === 'blocked' ? kernel.service : null);
  const [refreshError, setRefreshError] = useState<string | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const revision = useRef(0);
  const active = useRef(false);
  const working = useRef(false);
  const refreshing = useRef<Promise<void> | null>(null);

  const refresh = () => {
    if (refreshing.current) return refreshing.current;
    const requestRevision = revision.current;
    const pending = (async () => {
      try {
        const latest = await invoke<ServiceState>('service_get_state');
        if (active.current && revision.current === requestRevision) {
          setState(latest);
          setRefreshError(null);
        }
      } catch (cause) {
        if (active.current && revision.current === requestRevision) setRefreshError(describeError(cause));
      }
    })();
    refreshing.current = pending;
    void pending.finally(() => { if (refreshing.current === pending) refreshing.current = null; });
    return pending;
  };

  useEffect(() => {
    if (kernel?.state === 'blocked' && !working.current) {
      revision.current += 1;
      setState(kernel.service);
    }
  }, [kernel]);
  useEffect(() => {
    active.current = true;
    const observe = () => { if (!working.current) void refresh(); };
    observe();
    const timer = setInterval(observe, 5000);
    window.addEventListener('focus', observe);
    return () => {
      active.current = false;
      revision.current += 1;
      clearInterval(timer);
      window.removeEventListener('focus', observe);
    };
  }, []);
  const act = async (command: string, args?: Record<string, unknown>) => {
    if (working.current) return;
    working.current = true;
    revision.current += 1;
    setBusy(command);
    setError(null);
    setNotice(null);
    try {
      if (refreshing.current) await refreshing.current;
      const result = ['check', 'connect'].includes(command) ? null : await invoke<unknown>(command, args);
      if (typeof result === 'string') setNotice(result);
      if (command !== 'service_open_login_items') {
        const latest = result && typeof result === 'object' && 'running' in result
          ? result as ServiceState : await invoke<ServiceState>('service_get_state');
        if (active.current) { setState(latest); setRefreshError(null); }
        if (['check', 'connect', 'service_request_start', 'service_request_restart', 'service_reregister'].includes(command)
          && latest.running === 'running' && latest.compatibility === 'current' && !latest.draining) {
          const status = await ensureConnected();
          if (active.current && status.kernel.state === 'blocked') setState(status.kernel.service);
          applyStatus(status);
          await connected();
        }
      }
    } catch (cause) {
      const code = (cause as { data?: { code?: string } } | null)?.data?.code;
      if (active.current && code !== 'SHELL_CANCELLED') setError(describeError(cause));
      if (code !== 'SHELL_CANCELLED') await refresh();
    } finally {
      working.current = false;
      if (active.current) setBusy(null);
    }
  };

  if (!state) return <div className="flex flex-col gap-3">
    {refreshError ? <><ErrorText>{t("读取后台服务状态失败：{{v0}}", { v0: refreshError })}</ErrorText><Button onClick={() => void refresh()}>{t("重试")}</Button></> : <Spinner label={t("正在核对后台")} />}
  </div>;

  const recovery = serviceRecovery(state, !compact && ready);
  const connectionError = kernel?.state === 'blocked' ? kernel.message : null;
  const short = (build: string | null) => build ? build.slice(0, 8) : t('无标识');
  const details = [state.diagnostic, state.registrationDetail, state.instanceDiagnostic, state.managementDiagnostic, state.startupError, state.lastError].filter(Boolean);
  const managed = state.managedInstance && !state.homeConflict && !state.prefsCorrupt;
  return <div className="flex min-w-0 flex-col gap-3 break-words p-4">
    <div className="text-base font-medium">{compact ? t('恢复后台连接') : t('后台服务')}</div>
    {connectionError && <ErrorText>{connectionError}</ErrorText>}
    <>
      {recovery && <div className="text-sm text-ink-2">{recovery.reason}</div>}
      {(state.compatibility === 'updateRequired' || !compact) && <div className="text-xs text-ink-3">
        <div>{t("桌面 {{v0}} · 构建 {{v1}} · 协议 {{v2}}", { v0: state.desktopVersion, v1: short(state.expectedBuildId), v2: PROTOCOL_VERSION })}</div>
        <div>{t("后台 {{v0}} · 构建 {{v1}} · 协议 {{v2}}", { v0: state.daemonVersion ?? t('未知'), v1: short(state.daemonBuildId), v2: state.daemonProtocolVersion ?? t('未知') })}</div>
      </div>}
      {recovery && <div><Button variant="primary" busy={busy === recovery.command} disabled={busy !== null} onClick={() => void act(recovery.command)}>{recovery.label}</Button></div>}
    </>
    {!compact && <>
      <div className="text-sm text-ink-3">{t("登记 {{v0}} · 运行 {{v1}}{{v2}}", { v0: state.registration, v1: state.running, v2: state.daemonPid ? ` · pid ${state.daemonPid}` : '' })}</div>
      <div className="flex flex-wrap gap-2">
        {state.running === 'running' && managed && <>
          <Button disabled={busy !== null} onClick={() => void act('service_request_stop')}>{t("停止后台")}</Button>
          {state.compatibility === 'current' && <Button disabled={busy !== null} onClick={() => void act('service_request_restart')}>{t("正常重启")}</Button>}
        </>}
        {state.registration === 'enabled' && serviceCanReregister(state) && recovery?.command !== 'service_reregister'
          && (state.running === 'stopped' || state.compatibility === 'current')
          && <Button disabled={busy !== null} onClick={() => void act('service_reregister')}>{t("更新并启动后台…")}</Button>}
        {state.prefsCorrupt && <Button disabled={busy !== null} onClick={() => void act('service_repair_prefs')}>{t("重置为默认设置")}</Button>}
      </div>
      <label className="flex items-center gap-2 text-sm">
        <input type="checkbox" checked={state.launchAtLogin} disabled={busy !== null || !!state.prefsCorrupt || state.platform !== 'supported' || ['unknown', 'foreign'].includes(state.jobIdentity)} onChange={event => void act('service_set_launch_at_login', { enabled: event.target.checked })} />
        {t("登录时自动启动后台（不改变当前运行状态）")}
      </label>
      {state.home && <div className="font-mono text-xs text-ink-3">{t("数据目录 {{v0}}", { v0: state.home })}</div>}
    </>}
    {details.length > 0 && <Disclosure summary={t("诊断详情")}><div className="selectable whitespace-pre-wrap text-xs text-ink-3">{[...new Set(details)].join('\n')}</div></Disclosure>}
    {refreshError && <ErrorText>{t("状态刷新失败：{{v0}}", { v0: refreshError })}</ErrorText>}
    {error && <ErrorText>{error}</ErrorText>}
    {notice && <div className="text-sm text-ink">{notice}</div>}
  </div>;
}

import { useEffect, useState, type ReactNode } from 'react';
import { loadConfig } from '../../kernel/actions';
import { request } from '../../kernel/client';
import { invoke } from '@tauri-apps/api/core';
import type { NotifyStatusResult } from '../../protocol/generated/NotifyStatusResult';
import type { KernelConfig } from '../../protocol/generated/KernelConfig';
import { kernelRunning, useConnection } from '../../store/connections';
import { useSessions } from '../../store/sessions';
import { ErrorText, Spinner } from '../common/ui';
import { setAppearancePreference, useAppearance, type AppearancePreference } from '../../appearance';
import { ConfigError, OpenConfigButton } from '../main/ConfigError';
import { Devices } from './Devices';
import { ServicePanel } from './Service';
import type { MacBannerState } from "../../protocol/generated/MacBannerState";
import { setLanguagePreference, t, useLanguage, useT, type LanguagePreference } from '../../l10n/t';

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

function Effective({ config }: { config: KernelConfig }) {
  useT();
  const effective = config.effective;
  return (
    <>
      <Section title={t("{{v0}} 的生效配置（同 ruagent config）", { v0: config.projectDisplayName })}>
        {effective ? (
          <>
            <Row label={t("配置来源")}>
              <ol className="list-decimal ps-4 font-mono text-xs">
                {effective.sources.map(source => (
                  <li key={source}>{source}</li>
                ))}
              </ol>
            </Row>
            <Row label={t("默认模型")}>{effective.model}</Row>
            <Row label={t("默认 worker")}>{effective.defaultWorker ?? t('（没有配置）')}</Row>
            <Row label="worker profile">
              {effective.workerProfiles.length === 0
                ? t("（没有配置）")
                : effective.workerProfiles.map(p => `${p.name}（${p.backend}）`).join(t("、"))}
            </Row>
            <Row label={t("模型请求超时")}>{t("{{v0}} 秒", { v0: effective.modelRequestTimeoutSecs })}</Row>
            <Row label={t("worker 运行超时")}>{t("{{v0}} 秒", { v0: effective.workerRunTimeoutSecs })}</Row>
            <Row label={t("最多步数")}>{effective.maxAgentSteps}</Row>
            <Row label={t("trace 文件")}>
              <span className="font-mono text-xs">{effective.traceFile}</span>
            </Row>
          </>
        ) : (
          <div className="p-4">
            <ConfigError message={config.error ?? ''} config={config} />
          </div>
        )}
      </Section>
      <Section title={t("配置文件（桌面只读，不编辑配置）")}>
        <Row label={t("全局")}>
          <div className="flex flex-col gap-2">
            <span className="font-mono text-xs">{config.globalConfigPath}</span>
            <OpenConfigButton path={config.globalConfigPath} />
          </div>
        </Row>
        <Row label={t("项目")}>
          <div className="flex flex-col gap-2">
            <span className="font-mono text-xs">{config.projectConfigPath}</span>
            <OpenConfigButton path={config.projectConfigPath} label={t("用编辑器打开项目的 config.toml")} />
          </div>
        </Row>
        <Row label={t("ruagent 目录")}>
          <span className="font-mono text-xs">{config.home}</span>
        </Row>
      </Section>
    </>
  );
}

/// Terminal-state notifications (plan stop-notifications): the panel
/// reports the capability truth of `access/status.notify` verbatim —
/// the canonical machine-level surface. The daemon owns delivery
/// (banners appear even while this app is quit) and the switch is
/// server-side, so the machine state survives this app's own settings.
/// The permission request is the ONLY trigger of the system dialog,
/// user-initiated.
function NotifySection() {
  useT();
  const [status, setStatus] = useState<NotifyStatusResult | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [auth, setAuth] = useState<string | null>(null);
  const refresh = () => {
    request('access/status', {})
      .then(access => setStatus({ ...access.notify }))
      .catch(e => setError(e instanceof Error ? e.message : String(e)));
    invoke<string>('notify_auth_status').then(setAuth).catch(() => setAuth(null));
  };
  const focused = useConnection(state => state.focused);
  useEffect(() => {
    // The legacy-pref migration itself runs on the first successful v7
    // connection (kernel/sync.ts) — never gated on opening this page.
    refresh();
  }, []);
  useEffect(() => {
    // Regaining focus re-reads the permission truth ONLY — the read
    // path never triggers the system dialog, and a failed read shows
    // "unknown" instead of keeping stale truth (Codex errata round 6).
    if (focused) {
      invoke<string>('notify_auth_status').then(setAuth).catch(() => setAuth('unknown'));
    }
  }, [focused]);
  const bannerLabel: Record<MacBannerState, string> = {
    enabled: t("开启（后台服务投递，桌面退出时也能收到）"),
    disabled: t("关闭"),
    unavailableCli: t("不可用：当前后台服务不是桌面应用安装，没有通知身份"),
    stateCorrupt: t("已停用：通知状态文件损坏（修复或删除 ~/.ruagent/notify-state.json）"),
    remote: t("（远程连接不适用）"),
  };
  const authLabel: Record<string, string> = {
    authorized: t("系统已授权"),
    provisional: t("系统已授权（临时）"),
    denied: t("系统已拒绝 — 请在 系统设置 → 通知 中允许 ruagent"),
    notDetermined: t("尚未向系统申请"),
    ephemeral: t("系统已授权（临时会话）"),
    unknown: t("未知"),
  };
  const toggle = async (enabled: boolean) => {
    try {
      setStatus(await request('notify/setMacBanner', { enabled }));
      setError(null);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };
  const askPermission = async () => {
    try {
      setAuth(await invoke<string>('notify_request_auth'));
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };
  return (
    <Section title={t("系统通知（会话停止）")}>
      <Row label={t("macOS 横幅")}>
        {status ? bannerLabel[status.macBanner] ?? status.macBanner : '…'}
      </Row>
      {(status?.macBanner === 'enabled' || status?.macBanner === 'disabled') && (
        <Row label={t("开关")}>
          <label className="flex items-center gap-2">
            <input
              type="checkbox"
              checked={status.macBanner === 'enabled'}
              onChange={e => void toggle(e.target.checked)}
            />
            {t("会话工作结束、worker 需要你回答时发系统通知")}
          </label>
        </Row>
      )}
      <Row label={t("系统权限")}>
        <span>
          {auth ? authLabel[auth] ?? auth : '…'}
          {auth === 'notDetermined' && (
            <button className="ms-3 rounded bg-accent px-2 py-0.5 text-xs text-white" onClick={() => void askPermission()}>
              {t("开启系统通知")}
            </button>
          )}
        </span>
      </Row>
      <Row label={t("手机推送（APNs）")}>
        {status
          ? (() => {
              const apns = status.apns;
              if (apns.state === 'ready') return t("已配置");
              if (apns.state === 'error') return t("已配置，但密钥不可用：{{v0}}", { v0: apns.detail });
              if (apns.state === 'incomplete') return t("未配置（缺少 {{v0}}）— 见 mobile/README", { v0: apns.missing.join(t("、")) });
              return t("未配置（后台服务不推送；手机仅在 App 打开期间有提醒）— 见 mobile/README");
            })()
          : '…'}
      </Row>
      {error && (
        <Row label={t("错误")}>
          <ErrorText>{error}</ErrorText>
        </Row>
      )}
    </Section>
  );
}


/// The UI language choice (plan l10n-v2): 跟随系统 defers to the shell's
/// resolution of the machine's preferred languages, the pinned choices
/// override it. Persists through the native shell (ui-prefs.json) so the
/// native menu and the trusted dialogs follow the same choice; the webview
/// re-renders live.
function LanguageRow() {
  useT();
  const preference = useLanguage(s => s.preference);
  const resolved = useLanguage(s => s.resolved);
  const [error, setError] = useState<string | null>(null);
  const choose = (next: LanguagePreference) => {
    setError(null);
    void setLanguagePreference(next).catch(e => setError(e instanceof Error ? e.message : String(e)));
  };
  const option = (value: LanguagePreference, label: string) => (
    <label className="flex cursor-pointer items-center gap-1.5">
      <input
        type="radio"
        name="ui-language"
        checked={preference === value}
        disabled={!resolved}
        onChange={() => choose(value)}
      />
      {label}
    </label>
  );
  return (
    <Row label={t("语言")}>
      <div className="flex flex-wrap items-center gap-x-4 gap-y-1">
        {option('system', t("跟随系统"))}
        {option('zh', "中文")}
        {option('en', "English")}
        {error && <ErrorText className="w-full">{error}</ErrorText>}
      </div>
    </Row>
  );
}

/// The UI appearance choice, the mirror image of the language row.
/// Persists through the shell in the same ui-prefs.json as the
/// language, and the write never touches the other field.
function AppearanceRow() {
  useT();
  const preference = useAppearance(s => s.preference);
  const resolved = useAppearance(s => s.resolved);
  const [error, setError] = useState<string | null>(null);
  const choose = (next: AppearancePreference) => {
    setError(null);
    void setAppearancePreference(next).catch(e => setError(e instanceof Error ? e.message : String(e)));
  };
  const option = (value: AppearancePreference, label: string) => (
    <label className="flex cursor-pointer items-center gap-1.5">
      <input
        type="radio"
        name="ui-appearance"
        checked={preference === value}
        disabled={!resolved}
        onChange={() => choose(value)}
      />
      {label}
    </label>
  );
  return (
    <Row label={t("外观")}>
      <div className="flex flex-wrap items-center gap-x-4 gap-y-1">
        {option('system', t("跟随系统"))}
        {option('light', t("浅色"))}
        {option('dark', t("深色"))}
        {error && <ErrorText className="w-full">{error}</ErrorText>}
      </div>
    </Row>
  );
}

export function Settings() {
  useT();
  const root = useSessions(s =>
    s.selection.kind === 'new'
      ? s.selection.root
      : s.selection.kind === 'session'
        ? s.projects.value?.find(p => p.key === (s.selection as { projectKey: string }).projectKey)?.root
        : (s.projects.value?.[0]?.root ?? s.drafts[0]?.root),
  );
  const config = useSessions(s => (root ? s.configs[root] : undefined));
  const kernel = useConnection(s => s.kernel);
  const initialize = useConnection(s => s.initialize);
  const ready = useConnection(kernelRunning);
  useEffect(() => {
    if (ready && root) void loadConfig(root, true);
  }, [root, ready]);
  return (
    <div className="flex min-h-0 flex-1 flex-col">
      <div data-tauri-drag-region className="h-[var(--ds-toolbar-height)] shrink-0" />
      <div className="scroll min-h-0 flex-1 px-6 pb-10">
        <div className="mx-auto w-full max-w-[680px]">
          <h1 className="text-xl font-semibold text-ink">{t("设置")}</h1>
          <Section title={t("后台服务（daemon）")}>
            <ServicePanel />
            <Row label={t("连接")}>
              {ready && initialize
                ? t("已连接，ruagent {{v0}}，协议 {{v1}}", { v0: initialize.kernelVersion, v1: initialize.protocolVersion })
                : kernel?.state === 'exited'
                  ? t("连接已断开，后台会话可能仍在运行。使用上方入口重新连接。")
                  : kernel?.state === 'failed'
                    ? t("没有连上：{{v0}}", { v0: kernel.message })
                    : kernel?.state === 'blocked' ? t('等待后台恢复') : t('正在核对连接')}
            </Row>
            {kernel?.state === 'running' && (
              <Row label="Socket">
                <span className="font-mono text-xs">{kernel.program}</span>
              </Row>
            )}
          </Section>
          {!root && <div className="mt-8 text-sm text-ink-3">{t("选择一个项目后显示它的生效配置。")}</div>}
          {config?.loading && !config.value && (
            <div className="mt-8">
              <Spinner label={t("读取配置")} />
            </div>
          )}
          {config?.error && <ErrorText className="mt-8">{t("读取配置失败：")}{config.error}</ErrorText>}
          {config?.value && <Effective config={config.value} />}
          {ready && <Section title={t("设备与访问")}>
            <div className="p-4">
              <Devices />
            </div>
          </Section>}
          <Section title={t("语言与外观")}>
            <LanguageRow />
            <AppearanceRow />
          </Section>
          {ready && <NotifySection />}
        </div>
      </div>
    </div>
  );
}

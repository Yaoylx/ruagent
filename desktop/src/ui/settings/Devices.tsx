/// The "设备与访问" page (plan §10.2): pair a phone, manage its project
/// grants, and switch the daemon's remote WebSocket listener on. All calls
/// are Local-only daemon methods — this page only exists on the Mac.
import { useCallback, useEffect, useState } from 'react';
import QRCode from 'qrcode';
import type { AccessStatusResult } from '../../protocol/generated/AccessStatusResult';
import type { PairInviteResult } from '../../protocol/generated/PairInviteResult';
import type { PairStatusResult } from '../../protocol/generated/PairStatusResult';
import { describeError, request } from '../../kernel/client';
import { Button, ErrorText, Pre, Spinner } from '../common/ui';
import { t, useT } from '../../l10n/t';

function Row({ label, children }: { label: string; children: React.ReactNode }) {
  useT();
  return (
    <div className="flex min-h-10 items-start gap-4 px-4 py-2.5 text-sm">
      <div className="w-36 shrink-0 text-ink-3">{label}</div>
      <div className="selectable min-w-0 flex-1 break-words text-ink">{children}</div>
    </div>
  );
}

export function Devices() {
  useT();
  const [status, setStatus] = useState<AccessStatusResult | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [busy, setBusy] = useState<string | null>(null);
  const [invite, setInvite] = useState<PairInviteResult | null>(null);
  const [importPath, setImportPath] = useState('');
  const [port, setPort] = useState('8765');

  const refresh = useCallback(async () => {
    try {
      const value = await request('access/status', {});
      setStatus(value);
      setPort(String(value.remote.port));
      setError(null);
    } catch (e) {
      setError(describeError(e));
    }
  }, []);
  useEffect(() => {
    void refresh();
  }, [refresh]);

  const act = async (key: string, run: () => Promise<void>) => {
    setBusy(key);
    setError(null);
    try {
      await run();
      await refresh();
    } catch (e) {
      setError(describeError(e));
    } finally {
      setBusy(null);
    }
  };

  // Poll `pair/status` while an invite is open: shows 等待 → 手机已填入
  // (device name) → approved/denied/expired. Approval is only offered
  // once the phone actually redeemed (state redeemed) — never before.
  useEffect(() => {
    if (!invite) return;
    let cancelled = false;
    const poll = async () => {
      try {
        const result = await request('pair/status', { inviteId: invite.inviteId });
        if (cancelled) return;
        setPairState(result);
        if (result.state === 'approved' || result.state === 'denied' || result.state === 'expired') {
          setInvite(null);
        }
      } catch {
        if (!cancelled) setPairState(null);
      }
    };
    void poll();
    const timer = setInterval(() => void poll(), 1000);
    return () => {
      cancelled = true;
      clearInterval(timer);
    };
  }, [invite]);

  // Render the QR when the invite (and its payload) changes. The payload
  // is `ruagent://pair?host=<host>&code=<inviteId>:<secret>` — the phone
  // parses both this and the bare `inviteId:secret`.
  useEffect(() => {
    setQrUrl(null);
    if (!invite) return;
    const code = `${invite.inviteId}:${invite.secret}`;
    const payload = invite.suggestedHost
      ? `ruagent://pair?host=${encodeURIComponent(invite.suggestedHost)}&code=${encodeURIComponent(code)}`
      : code;
    QRCode.toDataURL(payload, { width: 220, margin: 1 })
      .then(setQrUrl)
      .catch(() => setQrUrl(null));
  }, [invite]);

  const [pairState, setPairState] = useState<PairStatusResult | null>(null);
  const [qrUrl, setQrUrl] = useState<string | null>(null);

  if (!status && !error) return <Spinner label={t("读取设备与访问状态")} />;
  return (
    <div className="flex flex-col gap-4">
      {error && <ErrorText>{error}</ErrorText>}

      <div className="divide-y divide-line rounded-md bg-tile">
        <Row label={t("远程监听")}>
          {status && (
            <div className="flex flex-col gap-2">
              <div>
                {status.remote.enabled ? t("已开启 · 端口 {{v0}}", { v0: status.remote.port }) : t("未开启")}
                {status.remote.listenAddr && ` · ${status.remote.listenAddr}`}
              </div>
              <div className="text-xs text-ink-3">
                {status.remote.tailscaleInstalled
                  ? `tailscale：${status.remote.tailscaleStatus ?? t("已安装")}`
                  : t("本机没有 tailscale（手机需在同一 tailnet）")}
              </div>
              <div className="flex items-center gap-2">
                <input
                  className="w-24 rounded-xs border border-line bg-panel px-2 py-1 text-sm text-ink"
                  value={port}
                  onChange={e => setPort(e.target.value.replace(/\D/g, ''))}
                  placeholder={t("端口")}
                />
                <Button
                  disabled={busy !== null || !port}
                  onClick={() =>
                    void act('remote', () =>
                      request('remote/configure', {
                        enabled: true,
                        port: Number(port),
                      }).then(() => {}),
                    )
                  }
                >
                  {status.remote.enabled ? t("更新监听") : t("开启监听")}
                </Button>
                {status.remote.enabled && (
                  <Button
                    disabled={busy !== null}
                    onClick={() =>
                      void act('remote-off', () =>
                        request('remote/configure', { enabled: false, port: Number(port) }).then(
                          () => {},
                        ),
                      )
                    }
                  >
                    {t("关闭监听")}
                  </Button>
                )}
              </div>
              <Pre className="mt-1 text-xs">{status.remote.tailscaleServeCommand}</Pre>
            </div>
          )}
        </Row>
      </div>

      <div className="divide-y divide-line rounded-md bg-tile">
        <Row label={t("邀请手机配对")}>
          <div className="flex flex-col gap-2">
            <div className="flex items-center gap-2">
              <Button
                disabled={busy !== null}
                onClick={() =>
                  void act('invite', async () => {
                    const result = await request('pair/invite', {});
                    setPairState(null);
                    setInvite(result);
                  })
                }
              >
                {t("生成配对码（10 分钟有效）")}
              </Button>
            </div>
            {invite && (
              <div className="flex flex-col gap-2">
                <div className="text-xs text-ink-3">
                  {t("手机扫码或手输（{{v0}}过期 {{v1}}）", { v0: invite.suggestedHost ? t("主机 {{v0}} · ", { v0: invite.suggestedHost }) : '', v1: invite.expiresAt })}
                </div>
                {qrUrl && (
                  <img
                    src={qrUrl}
                    alt={t("配对二维码")}
                    className="h-[220px] w-[220px] rounded-md border border-line bg-white p-1"
                  />
                )}
                <Pre className="text-sm">
                  {invite.inviteId}:{invite.secret}
                </Pre>
                <div className="text-xs">
                  {pairState === null && <span className="text-ink-3">{t("等待手机填入…")}</span>}
                  {pairState?.state === 'waiting' && (
                    <span className="text-ink-3">{t("等待手机填入…")}</span>
                  )}
                  {pairState?.state === 'redeemed' && (
                    <span className="text-warning">
                      {t("{{v0}}正在请求配对 —— 确认后批准", { v0: pairState.deviceName ?? t("一台设备") })}
                    </span>
                  )}
                </div>
                <div className="flex gap-2">
                  <Button
                    disabled={busy !== null || pairState?.state !== 'redeemed'}
                    title={pairState?.state === 'redeemed' ? '' : t("等手机填入配对码后才能批准")}
                    onClick={() =>
                      void act('approve', async () => {
                        // pendingId binds the click to the exact
                        // pending request the user saw — a swapped-out
                        // pending is refused, forcing re-confirmation.
                        await request('pair/approve', {
                          inviteId: invite.inviteId,
                          pendingId: pairState?.pendingId,
                        });
                        setInvite(null);
                      })
                    }
                  >
                    {pairState?.state === 'redeemed'
                      ? t("批准 {{v0}}", { v0: pairState.deviceName ?? t("该设备") })
                      : t("批准（待手机填入）")}
                  </Button>
                  <Button
                    disabled={busy !== null}
                    onClick={() =>
                      void act('deny', async () => {
                        await request('pair/deny', {
                          inviteId: invite.inviteId,
                          pendingId: pairState?.pendingId,
                        });
                        setInvite(null);
                      })
                    }
                  >
                    {t("拒绝")}
                  </Button>
                </div>
              </div>
            )}
          </div>
        </Row>
        {status?.devices.map(device => (
          <Row key={device.deviceId} label={device.name || device.deviceId}>
            <div className="flex flex-col gap-2">
              <div className="text-xs text-ink-3">
                {device.revoked ? t("已撤销 · ") : ''}{t("创建于 {{v0}} · 最后在线 {{v1}}", { v0: device.createdAt, v1: device.lastSeen })}
              </div>
              {!device.revoked && (
                <div>
                  <Button
                    disabled={busy !== null}
                    variant="danger"
                    onClick={() =>
                      void act(`revoke:${device.deviceId}`, () =>
                        request('pair/revoke', { deviceId: device.deviceId }).then(() => {}),
                      )
                    }
                  >
                    {t("撤销这台设备")}
                  </Button>
                </div>
              )}
            </div>
          </Row>
        ))}
        {status && status.devices.length === 0 && <Row label={t("已配对设备")}>{t("（无）")}</Row>}
      </div>

      <div className="divide-y divide-line rounded-md bg-tile">
        <Row label={t("导入项目")}>
          <div className="flex items-center gap-2">
            <input
              className="min-w-0 flex-1 rounded-xs border border-line bg-panel px-2 py-1 text-sm text-ink"
              value={importPath}
              onChange={e => setImportPath(e.target.value)}
              placeholder="/path/to/project"
            />
            <Button
              disabled={busy !== null || !importPath.trim()}
              onClick={() =>
                void act('import', async () => {
                  await request('project/import', { cwd: importPath.trim() });
                  setImportPath('');
                })
              }
            >
              {t("导入")}
            </Button>
          </div>
        </Row>
        {status?.importedProjects.map(project => (
          <Row key={project.projectKey} label={project.displayName}>
            <div className="flex flex-col gap-1">
              <span className="font-mono text-xs">{project.root}</span>
              <div className="flex flex-col gap-1">
                {status.devices
                  .filter(d => !d.revoked)
                  .map(device => {
                    const granted = status.grants.some(
                      g => g.deviceId === device.deviceId && g.projectKey === project.projectKey,
                    );
                    return (
                      <div key={device.deviceId} className="flex items-center gap-2 text-xs">
                        <span className="text-ink-3">{device.name || device.deviceId}</span>
                        {granted ? (
                          <Button
                            disabled={busy !== null}
                            variant="danger"
                            onClick={() =>
                              void act('ungrant', () =>
                                request('project/revoke', {
                                  deviceId: device.deviceId,
                                  projectKey: project.projectKey,
                                }).then(() => {}),
                              )
                            }
                          >
                            {t("收回授权")}
                          </Button>
                        ) : (
                          <Button
                            disabled={busy !== null}
                            onClick={() =>
                              void act('grant', () =>
                                request('project/grant', {
                                  deviceId: device.deviceId,
                                  projectKey: project.projectKey,
                                }).then(() => {}),
                              )
                            }
                          >
                            {t("授权给这台设备")}
                          </Button>
                        )}
                      </div>
                    );
                  })}
              </div>
            </div>
          </Row>
        ))}
        {status && status.importedProjects.length === 0 && <Row label={t("已导入项目")}>{t("（无）")}</Row>}
      </div>
    </div>
  );
}

import { Lock } from 'lucide-react';
import { useState } from 'react';
import { loadSessions } from '../../kernel/sync';
import type { SessionOwner } from '../../protocol/generated/SessionOwner';
import { useSessions } from '../../store/sessions';
import { Button } from '../common/ui';
import { t, useT } from '../../l10n/t';

/// A session another process holds: history only (D1). "Continue here"
/// checks the owner again; once the terminal has exited it is free.
export function ReadOnlyNotice({
  projectKey,
  sessionId,
  owner,
  onFree,
}: {
  projectKey: string;
  sessionId: string;
  owner: SessionOwner;
  onFree: () => void;
}) {
  useT();
  const [checking, setChecking] = useState(false);
  const [still, setStill] = useState<string | null>(null);
  const check = async () => {
    setChecking(true);
    setStill(null);
    await loadSessions(projectKey);
    const now = useSessions.getState().sessions[projectKey]?.value?.find(s => s.id === sessionId)?.owner;
    setChecking(false);
    if (now?.kind === 'process') setStill(t("仍在终端中（pid {{v0}}），先在终端里退出这个会话", { v0: now.pid }));
    else if (now?.kind === 'otherHost') setStill(t("仍被主机 {{v0}} 占用", { v0: now.hostname }));
    else if (now) onFree();
  };
  const text =
    owner.kind === 'process'
      ? t("这个会话正在终端中（pid {{v0}}）运行，这里只能看历史。终端退出后可以在桌面里继续。", { v0: owner.pid })
      : owner.kind === 'otherHost'
        ? t("这个会话被主机 {{v0}} 占用，这里只能看历史；跨主机继续不支持。", { v0: owner.hostname })
        : '';
  return (
    <div className="shrink-0 px-6 pb-4">
      <div className="mx-auto flex w-full max-w-[var(--ds-column)] items-center gap-3 rounded-xl bg-tile px-4 py-3">
        <Lock size={15} className="shrink-0 text-ink-3" />
        <div className="min-w-0 flex-1 text-sm text-ink-2">
          {text}
          {still && <div className="mt-1 text-xs text-warning">{still}</div>}
        </div>
        {owner.kind === 'process' && (
          <Button busy={checking} onClick={() => void check()}>
            {t("在桌面里继续")}
          </Button>
        )}
      </div>
    </div>
  );
}

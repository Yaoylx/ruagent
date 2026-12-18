import { kernelRunning, useConnection } from '../../store/connections';
import { useSessions } from '../../store/sessions';
import { EmptyState } from '../common/ui';
import { t, useT } from '../../l10n/t';

/// An inspector tab of a session this kernel does not host. A session
/// another process holds cannot be hosted here, so it does not say "send a
/// message".
export function NotHosted({ what }: { what: string }) {
  useT();
  const running = useConnection(kernelRunning);
  const owner = useSessions(s =>
    s.selection.kind === 'session'
      ? s.sessions[s.selection.projectKey]?.value?.find(x => x.id === (s.selection as { sessionId: string }).sessionId)?.owner
      : undefined,
  );
  if (!running) return <EmptyState title={t("内核没有运行")}>{t("{{v0}}要等内核重启、会话重新托管后才能读取。", { v0: what })}</EmptyState>;
  if (owner?.kind === 'process') {
    return <EmptyState title={t("会话在终端中（pid {{v0}}）", { v0: owner.pid })}>{t("{{v0}}只在本应用托管会话时读取；终端退出后可以在桌面里继续。", { v0: what })}</EmptyState>;
  }
  if (owner?.kind === 'otherHost') return <EmptyState title={t("会话被主机 {{v0}} 占用", { v0: owner.hostname })}>{t("{{v0}}只在本应用托管会话时读取。", { v0: what })}</EmptyState>;
  return <EmptyState title={t("会话没有在本应用里托管")}>{t("{{v0}}在会话托管后读取；重新选中这个会话即可托管。", { v0: what })}</EmptyState>;
}

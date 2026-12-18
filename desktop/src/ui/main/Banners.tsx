import { X } from 'lucide-react';
import { dismissError, useConnection } from '../../store/connections';
import { useSessions } from '../../store/sessions';
import { Pre } from '../common/ui';
import { t, useT } from '../../l10n/t';

/// Errors with no place of their own (protocol errors, links).
export function ErrorBanners() {
  useT();
  const errors = useConnection(s => s.errors);
  if (errors.length === 0) return null;
  return (
    <div className="flex shrink-0 flex-col gap-px">
      {errors.map(error => (
        <div key={error.id} role="alert" className="flex items-start gap-2 bg-error/10 px-4 py-2 text-sm text-error">
          <span className="selectable min-w-0 flex-1 break-words">{error.text}</span>
          <button type="button" aria-label={t("关闭")} onClick={() => dismissError(error.id)} className="shrink-0 opacity-70 hover:opacity-100">
            <X size={14} />
          </button>
        </div>
      ))}
    </div>
  );
}

/// After a deletion: a retained branch (with its OID-conditional removal
/// command) or a leftover directory stays visible until dismissed — the
/// session is already gone, so these cannot live in the session UI.
export function DeleteNotices() {
  useT();
  const notices = useSessions(s => s.deleteNotices);
  const entries = Object.entries(notices);
  if (entries.length === 0) return null;
  return (
    <div className="flex shrink-0 flex-col gap-px">
      {entries.flatMap(([id, notices]) => notices.map((notice, index) => (
        <div key={`${id}-${index}`} role="status" className="flex items-start gap-2 bg-warning/10 px-4 py-2 text-sm text-ink">
          <span className="selectable min-w-0 flex-1 break-words">
            {notice.text}
            {notice.command && (
              <Pre className="mt-1">{notice.command}</Pre>
            )}
          </span>
          <button
            type="button"
            aria-label={t("关闭")}
            onClick={() =>
              useSessions.setState(state => {
                const deleteNotices = { ...state.deleteNotices };
                delete deleteNotices[id];
                return { deleteNotices };
              })
            }
            className="shrink-0 opacity-70 hover:opacity-100"
          >
            <X size={14} />
          </button>
        </div>
      )))}
    </div>
  );
}

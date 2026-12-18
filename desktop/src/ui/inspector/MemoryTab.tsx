import { NotHosted } from './NotHosted';
import { Search } from 'lucide-react';
import { useEffect, useState } from 'react';
import { decide, loadMemory, searchMemory } from '../../kernel/actions';
import { describeError, request, type MemoryAction } from '../../kernel/client';
import type { MemoryEntry } from '../../protocol/generated/MemoryEntry';
import type { MemoryListResult } from '../../protocol/generated/MemoryListResult';
import type { MemorySearchResult } from '../../protocol/generated/MemorySearchResult';
import { useInspector } from '../../store/inspector';
import { useSessions } from '../../store/sessions';
import { Button, cx, EmptyState, ErrorText, Pre, Spinner } from '../common/ui';
import { t, useT } from '../../l10n/t';

/// Rows are the protocol's generated `MemoryEntry` end to end — the wire
/// document IS the typed answer, never re-parsed field by field. The legacy
/// `reference` fallback is gone: the wire key has always been `ref`.
type Entry = MemoryEntry;
// Values are the Chinese source keys; t() resolves them at render time.
const KIND = { user_rule: "规则", lesson: "经验", note: "随手记", wiki: "wiki", fact: "事实", procedure: "流程", proposal: "提案" } as Record<string, string>;
/// Notes left the flat group list deliberately: digested and invalidated
/// scratch notes collapse into their own fold instead of mixing with the
/// ones still waiting for the dream to organize them.
// Titles are the Chinese source keys; t() resolves them at render time.
const GROUPS: { title: string; kinds: string[] }[] = [
  { title: "规则与经验", kinds: ['user_rule', 'lesson'] },
  { title: "wiki", kinds: ['wiki'] },
  { title: "已归档", kinds: ['fact', 'procedure'] },
  { title: "已处理的提案", kinds: ['proposal'] },
];

const scopeOf = (ref: string) => (ref.startsWith('global:') ? 'global' : 'project');

function entries(value: MemoryListResult | MemorySearchResult | undefined): Entry[] {
  return value?.entries ?? [];
}

function EntryRow({ sessionId, entry }: { sessionId: string; entry: Entry }) {
  useT();
  const [open, setOpen] = useState(false);
  const [full, setFull] = useState<MemoryEntry | null>(null);
  const [busy, setBusy] = useState<MemoryAction | null>(null);
  const [message, setMessage] = useState<{ error: boolean; text: string } | null>(null);
  const pending = entry.kind === 'proposal' && entry.status === 'active';
  const revocable = (entry.kind === 'user_rule' || entry.kind === 'lesson') && entry.status === 'active';
  const scope = scopeOf(entry.ref);
  const toggle = () => {
    setOpen(!open);
    if (!open && !full) request('memory/show', { sessionId, id: entry.ref, scope }).then(setFull, e => setMessage({ error: true, text: describeError(e) }));
  };
  const act = async (action: MemoryAction) => {
    setBusy(action);
    setMessage(null);
    try {
      const outcome = await decide(sessionId, entry.ref, action, scope);
      setMessage({ error: false, text: outcome.cancelled ? t("已取消，什么也没改") : t("已完成") });
    } catch (e) {
      setMessage({ error: true, text: describeError(e) });
    } finally {
      setBusy(null);
    }
  };
  return (
    <div className={cx('rounded-sm px-2.5 py-2', pending && 'bg-warning/7')}>
      <button type="button" onClick={toggle} className="flex w-full items-center gap-2 text-start text-sm">
        <span className="shrink-0 text-xs text-ink-4">{KIND[entry.kind] ? t(KIND[entry.kind]!) : entry.kind}</span>
        <span className={cx('min-w-0 flex-1 truncate', entry.status === 'invalid' ? 'text-ink-4 line-through' : 'text-ink')}>{entry.title}</span>
        <span className="shrink-0 text-2xs text-ink-4">{scope === 'global' ? t("全局") : t("项目")}</span>
      </button>
      {(pending || revocable) && (
        <div className="mt-2 flex gap-1.5">
          {pending && (
            <>
              <Button variant="primary" busy={busy === 'accept'} disabled={busy !== null} onClick={() => void act('accept')}>
                {t("接受")}
              </Button>
              <Button busy={busy === 'reject'} disabled={busy !== null} onClick={() => void act('reject')}>
                {t("拒绝")}
              </Button>
            </>
          )}
          {revocable && (
            <Button busy={busy === 'revoke'} disabled={busy !== null} onClick={() => void act('revoke')}>
              {t("撤销")}
            </Button>
          )}
          <span className="self-center text-2xs text-ink-4">{t("系统会弹出确认框")}</span>
        </div>
      )}
      {message && (message.error ? <ErrorText className="mt-1.5 text-xs">{message.text}</ErrorText> : <div className="mt-1.5 text-xs text-ink-3">{message.text}</div>)}
      {open && (
        <div className="mt-2">
          {full ? <Pre>{full.body ?? JSON.stringify(full, null, 2)}</Pre> : !message?.error && <Spinner />}
          <div className="selectable mt-1 font-mono text-2xs text-ink-4">{entry.ref}</div>
        </div>
      )}
    </div>
  );
}

/// Memory by kind and scope, open proposals first; decisions go through the
/// shell's native dialog (D3).
export function MemoryTab({ sessionId }: { sessionId: string }) {
  useT();
  const attached = useSessions(s => !!s.timelines[sessionId]?.attached);
  const memory = useInspector(s => s.memory[sessionId]);
  const search = useInspector(s => s.memorySearch[sessionId]);
  const [query, setQuery] = useState(search?.query ?? '');
  useEffect(() => {
    if (attached) void loadMemory(sessionId);
  }, [attached, sessionId]);
  if (!attached) return <NotHosted what={t("记忆")} />;
  const all = entries(memory?.value);
  const proposals = all.filter(e => e.kind === 'proposal' && e.status === 'active');
  const warnings = memory?.value?.warnings;
  const found = search?.query && search.query === query ? entries(search.result.value) : null;
  return (
    <div className="scroll h-full px-2 pb-4">
      <form
        className="flex items-center gap-2 px-1 py-2"
        onSubmit={e => {
          e.preventDefault();
          if (query.trim()) void searchMemory(sessionId, query.trim());
        }}
      >
        <div className="flex h-7 min-w-0 flex-1 items-center gap-1.5 rounded-xs bg-tile-hover px-2">
          <Search size={13} className="shrink-0 text-ink-4" />
          <input value={query} onChange={e => setQuery(e.target.value)} placeholder={t("搜索记忆")} className="selectable min-w-0 flex-1 bg-transparent text-sm outline-none" />
        </div>
      </form>
      {search?.result.error && <ErrorText className="px-2 text-xs">{t("搜索失败：")}{search.result.error}</ErrorText>}
      {found && (
        <div className="mb-3">
          <div className="px-2 pb-1 text-xs text-ink-4">{t("搜索结果：{{v0}}", { v0: found.length })}</div>
          {found.map(entry => (
            <EntryRow key={entry.ref} sessionId={sessionId} entry={entry} />
          ))}
        </div>
      )}
      {memory?.error && <ErrorText className="px-2 text-xs">{t("记忆读取失败：")}{memory.error}</ErrorText>}
      {memory?.loading && !memory.value && (
        <div className="px-2">
          <Spinner label={t("读取记忆")} />
        </div>
      )}
      {warnings && warnings.length > 0 && <Pre className="mx-1 mb-2 text-warning">{warnings.join('\n')}</Pre>}
      {proposals.length > 0 && (
        <div className="mb-3">
          <div className="px-2 pb-1 text-xs font-medium text-warning">{t("待决提案")}{proposals.length}</div>
          <div className="flex flex-col gap-1">
            {proposals.map(entry => (
              <EntryRow key={entry.ref} sessionId={sessionId} entry={entry} />
            ))}
          </div>
        </div>
      )}
      {memory?.value && all.length === 0 && <EmptyState title={t("还没有记忆")}>{t("主 agent 写下的规则、随手记、wiki 和经验提案显示在这里。")}</EmptyState>}
      {(() => {
        const groupOf = (title: string) => {
          const group = GROUPS.find(g => g.title === title);
          if (!group) return null;
          const items = all.filter(e => group.kinds.includes(e.kind) && !(e.kind === 'proposal' && e.status === 'active'));
          if (items.length === 0) return null;
          return (
            <div key={group.title} className="mb-3">
              <div className="px-2 pb-1 text-xs text-ink-4">{t(group.title)}</div>
              {items.map(entry => (
                <EntryRow key={entry.ref} sessionId={sessionId} entry={entry} />
              ))}
            </div>
          );
        };
        // The two note groups sit right after 规则与经验: the active ones
        // still waiting for the dream, expanded, and the settled ones —
        // digested or invalidated — collapsed behind their count. A
        // folded note still opens fully: the trace back is never lost.
        const pendingNotes = all.filter(e => e.kind === 'note' && e.status === 'active');
        const settledNotes = all.filter(e => e.kind === 'note' && e.status !== 'active');
        return (
          <>
            {groupOf(GROUPS[0]!.title)}
            {pendingNotes.length > 0 && (
              <div className="mb-3">
                <div className="px-2 pb-1 text-xs text-ink-4">{t("待整理的随手记")}{pendingNotes.length}</div>
                {pendingNotes.map(entry => (
                  <EntryRow key={entry.ref} sessionId={sessionId} entry={entry} />
                ))}
              </div>
            )}
            {/* key={sessionId}: the Inspector reuses this MemoryTab instance
                across session switches (it only updates the sessionId prop),
                so the fold state must rebuild with the session — otherwise a
                fold opened in one session would leak its expanded state into
                the next, defeating the default-collapsed contract. */}
            {settledNotes.length > 0 && <SettledNotes key={sessionId} sessionId={sessionId} notes={settledNotes} />}
            {groupOf("wiki")}
            {groupOf(GROUPS[2]!.title)}
            {groupOf(GROUPS[3]!.title)}
          </>
        );
      })()}
    </div>
  );
}

/// The settled scratch notes — digested into the wiki or invalidated —
/// collapsed by default behind one count. The header is the toggle;
/// expanded rows are the ordinary EntryRow, invalid ones keep their
/// strike-through.
function SettledNotes({ sessionId, notes }: { sessionId: string; notes: Entry[] }) {
  useT();
  const [open, setOpen] = useState(false);
  return (
    <div className="mb-3">
      <button type="button" onClick={() => setOpen(!open)} className="flex w-full items-center gap-1 px-2 pb-1 text-xs text-ink-4">
        <span>{open ? "▾" : "▸"}</span>
        <span>{t("已消化或已作废的随手记")}{notes.length}</span>
      </button>
      {open && notes.map(entry => (
        <EntryRow key={entry.ref} sessionId={sessionId} entry={entry} />
      ))}
    </div>
  );
}

import * as Menu from '@radix-ui/react-dropdown-menu';
import { Check, ChevronDown } from 'lucide-react';
import { useState } from 'react';
import { listModels, setEffort, switchModel } from '../../kernel/actions';
import { describeError, KernelError } from '../../kernel/client';
import type { ModelIdentity } from '../../protocol/generated/ModelIdentity';
import type { ModelOption } from '../../protocol/generated/ModelOption';
import { useSessions } from '../../store/sessions';
import { Button, cx, Dialog, ErrorText } from '../common/ui';
import { t, useT } from '../../l10n/t';

const label = (identity: ModelIdentity) => `${identity.modelId}${identity.effort ? ` · ${identity.effort}` : ''}`;
const ITEM = 'flex h-7 cursor-default items-center gap-2 rounded-2xs px-2 text-sm text-ink-2 outline-none data-[highlighted]:bg-tile-hover data-[highlighted]:text-ink';

type Pending = { option: ModelOption; hiddenThinking: number; hiddenReasoning: number };

/// The shared drop-down body: model rows, then the effort section of the
/// `current` row. Hosted sessions pick through RPCs; a draft writes its
/// pick onto the `new` selection. `null` is always a listed effort and
/// means no effort is sent; its row text comes from `nullEffort`.
function ModelMenuItems({
  models,
  error,
  effort,
  onPickModel,
  onPickEffort,
  nullEffort,
}: {
  models: ModelOption[] | null;
  error: string | null;
  /// The effort checked in the effort section; `null` sends none.
  effort: string | null;
  onPickModel: (option: ModelOption) => void;
  onPickEffort: (effort: string | null) => void;
  nullEffort: (current: ModelOption) => string;
}) {
  useT();
  const current = models?.find(m => m.current);
  return (
    <>
      {error && <ErrorText className="px-2 py-1.5 text-xs">{error}</ErrorText>}
      {!models && !error && <div className="px-2 py-1.5 text-sm text-ink-3">{t("读取模型列表…")}</div>}
      {models?.map(option => (
        <Menu.Item
          key={`${option.providerId}/${option.modelId}`}
          className={ITEM}
          onSelect={() => !option.current && onPickModel(option)}
        >
          <Check size={13} className={cx('shrink-0', !option.current && 'invisible')} />
          <span className="min-w-0 flex-1 truncate">{option.name}</span>
          <span className="text-2xs text-ink-4">{option.providerId}</span>
        </Menu.Item>
      ))}
      {current && current.efforts.length > 1 && (
        <>
          <Menu.Separator className="my-1 h-px bg-line" />
          <Menu.Label className="px-2 py-1 text-2xs text-ink-4">{t("强度")}</Menu.Label>
          {current.efforts.map(option => (
            <Menu.Item key={option ?? 'default'} className={ITEM} onSelect={() => onPickEffort(option)}>
              <Check size={13} className={cx('shrink-0', effort !== option && 'invisible')} />
              {option ?? nullEffort(current)}
            </Menu.Item>
          ))}
        </>
      )}
    </>
  );
}

/// Model and effort of a hosted session; the switch is refused while a turn
/// runs, and asks first when it would hide thinking or reasoning records.
export function ModelPicker({ sessionId, identity, disabled }: { sessionId: string; identity: ModelIdentity; disabled: boolean }) {
  useT();
  const [models, setModels] = useState<ModelOption[] | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [pending, setPending] = useState<Pending | null>(null);
  const [busy, setBusy] = useState(false);
  const load = () => {
    setError(null);
    listModels(sessionId).then(setModels, e => setError(describeError(e)));
  };
  const choose = async (option: ModelOption, confirmed: boolean) => {
    setBusy(true);
    setError(null);
    try {
      await switchModel(sessionId, option.providerId, option.modelId, confirmed);
      setPending(null);
    } catch (e) {
      if (e instanceof KernelError && e.code === 'CONFIRMATION_REQUIRED') {
        setPending({ option, hiddenThinking: e.rpc.data?.hiddenThinking ?? 0, hiddenReasoning: e.rpc.data?.hiddenReasoning ?? 0 });
      } else setError(describeError(e));
    } finally {
      setBusy(false);
    }
  };
  return (
    <>
      <Menu.Root onOpenChange={open => open && load()}>
        <Menu.Trigger asChild disabled={disabled}>
          <button
            type="button"
            className="flex h-7 items-center gap-1 rounded-xs px-2 text-sm text-ink-2 hover:bg-tile-hover hover:text-ink disabled:opacity-60 disabled:hover:bg-transparent"
            title={disabled ? t("回合进行中不能切换模型") : t("切换模型或强度")}
          >
            <span className="max-w-56 truncate">{label(identity)}</span>
            <ChevronDown size={13} />
          </button>
        </Menu.Trigger>
        <Menu.Portal>
          <Menu.Content side="top" align="end" sideOffset={6} className="z-50 max-h-[60vh] w-72 overflow-auto rounded-md bg-raised p-1 shadow-dialog">
            <ModelMenuItems
              models={models}
              error={error}
              effort={identity.effort ?? null}
              onPickModel={option => void choose(option, false)}
              onPickEffort={effort => setEffort(sessionId, effort).catch(e => setError(describeError(e)))}
              nullEffort={current => t("默认{{v0}}", { v0: current.defaultEffort ? `（${current.defaultEffort}）` : '' })}
            />
          </Menu.Content>
        </Menu.Portal>
      </Menu.Root>
      {error && !pending && <ErrorText className="max-w-72 truncate text-xs">{error}</ErrorText>}
      <Dialog
        open={pending !== null}
        onOpenChange={open => !open && setPending(null)}
        title={t("切换到 {{v0}}？", { v0: pending?.option.name ?? '' })}
        description={
          pending &&
          t("不发给目标模型的 thinking 数：{{v0}}、reasoning 数：{{v1}}（记录仍保存在会话里）。", { v0: pending.hiddenThinking, v1: pending.hiddenReasoning })
        }
      >
        {error && <ErrorText className="mb-3">{error}</ErrorText>}
        <div className="flex justify-end gap-2">
          <Button onClick={() => setPending(null)}>{t("取消")}</Button>
          <Button variant="primary" busy={busy} onClick={() => pending && void choose(pending.option, true)}>
            {t("切换")}
          </Button>
        </div>
      </Dialog>
    </>
  );
}

/// The same menu on a not-yet-created session (`selection.kind === 'new'`).
/// The pick is written onto the selection itself and goes out with
/// `session/create`; no model call happens before the first message.
/// Without a usable `models` list it degrades to the read-only label the
/// composer had before.
export function DraftModelPicker({ projectKey, root }: { projectKey: string; root: string }) {
  useT();
  const selection = useSessions(s => s.selection);
  const config = useSessions(s => s.configs[root]);
  const draftModel = selection.kind === 'new' ? selection.draftModel : undefined;
  const models = config?.value?.effective?.models;
  const configError = config?.error ?? config?.value?.error ?? null;
  if (!models?.length) {
    return config?.value?.effective?.model ? (
      <span className="px-2 text-sm text-ink-3" title={configError ?? undefined}>
        {config.value.effective.model}
      </span>
    ) : null;
  }
  const shown = models.map(option => ({
    ...option,
    current: draftModel ? option.providerId === draftModel.providerId && option.modelId === draftModel.modelId : option.current,
  }));
  const current = shown.find(m => m.current);
  /// A pick the refreshed list no longer has (the config changed under the
  /// draft) stays on the selection and is still what `session/create`
  /// would send; the button says so instead of showing another model.
  const stale = draftModel && !current ? draftModel : null;
  const effort = draftModel ? draftModel.effort : (current?.defaultEffort ?? null);
  const pick = (option: ModelOption) =>
    useSessions.setState(state =>
      state.selection.kind === 'new' && state.selection.projectKey === projectKey
        ? { selection: { ...state.selection, draftModel: { providerId: option.providerId, modelId: option.modelId, effort: option.defaultEffort ?? null } } }
        : state,
    );
  const pickEffort = (effort: string | null) =>
    useSessions.setState(state =>
      state.selection.kind === 'new' && state.selection.projectKey === projectKey
        ? {
            selection: {
              ...state.selection,
              draftModel: {
                providerId: state.selection.draftModel?.providerId ?? current?.providerId ?? '',
                modelId: state.selection.draftModel?.modelId ?? current?.modelId ?? '',
                effort,
              },
            },
          }
        : state,
    );
  return (
    <Menu.Root>
      <Menu.Trigger asChild>
        <button
          type="button"
          className="flex h-7 items-center gap-1 rounded-xs px-2 text-sm text-ink-2 hover:bg-tile-hover hover:text-ink disabled:opacity-60 disabled:hover:bg-transparent"
          title={t("第一条消息会用这个模型创建会话")}
        >
          <span className={cx('max-w-56 truncate', stale && 'text-warning')}>
            {stale
              ? t("{{v0}}（列表里不可用）", { v0: label({ providerId: stale.providerId, modelId: stale.modelId, effort: stale.effort ?? undefined }) })
              : current
                ? label({ providerId: current.providerId, modelId: current.modelId, effort: effort ?? undefined })
                : (config?.value?.effective?.model ?? '…')}
          </span>
          <ChevronDown size={13} />
        </button>
      </Menu.Trigger>
      <Menu.Portal>
        <Menu.Content side="top" align="end" sideOffset={6} className="z-50 max-h-[60vh] w-72 overflow-auto rounded-md bg-raised p-1 shadow-dialog">
          <ModelMenuItems
            models={shown}
            error={configError}
            effort={effort}
            onPickModel={pick}
            onPickEffort={pickEffort}
            nullEffort={() => t("不指定")}
          />
        </Menu.Content>
      </Menu.Portal>
    </Menu.Root>
  );
}

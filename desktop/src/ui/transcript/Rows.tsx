import { Brain, ChevronRight, LoaderCircle, Wrench } from 'lucide-react';
import { useState } from 'react';
import type { DisplayRow, ToolView } from '../../store/timeline/rows';
import { Markdown } from '../common/Markdown';
import { cx, Disclosure, duration, Pre } from '../common/ui';
import { t, useT } from '../../l10n/t';

// Values are the Chinese source keys; t() resolves them at render time.
const TOOL_OUTCOME: Record<string, string> = {
  invalidArguments: "参数无效",
  executionFailed: "执行失败",
  unknownTool: "未知工具",
  denied: "被拒绝",
  stopped: "已停止，没有执行",
  abandoned: "已在后台放弃，结果未保存",
  /// A worker's tool call still open when the worker ended.
  unfinished: "未结束",
};

export function UserRow({ text }: { text: string }) {
  useT();
  return (
    <div className="flex justify-end py-2">
      <div className="selectable max-w-[80%] rounded-lg bg-tile-hover px-3.5 py-2 text-base leading-chat whitespace-pre-wrap break-words text-ink">
        {text}
      </div>
    </div>
  );
}

export function AssistantRow({ text, streaming }: { text: string; streaming: boolean }) {
  useT();
  return (
    <div className="py-2">
      <Markdown text={text} streaming={streaming} />
    </div>
  );
}

export function ThinkingRow({ text, streaming }: { text: string; streaming: boolean }) {
  useT();
  return (
    <div className="py-1">
      <Disclosure
        defaultOpen={false}
        summary={
          <span className="inline-flex items-center gap-1.5">
            <Brain size={13} />
            {streaming ? t("思考中…") : t("思考")}
          </span>
        }
      >
        <div className="border-s-2 border-line ps-3 text-sm text-ink-3">
          <Markdown text={text} streaming={streaming} />
        </div>
      </Disclosure>
    </div>
  );
}

export function SystemRow({ tone, text, detail }: { tone: 'info' | 'warning' | 'error'; text: string; detail?: string }) {
  useT();
  const color = tone === 'error' ? 'text-error' : tone === 'warning' ? 'text-warning' : 'text-ink-3';
  return (
    <div className={cx('py-1.5 text-sm', color)}>
      {detail ? (
        <Disclosure summary={text}>
          <Pre>{detail}</Pre>
        </Disclosure>
      ) : (
        <span className="selectable">{text}</span>
      )}
    </div>
  );
}

function toolState(tool: ToolView): { text: string; tone: string } | null {
  if (tool.running) return null;
  if (tool.outcome && tool.outcome !== 'succeeded') return { text: TOOL_OUTCOME[tool.outcome] ? t(TOOL_OUTCOME[tool.outcome]!) : tool.outcome, tone: 'text-error' };
  if (tool.result?.isError) return { text: t("出错"), tone: 'text-error' };
  return tool.elapsedMs !== undefined ? { text: duration(tool.elapsedMs), tone: 'text-ink-4' } : null;
}

export function ToolLine({ tool }: { tool: ToolView }) {
  useT();
  const [open, setOpen] = useState(false);
  const state = toolState(tool);
  return (
    <div>
      <button
        type="button"
        onClick={() => setOpen(!open)}
        className="flex h-7 w-full items-center gap-2 rounded-xs px-1.5 text-start text-sm text-ink-3 hover:bg-tile"
      >
        <ChevronRight size={12} className={cx('shrink-0 transition-transform', open ? 'rotate-90' : '')} />
        {/* A worker's tool line has no arguments; its title may be a long command. */}
        <span className={cx('font-medium text-ink-2', tool.argumentsPreview ? 'shrink-0' : 'min-w-0 flex-1 truncate')}>{tool.name}</span>
        {tool.argumentsPreview && <span className="min-w-0 flex-1 truncate font-mono text-xs text-ink-4">{tool.argumentsPreview}</span>}
        {tool.running && <LoaderCircle size={13} className="shrink-0 animate-spin" />}
        {state && <span className={cx('shrink-0 text-xs', state.tone)}>{state.text}</span>}
      </button>
      {open && (
        <div className="mt-1 mb-2 ms-6 flex flex-col gap-1.5">
          <Pre>{tool.detail ?? tool.argumentsPreview}</Pre>
          {tool.result && (
            tool.result.preview.length > 0 ? (
              <Pre className={tool.result.isError ? 'text-error' : undefined}>
                {tool.result.preview}
                {tool.result.truncated ? t("\n…（结果已截断）") : ''}
              </Pre>
            ) : (
              // A present result with empty text is a genuinely empty
              // output — distinguishable from an absent preview.
              <div className="text-xs text-ink-4">{t("（无输出）")}</div>
            )
          )}
          {!tool.result && !tool.running && tool.live && <div className="text-xs text-ink-4">{t("结果在回合结束后从历史读取")}</div>}
        </div>
      )}
    </div>
  );
}

/// Consecutive read-only tools (and the thinking between them); groups of
/// up to 4 tools open by default.
export function ToolGroup({ tools, rows }: { tools: ToolView[]; rows: DisplayRow[] }) {
  useT();
  const [open, setOpen] = useState(tools.length <= 4);
  const running = tools.some(tool => tool.running);
  return (
    <div className="py-1">
      <button
        type="button"
        onClick={() => setOpen(!open)}
        className="flex h-7 items-center gap-2 rounded-xs px-1.5 text-sm text-ink-3 hover:text-ink"
      >
        <Wrench size={13} />
        {running ? t("正在读取条目（当前数：{{v0}}）", { v0: tools.length }) : t("已读取条目数：{{v0}}", { v0: tools.length })}
        <ChevronRight size={12} className={cx('transition-transform', open ? 'rotate-90' : '')} />
      </button>
      {open && (
        <div className="ms-2 border-s border-line ps-1.5">
          {rows.map(row =>
            row.kind === 'tool' ? (
              <ToolLine key={row.key} tool={row.tool} />
            ) : row.kind === 'thinking' ? (
              <div key={row.key} className="ps-1.5">
                <ThinkingRow text={row.text} streaming={row.streaming} />
              </div>
            ) : null,
          )}
        </div>
      )}
    </div>
  );
}


import { useMemo, useState } from 'react';
import type { ContextMapView } from '../../protocol/generated/ContextMapView';
import type { LastSent } from '../../protocol/generated/LastSent';
import type { MapItem } from '../../protocol/generated/MapItem';
import { cx } from '../common/ui';
import { percent, tokenCount } from './ContextBudget';
import { tilesOf, type Tile } from './treemap';
import { t, useLanguage, useT } from '../../l10n/t';

// The map is laid out on the inspector's content width (--ds-inspector-width
// 380px less the block's padding and the panel's border) and drawn in percent.
const W = 355, H = 170;
const ROWS = 8;

const color = (kind: string) => `var(--ds-map-${kind})`;
// UI text numbers: Intl in the active locale — grouping separators, decimal
// marks and percent placement all follow the language, not en habits.
// Precision contract preserved: compact drops trailing zeros, share keeps
// exactly one decimal digit.
const compactFormat = () =>
  new Intl.NumberFormat(useLanguage.getState().language === 'zh' ? 'zh-Hans' : 'en-US', { notation: 'compact', maximumFractionDigits: 1 });
const percentFormat = () =>
  new Intl.NumberFormat(useLanguage.getState().language === 'zh' ? 'zh-Hans' : 'en-US', { style: 'percent', minimumFractionDigits: 1, maximumFractionDigits: 1 });
const compact = (n: number) => compactFormat().format(n);
const share = (part: number, whole: number) => percentFormat().format(part / Math.max(1, whole));
const itemName = (it: MapItem) => (it.count > 1 ? `${it.name} ×${it.count}` : it.name);


type Focus = { kind: string } | { item: MapItem } | null;

function tileText(tile: Tile, view: ContextMapView, labels: Map<string, string>): { name: string; value: string; title: string } {
  if (tile.free) {
    const room = view.capacity - view.estimate;
    const short = view.estimate + view.safetyMargin + view.toolReserve > view.capacity;
    const name = t("未用 {{v0}} · {{v1}}", { v0: compact(room), v1: short ? t("不足预留") : share(room, view.capacity) });
    return { name, value: '', title: t("未用 {{v0}} tokens（含估算误差与工具预留）· {{v1}}", { v0: tokenCount(room), v1: share(room, view.capacity) }) };
  }
  const label = labels.get(tile.kind) ?? tile.kind;
  const name = tile.item ? itemName(tile.item) : tile.key === tile.kind ? label : t("其他条目数：{{v0}}", { v0: tile.its.length });
  // in a narrow tile the common "调用 " would take all the room the tool's name needs
  return {
    name: name.replace(/^\u8c03\u7528\s/, ''),  // strips the kernel's fixed protocol label prefix, not UI copy — protocol payloads are never localized
    value: `${compact(tile.tokens)} · ${label}`,
    title: t("{{v0}} · {{v1}} · {{v2}} tokens · 占预测 {{v3}}", { v0: label, v1: name, v2: tokenCount(Math.round(tile.tokens)), v3: share(tile.tokens, view.estimate) }),
  };
}

function Dot({ kind }: { kind: string }) {
  useT();
  return <i className="inline-block size-2 shrink-0 rounded-full" style={{ background: color(kind) }} />;
}

function Spark({ series, capacity, compressAt }: { series: number[]; capacity: number; compressAt: number }) {
  useT();
  const SW = 331, SH = 34, pad = 3;
  const peak = Math.max(...series, 1);
  const top = compressAt && peak > compressAt * 0.6 ? Math.max(compressAt, peak) : peak * 1.2;
  const x = (i: number) => pad + (i / (series.length - 1)) * (SW - pad * 2);
  const y = (n: number) => SH - pad - (n / top) * (SH - pad * 2);
  const points = series.map((p, i) => `${x(i).toFixed(1)},${y(p).toFixed(1)}`);
  const last = series.length - 1;
  return (
    <svg viewBox={`0 0 ${SW} ${SH}`} className="h-[34px] w-full" role="img" aria-label={t("最近请求的输入预测")}>
      {compressAt > 0 && compressAt <= top && (
        <line x1={0} x2={SW} y1={y(compressAt)} y2={y(compressAt)} stroke="var(--ds-error)" strokeWidth={1} strokeDasharray="3 3">
          <title>{t("压缩提醒线（占用 90%）：输入预测约 {{v0}}（按当前估算误差折算；容量 {{v1}}）", { v0: tokenCount(compressAt), v1: tokenCount(capacity) })}</title>
        </line>
      )}
      <path d={`M${points[0]} L${points.slice(1).join(' L')} L${x(last).toFixed(1)},${SH} L${x(0).toFixed(1)},${SH} Z`} fill="var(--ds-ink-3)" fillOpacity={0.14} />
      <polyline points={points.join(' ')} fill="none" stroke="var(--ds-ink-3)" strokeWidth={1.5} strokeLinejoin="round" />
      {series.map((p, i) => (
        <circle key={i} cx={x(i)} cy={y(p)} r={i === last ? 3.5 : 2.5} fill={i === last ? 'var(--ds-panel)' : 'transparent'} stroke={i === last ? 'var(--ds-ink)' : 'none'} strokeWidth={1.6}>
          <title>{i === last ? t("上次请求的输入预测：{{v0}} tokens", { v0: tokenCount(p) }) : t("请求序号 {{v0}} 的输入预测：{{v1}} tokens", { v0: i + 1, v1: tokenCount(p) })}</title>
        </circle>
      ))}
    </svg>
  );
}

function lastRequest(last: LastSent | null) {
  if (!last) return { hit: undefined as number | undefined };
  const actual = last.actualInput;
  return {
    hit: actual !== null && actual > 0 && last.cachedRead !== null ? last.cachedRead / actual : undefined,
  };
}

/// The next request as the budget sees it: its size against the capacity, what
/// it is made of (class by class, item by item) and how the session grew.
export function ContextMap({ view }: { view: ContextMapView }) {
  useT();
  const [focus, setFocus] = useState<Focus>(null);
  const [only, setOnly] = useState<string | null>(null);
  const [all, setAll] = useState(false);
  const labels = useMemo(() => new Map(view.classes.map(c => [c.key as string, c.label])), [view]);
  const tiles = useMemo(() => tilesOf(view.classes, view.estimate, view.capacity, W, H), [view]);
  const rows = useMemo(
    () => view.classes
      .filter(c => !only || c.key === only)
      .flatMap(c => c.items.map(item => ({ kind: c.key as string, item })))
      .sort((a, b) => b.item.tokens - a.item.tokens),
    [view, only],
  );
  const most = Math.max(1, ...rows.map(r => r.item.tokens));
  const dim = (tile: Tile) => (!focus ? false : 'kind' in focus ? tile.kind !== focus.kind : !tile.its.includes(focus.item));
  const last = lastRequest(view.last);
  const C = view.capacity;
  let left = C;
  const seg = (n: number) => {
    const part = Math.min(n, left);
    left -= part;
    return (part * 100) / C;
  };
  // the estimate and its margin are the occupancy; the tool reserve only enters the send check
  const used = seg(view.estimate), margin = seg(view.safetyMargin), reserve = seg(view.toolReserve);
  const hatch = (c: string) => `repeating-linear-gradient(-45deg, ${c} 0 2px, transparent 2px 5px)`;
  return (
    <div className="flex flex-col gap-3 text-xs text-ink-2">
      <div className="flex items-start gap-3">
        <div className="min-w-0 flex-1">
          <div className="text-ink-3">{t("输入预测")}</div>
          <div className="flex items-baseline gap-1 whitespace-nowrap">
            <b className={cx('text-[22px] leading-tight font-semibold tracking-tight', view.zone === 'high' ? 'text-error' : view.zone === 'warning' ? 'text-warning' : 'text-ink')}>{tokenCount(view.estimate)}</b>
            <span className="text-ink-3">/ {tokenCount(C)}</span>
          </div>
          {!view.last ? (
            <div className="mt-0.5 text-ink-4">{t("尚无请求")}</div>
          ) : view.last.actualInput !== null ? (
            <div className="mt-0.5 text-ink-3">{t("上次请求实际输入 ")}{tokenCount(view.last.actualInput)}</div>
          ) : null}
        </div>
        <div className="w-[128px] shrink-0">
          <div className="text-ink-3">{t("上次缓存读取")}</div>
          <b className="text-[22px] leading-tight font-semibold text-ink">{last.hit === undefined ? t("未知") : percent(last.hit)}</b>
          <div className="mt-1 h-1.5 overflow-hidden rounded-full bg-tile-active">
            <i className="block h-full bg-ink-3" style={{ width: `${(last.hit ?? 0) * 100}%` }} />
          </div>
          <div className="mt-0.5 text-ink-4">
            {!view.last
              ? t("尚无请求")
              : [
                  view.last.cachedRead === null ? t("缓存读取未报告") : t("缓存读取 {{v0}}", { v0: tokenCount(view.last.cachedRead) }),
                  view.last.cachedCreated === null ? t("缓存创建未报告") : t("缓存创建 {{v0}}", { v0: tokenCount(view.last.cachedCreated) }),
                ].join(t(" · "))}
          </div>
        </div>
      </div>
      <div>
        <div className="relative flex h-2 overflow-hidden rounded-full bg-tile-active">
          <i className="h-full" style={{ width: `${used}%`, background: 'var(--ds-ink-3)' }} />
          <i className="h-full" style={{ width: `${margin}%`, background: hatch('var(--ds-ink-3)') }} title={t("估算误差 {{v0}}", { v0: tokenCount(view.safetyMargin) })} />
          <i className="h-full" style={{ width: `${reserve}%`, background: hatch('var(--ds-ink-4)') }} title={t("工具预留 {{v0}}（只用于发送检查）", { v0: tokenCount(view.toolReserve) })} />
          {[view.warningOccupancy, view.compressionOccupancy].map((p, i) => (
            // inset-inline-start shares one logical coordinate system with the
            // flex-flow fill segments — in RTL both flip direction together,
            // so a 90% tick always overlays the 90% fill position.
            <i key={i} className="absolute top-0 h-full w-[2px]" style={{ insetInlineStart: `${p * 100}%`, background: i ? 'var(--ds-error)' : 'var(--ds-warning)' }} title={i ? t("占用 {{v0}}%（需要压缩）", { v0: Math.round(p * 100) }) : t("占用 {{v0}}%", { v0: Math.round(p * 100) })} />
          ))}
        </div>
        {view.headroomRequests !== null && (
          <div className="mt-1 text-ink-4">
            {view.headroomRequests === 0 ? t("下一次请求就可能让占用超过 90%") : t("占用超过 90% 前的请求数（约）：{{v0}}", { v0: view.headroomRequests })}
          </div>
        )}
        {view.estimate + view.safetyMargin + view.toolReserve > C && (
          <div className="mt-1 text-error">
            {view.estimate > C ? t("输入预测超出有效输入容量 {{v0}} tokens", { v0: tokenCount(view.estimate - C) }) : t("剩余空间不足估算误差与工具预留，不能按普通请求发送")}
          </div>
        )}
      </div>
      <div className="relative w-full" style={{ height: H }}>
        {tiles.map(tile => {
          const text = tileText(tile, view, labels);
          const bare = tile.w < 54 || tile.h < 30;
          const low = !bare && tile.h < 46;
          const k = tile.free ? 'var(--ds-ink)' : color(tile.kind);
          const pc = (a: number, b: number) => +((a / b) * 100).toFixed(3);
          return (
            <div
              key={tile.key}
              title={text.title}
              onPointerEnter={() => setFocus(tile.item ? { item: tile.item } : tile.kind ? { kind: tile.kind } : null)}
              onPointerLeave={() => setFocus(null)}
              className="absolute box-border flex flex-col gap-px overflow-hidden rounded-[7px] transition-opacity"
              style={{
                left: `calc(${pc(tile.x, W)}% + 1.5px)`,
                top: `calc(${pc(tile.y, H)}% + 1.5px)`,
                width: `max(0px, calc(${pc(tile.w, W)}% - 3px))`,
                height: `max(0px, calc(${pc(tile.h, H)}% - 3px))`,
                padding: bare ? 0 : low ? '5px 9px' : '7px 9px',
                opacity: dim(tile) ? 0.32 : 1,
                background: tile.free
                  ? 'repeating-linear-gradient(-45deg, color-mix(in srgb, var(--ds-ink) 5.5%, transparent) 0 1px, transparent 1px 6px)'
                  : `color-mix(in srgb, ${k} ${bare ? 30 : 11}%, var(--ds-panel))`,
                boxShadow: `inset 0 0 0 1px color-mix(in srgb, ${k} ${tile.free ? 9 : 24}%, transparent)`,
              }}
            >
              {!bare && (
                <b className="overflow-hidden text-[11.5px] leading-tight font-medium text-ellipsis whitespace-nowrap" style={{ color: tile.free ? 'var(--ds-ink-3)' : `color-mix(in srgb, ${k} 50%, var(--ds-ink))` }}>{text.name}</b>
              )}
              {!bare && !low && text.value && (
                <span className="overflow-hidden text-[10.5px] leading-tight text-ellipsis whitespace-nowrap" style={{ color: `color-mix(in srgb, ${k} 42%, var(--ds-ink-3))` }}>{text.value}</span>
              )}
            </div>
          );
        })}
      </div>
      <div className="flex flex-col gap-0.5" onPointerLeave={() => setFocus(null)}>
        {view.classes.map(c => (
          <button
            key={c.key}
            type="button"
            aria-pressed={only === c.key}
            title={t("{{v0}}：点击只看这一类的条目", { v0: c.label })}
            onPointerEnter={() => setFocus({ kind: c.key })}
            onClick={() => setOnly(only === c.key ? null : c.key)}
            className={cx('flex h-6 items-center gap-2 rounded-3xs px-1.5 text-start hover:bg-tile-hover', only === c.key && 'bg-tile-active')}
          >
            <Dot kind={c.key} />
            <span className="min-w-0 flex-1 truncate text-ink-2">{c.label}</span>
            <span className="text-ink-3">{tokenCount(c.tokens)}</span>
            <span className="w-12 text-end text-ink-4">{share(c.tokens, view.estimate)}</span>
          </button>
        ))}
      </div>
      <div className="flex flex-col gap-0.5" onPointerLeave={() => setFocus(null)}>
        <div className="flex items-center text-ink-3">
          <span className="flex-1">{only ? t("条目 · {{v0}}", { v0: labels.get(only) }) : t("条目")}</span>
          <span className="text-ink-4">{t("条目数：{{v0}}", { v0: rows.length })}</span>
        </div>
        {(all ? rows : rows.slice(0, ROWS)).map(({ kind, item }) => (
          <div key={kind + item.name} className="flex h-6 items-center gap-2 px-1.5" onPointerEnter={() => setFocus({ item })}>
            <Dot kind={kind} />
            <span className="min-w-0 flex-1 truncate" title={item.name}>{item.name}</span>
            {item.count > 1 && <span className="text-ink-4">×{item.count}</span>}
            <span className="h-1 w-14 shrink-0 overflow-hidden rounded-full bg-tile-active">
              <i className="block h-full" style={{ width: `${Math.max(2, (item.tokens / most) * 100)}%`, background: color(kind) }} />
            </span>
            <span className="w-14 text-end text-ink-3">{tokenCount(item.tokens)}</span>
          </div>
        ))}
        {rows.length > ROWS && (
          <button type="button" className="h-6 self-start px-1.5 text-ink-3 hover:text-ink" onClick={() => setAll(!all)}>
            {all ? t("收起") : t("显示全部条目（总数：{{v0}}）", { v0: rows.length })}
          </button>
        )}
      </div>
      {view.series.length >= 2 && (
        <div>
          <div className="text-ink-3">{t("最近请求的输入预测（请求数：{{v0}}）", { v0: view.series.length })}</div>
          <Spark series={view.series} capacity={C} compressAt={view.compressAt} />
        </div>
      )}
    </div>
  );
}

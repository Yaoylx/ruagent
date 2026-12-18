// The layout of the context map: ported from magpie's `squarify` and `tilesOf`.
//
//   Source:    https://github.com/yetone/magpie
//   Commit:    e5c2eb9415011e668b20baca25f364bc47402d6b
//   File:      internal/gui/assets/context.js (squarify :273-307, tilesOf :321-393)
//   License:   MIT
//   Copyright (c) 2026 yetone
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the "Software"), to deal
// in the Software without restriction, including without limitation the rights
// to use, copy, modify, merge, publish, distribute, sublicense, and/or sell
// copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in all
// copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER
// LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM,
// OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE
// SOFTWARE.
//
// Changes: typed; the classes and items are ruagent's (`MapClass`, `MapItem`)
// and the window is the effective input capacity; no animation.

import type { MapClass } from '../../protocol/generated/MapClass';
import type { MapItem } from '../../protocol/generated/MapItem';

type Placed<T> = { a: T; x: number; y: number; w: number; h: number };

/// Squarified treemap: `vals` laid out in the rectangle, largest first.
function squarify<T extends { v: number }>(vals: T[], x: number, y: number, w: number, h: number): Placed<T>[] {
  const out: Placed<T>[] = [];
  vals = vals.filter(a => a.v > 0);
  const total = vals.reduce((s, a) => s + a.v, 0);
  if (!total || w <= 0 || h <= 0) return out;
  const k = (w * h) / total;
  const worst = (row: T[], side: number) => {
    let sum = 0, hi = 0, lo = Infinity;
    for (const a of row) {
      const s = a.v * k;
      sum += s;
      hi = Math.max(hi, s);
      lo = Math.min(lo, s);
    }
    return Math.max((side * side * hi) / (sum * sum), (sum * sum) / (side * side * lo));
  };
  const lay = (row: T[]) => {
    const sum = row.reduce((s, a) => s + a.v * k, 0);
    if (w >= h) {
      const cw = sum / h;
      let cy = y;
      for (const a of row) {
        const ch = (a.v * k) / cw;
        out.push({ a, x, y: cy, w: cw, h: ch });
        cy += ch;
      }
      x += cw;
      w -= cw;
    } else {
      const rh = sum / w;
      let cx = x;
      for (const a of row) {
        const cw = (a.v * k) / rh;
        out.push({ a, x: cx, y, w: cw, h: rh });
        cx += cw;
      }
      y += rh;
      h -= rh;
    }
  };
  let row: T[] = [];
  for (const a of vals) {
    const side = Math.min(w, h);
    if (!row.length || worst([...row, a], side) <= worst(row, side)) {
      row.push(a);
      continue;
    }
    lay(row);
    row = [a];
  }
  if (row.length) lay(row);
  return out;
}

export type Tile = {
  /// Stays across draws.
  key: string;
  /// The class it belongs to; '' for the free tile.
  kind: string;
  free?: boolean;
  /// The item it shows, or the items it gathers (`its`).
  item?: MapItem;
  its: MapItem[];
  tokens: number;
  x: number;
  y: number;
  w: number;
  h: number;
};

const TILE_MIN = 1500, TILE_MAX = 12, TILE_FLOOR = 700, TILE_SIDE = 16;

/// The map on W×H px: the used share and the free space side by side along
/// the long side (the used share eased, share^0.35: a window 1% full still has
/// room to read its tiles), the classes squarified in the used part, a class's
/// items in the class. An item too small to read goes in one tile with the
/// class's other small ones; a class too small for its items is one tile.
export function tilesOf(classes: MapClass[], used: number, window: number, W: number, H: number): Tile[] {
  const scale = Math.max(window, used, 1);
  const across = W >= H;
  const long = across ? W : H;
  let usedLen = long;
  if (used < scale) usedLen = Math.min(long, Math.max(long * Math.pow(used / scale, 0.35), Math.min(long, 36)));
  const tiles: Tile[] = [];
  const parts = classes.filter(c => c.tokens > 0);
  const ur: [number, number, number, number] = across ? [0, 0, usedLen, H] : [0, 0, W, usedLen];
  // A tile is never laid smaller than TILE_FLOOR px² (a sliver can't be
  // pointed at): its value raised to that share of the rect it is in.
  const floored = <T extends { v: number }>(vals: T[], area: number): T[] => {
    const sum = vals.reduce((s, a) => s + a.v, 0);
    const lo = (sum * TILE_FLOOR) / Math.max(1, area);
    return vals.map(a => ({ ...a, v: Math.max(a.v, lo) }));
  };
  // And a class's tile is TILE_SIDE px across both ways: one too thin has its
  // value raised by as much and the classes are laid again.
  const partVals = floored(parts.map(c => ({ v: c.tokens, c })), ur[2] * ur[3]);
  let partRects = squarify(partVals, ...ur);
  for (let n = 0; n < 8; n++) {
    const thin = partRects.filter(r => Math.min(r.w, r.h) < TILE_SIDE);
    if (!thin.length) break;
    for (const r of thin) r.a.v *= (TILE_SIDE / Math.max(1, Math.min(r.w, r.h))) * 1.05;
    partRects = squarify(partVals, ...ur);
  }
  for (const r of partRects) {
    const c = r.a.c;
    const items = c.items.filter(it => it.tokens > 0).sort((a, b) => b.tokens - a.tokens);
    const isum = items.reduce((s, it) => s + it.tokens, 0);
    const area = r.w * r.h;
    const whole = (): Tile => ({ key: c.key, kind: c.key, its: items, tokens: c.tokens, x: r.x, y: r.y, w: r.w, h: r.h });
    if (!items.length || area < TILE_MIN * 2) {
      tiles.push(whole());
      continue;
    }
    // An item's share of the class's tokens, its tile's share of the rect.
    const kept: MapItem[] = [], rest: MapItem[] = [];
    for (const it of items) {
      if (kept.length < TILE_MAX && (it.tokens / isum) * area >= TILE_MIN) kept.push(it);
      else rest.push(it);
    }
    type Val = { v: number; it?: MapItem; rest?: MapItem[] };
    const vals: Val[] = kept.map(it => ({ v: it.tokens, it }));
    if (rest.length === 1 && !kept.length) vals.push({ v: rest[0]!.tokens, it: rest[0]! });
    else if (rest.length) vals.push({ v: rest.reduce((s, it) => s + it.tokens, 0), rest });
    // A class whose items would leave one a strip too thin to read or point at
    // is one tile.
    const laid = squarify(floored(vals, area), r.x, r.y, r.w, r.h);
    if (laid.some(q => Math.min(q.w, q.h) < 14)) {
      tiles.push(whole());
      continue;
    }
    for (const q of laid) {
      const it = q.a.it;
      const its = it ? [it] : q.a.rest!;
      tiles.push({
        key: c.key + '\u0000' + (it ? it.name : '\u0001rest'),
        kind: c.key,
        item: it,
        its,
        tokens: (its.reduce((s, y) => s + y.tokens, 0) / isum) * c.tokens,
        x: q.x, y: q.y, w: q.w, h: q.h,
      });
    }
  }
  if (used < scale) {
    const fr = across ? [usedLen, 0, W - usedLen, H] : [0, usedLen, W, H - usedLen];
    tiles.push({ key: '\u0000free', kind: '', free: true, its: [], tokens: scale - used, x: fr[0]!, y: fr[1]!, w: fr[2]!, h: fr[3]! });
  }
  return tiles;
}

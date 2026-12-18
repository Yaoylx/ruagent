import type { HistoryItem, HistoryRow } from './types';

/// Rows of one message share a message id; `sort` is id × SCALE plus the
/// row's place in the message (1…), a compression point id × SCALE.
export const SCALE = 1000;

export function messageSort(messageId: number, last = false): number {
  return messageId * SCALE + (last ? SCALE - 1 : 1);
}

/// A page in display order → items with stable keys. A compression point
/// belongs before the next message; at the end of a page it belongs before
/// the message after the page's last one.
export function projectPage(rows: HistoryRow[]): HistoryItem[] {
  const items: HistoryItem[] = [];
  let points: Extract<HistoryRow, { kind: 'compressionPoint' }>[] = [];
  const counts = new Map<number, number>();
  for (const row of rows) {
    if (row.kind === 'compressionPoint') {
      points.push(row);
      continue;
    }
    const id = row.messageId;
    for (const point of points) items.push({ key: `c:${point.blockId}`, sort: id * SCALE, row: point });
    points = [];
    const index = (counts.get(id) ?? 0) + 1;
    counts.set(id, index);
    items.push({ key: `m:${id}:${index}`, sort: id * SCALE + index, row });
  }
  const last = items.at(-1);
  const after = last ? Math.floor(last.sort / SCALE) + 1 : 0;
  for (const point of points) items.push({ key: `c:${point.blockId}`, sort: after * SCALE, row: point });
  return items;
}

/// Existing rows and a newly fetched page, by key, in order.
export function mergeHistory(existing: HistoryItem[], incoming: HistoryItem[]): HistoryItem[] {
  const byKey = new Map(existing.map(item => [item.key, item]));
  for (const item of incoming) byKey.set(item.key, item);
  return [...byKey.values()].sort((a, b) => a.sort - b.sort);
}

export function compressionBlocks(items: HistoryItem[]): string[] {
  return items.flatMap(item => (item.row.kind === 'compressionPoint' ? [item.row.blockId] : []));
}

export function maxSort(items: HistoryItem[]): number {
  return items.at(-1)?.sort ?? 0;
}

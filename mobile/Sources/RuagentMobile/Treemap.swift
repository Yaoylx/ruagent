import Foundation

// Swift port of desktop/src/ui/inspector/treemap.ts, itself a port of
// magpie's squarify/tilesOf.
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
// Changes: typed (desktop) → Swift structs; same algorithm, same constants.

public struct MapItemData: Sendable, Equatable {
    public var name: String
    public var count: Int
    public var tokens: UInt64
    public init(name: String, count: Int, tokens: UInt64) {
        self.name = name; self.count = count; self.tokens = tokens
    }
}

public struct MapClassData: Sendable, Equatable {
    public var key: String
    public var label: String
    public var tokens: UInt64
    public var items: [MapItemData]
    public init(key: String, label: String, tokens: UInt64, items: [MapItemData]) {
        self.key = key; self.label = label; self.tokens = tokens; self.items = items
    }
}

public struct Tile: Sendable, Equatable {
    /// Stays across draws.
    public var key: String
    /// The class it belongs to; "" for the free tile.
    public var kind: String
    public var free: Bool = false
    /// The item it shows, or the items it gathers (`its`).
    public var item: MapItemData?
    public var its: [MapItemData] = []
    public var tokens: Double
    public var x: Double
    public var y: Double
    public var w: Double
    public var h: Double
}

private struct Placed<A> {
    var a: A
    var x: Double; var y: Double; var w: Double; var h: Double
}

private struct Val<A> {
    var v: Double
    var payload: A
}

/// Squarified treemap: `vals` laid out in the rectangle, largest first.
private func squarify<A>(
    _ input: [Val<A>], x0: Double, y0: Double, w0: Double, h0: Double
) -> [Placed<Val<A>>] {
    var out: [Placed<Val<A>>] = []
    let vals = input.filter { $0.v > 0 }
    let total = vals.reduce(0.0) { $0 + $1.v }
    var x = x0, y = y0, w = w0, h = h0
    guard total > 0, w > 0, h > 0 else { return out }
    let k = (w * h) / total
    func worst(_ row: [Val<A>], _ side: Double) -> Double {
        var sum = 0.0, hi = 0.0, lo = Double.infinity
        for a in row {
            let s = a.v * k
            sum += s
            hi = max(hi, s)
            lo = min(lo, s)
        }
        return max((side * side * hi) / (sum * sum), (sum * sum) / (side * side * lo))
    }
    func lay(_ row: [Val<A>]) {
        let sum = row.reduce(0.0) { $0 + $1.v * k }
        if w >= h {
            let cw = sum / h
            var cy = y
            for a in row {
                let ch = (a.v * k) / cw
                out.append(Placed(a: a, x: x, y: cy, w: cw, h: ch))
                cy += ch
            }
            x += cw
            w -= cw
        } else {
            let rh = sum / w
            var cx = x
            for a in row {
                let cw = (a.v * k) / rh
                out.append(Placed(a: a, x: cx, y: y, w: cw, h: rh))
                cx += cw
            }
            y += rh
            h -= rh
        }
    }
    var row: [Val<A>] = []
    for a in vals {
        let side = min(w, h)
        if row.isEmpty || worst(row + [a], side) <= worst(row, side) {
            row.append(a)
            continue
        }
        lay(row)
        row = [a]
    }
    if !row.isEmpty { lay(row) }
    return out
}

private let TILE_MIN = 1500.0, TILE_MAX = 12, TILE_FLOOR = 700.0, TILE_SIDE = 16.0

/// Exact port of the desktop `tilesOf` comment: the used share and the free
/// space side by side along the long side (used share eased, share^0.35),
/// classes squarified in the used part, items in the class, small items
/// gathered into one tile, too-small classes one tile.
public func tilesOf(
    classes: [MapClassData], used: Double, window: Double, W: Double, H: Double
) -> [Tile] {
    let scale = max(window, used, 1)
    let across = W >= H
    let long = across ? W : H
    var usedLen = long
    if used < scale {
        usedLen = min(long, max(long * pow(used / scale, 0.35), min(long, 36)))
    }
    var tiles: [Tile] = []
    let parts = classes.filter { $0.tokens > 0 }
    let ur: (x: Double, y: Double, w: Double, h: Double) =
        across ? (0, 0, usedLen, H) : (0, 0, W, usedLen)

    func floored<T>(_ vals: [(v: Double, t: T)], area: Double) -> [(v: Double, t: T)] {
        let sum = vals.reduce(0.0) { $0 + $1.v }
        let lo = (sum * TILE_FLOOR) / max(1, area)
        return vals.map { (max($0.v, lo), $0.t) }
    }

    struct ClassVal { var tokens: Double; let c: MapClassData }
    let flooredParts = floored(parts.map { (Double($0.tokens), $0) }, area: ur.w * ur.h)
    var partVals = flooredParts.map { Val(v: $0.v, payload: ClassVal(tokens: $0.v, c: $0.t)) }
    var partRects = squarify(partVals, x0: ur.x, y0: ur.y, w0: ur.w, h0: ur.h)
    for _ in 0..<8 {
        let thin = partRects.filter { min($0.w, $0.h) < TILE_SIDE }
        if thin.isEmpty { break }
        partVals = partVals.map { val in
            var v = val
            if let rect = partRects.first(where: { $0.a.payload.c.key == val.payload.c.key }),
               min(rect.w, rect.h) < TILE_SIDE {
                v.v *= (TILE_SIDE / max(1, min(rect.w, rect.h))) * 1.05
                v.payload.tokens = v.v
            }
            return v
        }
        partRects = squarify(partVals, x0: ur.x, y0: ur.y, w0: ur.w, h0: ur.h)
    }
    for r in partRects {
        let c = r.a.payload.c
        let items = c.items.filter { $0.tokens > 0 }.sorted { $0.tokens > $1.tokens }
        let isum = items.reduce(UInt64(0)) { $0 + $1.tokens }
        let area = r.w * r.h
        func whole() -> Tile {
            Tile(key: c.key, kind: c.key, its: items, tokens: Double(c.tokens),
                 x: r.x, y: r.y, w: r.w, h: r.h)
        }
        if items.isEmpty || area < TILE_MIN * 2 {
            tiles.append(whole())
            continue
        }
        var kept: [MapItemData] = [], rest: [MapItemData] = []
        for it in items {
            if kept.count < TILE_MAX && (Double(it.tokens) / Double(isum)) * area >= TILE_MIN {
                kept.append(it)
            } else {
                rest.append(it)
            }
        }
        enum ItemVal { case item(MapItemData); case rest([MapItemData]) }
        var vals: [Val<ItemVal>] = kept.map { Val(v: Double($0.tokens), payload: .item($0)) }
        if rest.count == 1 && kept.isEmpty {
            vals.append(Val(v: Double(rest[0].tokens), payload: .item(rest[0])))
        } else if !rest.isEmpty {
            vals.append(Val(v: Double(rest.reduce(UInt64(0)) { $0 + $1.tokens }), payload: .rest(rest)))
        }
        let flooredVals = floored(vals.map { ($0.v, $0.payload) }, area: area)
            .map { Val(v: $0.v, payload: $0.t) }
        let laid = squarify(flooredVals, x0: r.x, y0: r.y, w0: r.w, h0: r.h)
        if laid.contains(where: { min($0.w, $0.h) < 14 }) {
            tiles.append(whole())
            continue
        }
        for q in laid {
            let its: [MapItemData]
            let it: MapItemData?
            switch q.a.payload {
            case let .item(one): it = one; its = [one]
            case let .rest(many): it = nil; its = many
            }
            tiles.append(Tile(
                key: c.key + "\u{0}" + (it?.name ?? "\u{1}rest"),
                kind: c.key,
                item: it,
                its: its,
                tokens: (Double(its.reduce(UInt64(0)) { $0 + $1.tokens }) / Double(isum)) * Double(c.tokens),
                x: q.x, y: q.y, w: q.w, h: q.h))
        }
    }
    if used < scale {
        let fr: (x: Double, y: Double, w: Double, h: Double) =
            across ? (usedLen, 0, W - usedLen, H) : (0, usedLen, W, H - usedLen)
        tiles.append(Tile(
            key: "\u{0}free", kind: "", free: true, its: [], tokens: scale - used,
            x: fr.x, y: fr.y, w: fr.w, h: fr.h))
    }
    return tiles
}

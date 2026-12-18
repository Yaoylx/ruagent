import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

/// iphone-loading-remaining-20261208 §4 / iphone-loading-design-20261203
/// §6/§8.5 + 2026-12 复审必修: the pure-data merge and projection machine
/// of the worker activity lookback. Every fixture is a REAL-shaped derived
/// file — fragment lines byte-encoded exactly like `src/worker/lookback/derived.rs`
/// writes them (`{"o":…,"u":…,"k":"…","i":…,"n":…,"d":…}` plus the
/// newline), pages cut backwards by byte budget exactly like the server's
/// paginator, and merge calls carry the request direction/before that a
/// legal conversation would have carried. No connection, no scheduler:
/// one feed, one assertion; the only loops are bounded `for` loops.

// MARK: fixtures — byte-exact derived-file emulation

/// Encode one fragment line EXACTLY like the server writer
/// (`src/worker/lookback/derived.rs`: fixed literal field order, the fragment
/// content as a complete JSON string, newline terminator included).
private func fragLine(o: UInt64, u: UInt64, k: String,
                      i: UInt64 = 0, n: UInt64 = 1, d: String) -> String {
    let encoded = (try? JSONValue.string(d).serialized()) ?? "\"\""
    return "{\"o\":\(o),\"u\":\(u),\"k\":\"\(k)\",\"i\":\(i),\"n\":\(n),\"d\":\(encoded)}\n"
}

/// A tool unit content exactly like `tool_content` (worker_derived.rs):
/// the same camelCase fields as the wire WorkerTool.
private func toolContent(id: String, title: String, status: Wire.ToolStatus,
                         readOnly: Bool = true) -> String {
    let encodedId = (try? JSONValue.string(id).serialized()) ?? "\"\""
    let encodedTitle = (try? JSONValue.string(title).serialized()) ?? "\"\""
    let encodedStatus = (try? JSONValue.string(status.rawValue).serialized()) ?? "\"\""
    return "{\"id\":\(encodedId),\"title\":\(encodedTitle),\"status\":\(encodedStatus),\"readOnly\":\(readOnly)}"
}

/// Split a unit content into fragments on CHARACTER boundaries so that
/// every encoded line stays within `limit` bytes — a simplified but
/// faithful version of the server's fragmentation.
private func fragLines(o: UInt64, u: UInt64, k: String,
                       content: String, budget: Int = 40) -> [String] {
    let single = fragLine(o: o, u: u, k: k, i: 0, n: 1, d: content)
    if single.utf8.count <= budget || content.isEmpty { return [single] }
    var nGuess = UInt64(max(1, content.count / max(1, budget / 4)))
    while true {
        var pieces: [String] = []
        var current = ""
        for ch in content {
            let trial = current + String(ch)
            let candidate = fragLine(o: o, u: u, k: k,
                                     i: UInt64(pieces.count), n: nGuess, d: trial)
            if candidate.utf8.count > budget, !current.isEmpty {
                pieces.append(current)
                current = String(ch)
            } else {
                current = trial
            }
        }
        pieces.append(current)
        let count = UInt64(pieces.count)
        if count == nGuess {
            return pieces.enumerated().map { index, piece in
                fragLine(o: o, u: u, k: k, i: UInt64(index), n: count, d: piece)
            }
        }
        nGuess = count
    }
}

/// One derived generation: append-only fragment lines, positions by
/// byte, backward pages by byte budget — the server's file shape and
/// paginator semantics in miniature.
private struct DerivedDoc {
    private(set) var raws: [String] = []
    private(set) var positions: [UInt64] = []
    private(set) var end: UInt64 = 0

    mutating func append(_ raw: String) {
        positions.append(end)
        raws.append(raw)
        end += UInt64(raw.utf8.count)
    }

    mutating func append(contentsOf lines: [String]) {
        for line in lines { append(line) }
    }

    /// The server page semantics: complete lines read backwards from
    /// `before` (the committed end when omitted), their summed raw
    /// bytes never exceeding `maxBytes`. `before` is always a line
    /// start here, exactly like legal client paging.
    func page(before: UInt64?, maxBytes: UInt64 = 65_536)
        -> (lines: [Wire.WorkerActivityLine], b: UInt64, e: UInt64) {
        let e = before ?? end
        var collected: [(pos: UInt64, raw: String)] = []
        var total: UInt64 = 0
        var index = positions.count - 1
        while index >= 0 {
            let pos = positions[index]
            defer { index -= 1 }
            guard pos < e else { continue }
            let raw = raws[index]
            let length = UInt64(raw.utf8.count)
            if total + length > maxBytes { break }
            total += length
            collected.insert((pos, raw), at: 0)
            if pos == 0 { break }
        }
        let b = collected.first?.pos ?? e
        return (collected.map { Wire.WorkerActivityLine(position: $0.pos, raw: $0.raw) }, b, e)
    }

    var lineCount: Int { raws.count }
}

/// A wire result for `doc`'s page, carrying the build facts the
/// fixtures control per scenario.
private func result(
    _ doc: DerivedDoc, before: UInt64? = nil,
    maxBytes: UInt64 = 65_536,
    derived: String = "gen-a",
    end: UInt64? = nil, readThrough: UInt64 = 1_000,
    complete: Bool = false,
    sourceMissing: Bool = false, neverStarted: Bool = false,
    sourceLen: UInt64? = nil,
    trailingPartial: Bool = false, eventsTruncated: Bool = false,
    sourceGap: Wire.WorkerSourceGap? = nil
) -> Wire.WorkerActivityResult {
    let page = doc.page(before: before, maxBytes: maxBytes)
    return Wire.WorkerActivityResult(
        lines: page.lines, b: page.b, e: page.e,
        end: end ?? doc.end, derived: derived, readThrough: readThrough,
        complete: complete, sourceMissing: sourceMissing,
        neverStarted: neverStarted, sourceLen: sourceLen ?? doc.end,
        trailingPartial: trailingPartial, eventsTruncated: eventsTruncated,
        sourceGap: sourceGap)
}

/// Every fragment line of `content` for a text/thinking unit.
private func textLines(o: UInt64, u: UInt64, kind: String = "text",
                       content: String, budget: Int = 40) -> [String] {
    fragLines(o: o, u: u, k: kind, content: content, budget: budget)
}

/// Projection of a merger, convenient for assertions.
private func projected(_ merger: WorkerActivityMerger) throws -> [WorkerLookbackEntry] {
    try WorkerLookbackProjection.project(lines: merger.mergedLines())
}

/// The merge helpers encode the honest conversation shape: a `.tail`
/// merge carries no before and the page must satisfy `e == end`; a
/// `.backward`/`.fill` merge carries exactly the `before` the page was
/// read at (`e`). Tests that need a mismatch construct it explicitly.
@discardableResult
private func mergeTail(_ merger: inout WorkerActivityMerger,
                       _ page: Wire.WorkerActivityResult,
                       seq: UInt64) throws -> WorkerLookbackMergeOutcome {
    try merger.merge(page, requestSeq: seq, direction: .tail, beforeSent: nil)
}

@discardableResult
private func mergeBackward(_ merger: inout WorkerActivityMerger,
                           _ page: Wire.WorkerActivityResult,
                           seq: UInt64) throws -> WorkerLookbackMergeOutcome {
    try merger.merge(page, requestSeq: seq, direction: .backward, beforeSent: page.e)
}

@discardableResult
private func mergeFill(_ merger: inout WorkerActivityMerger,
                       _ page: Wire.WorkerActivityResult,
                       seq: UInt64) throws -> WorkerLookbackMergeOutcome {
    try merger.merge(page, requestSeq: seq, direction: .fill, beforeSent: page.e)
}

// MARK: - generation replacement & atomic validation order

@Suite("worker activity lookback merge machine (§4/§8.5, revised)")
struct WorkerActivityLookbackMergeTests {

    /// 换代只看请求发起次序: 晚发请求的回包换代, 早发请求的回包再晚
    /// 到也整份丢弃, 绝不触发换代或污染新代。
    @Test func generationReplacementFollowsDispatchOrderNotArrival() throws {
        var genA = DerivedDoc()
        genA.append(contentsOf: textLines(o: 0, u: 0, content: "旧代内容甲"))
        var genB = DerivedDoc()
        genB.append(contentsOf: textLines(o: 0, u: 0, content: "新代内容乙"))

        // 到达次序颠倒: seq2(新代)先到, 建立 gen-b; seq1(旧代)后到,
        // 按发起次序它是过期代 —— 丢弃。
        var merger = WorkerActivityMerger()
        let firstOutcome = try mergeTail(&merger, result(genB, derived: "gen-b"), seq: 2)
        #expect(firstOutcome == .merged(generationReplaced: true))
        #expect(merger.derived == "gen-b")
        #expect(merger.establishedRequestSeq == 2)
        let staleOutcome = try mergeTail(&merger, result(genA, derived: "gen-a"), seq: 1)
        #expect(staleOutcome == .droppedStaleGeneration,
                "早发请求的回包再晚到也丢弃, 不触发换代")
        #expect(merger.derived == "gen-b", "新代不被污染")
        let entries = try projected(merger)
        #expect(entries.count == 1)
        if case let .text(text) = entries.first?.content {
            #expect(text == "新代内容乙")
        } else {
            Issue.record("expected the new generation's text entry")
        }

        // 正向次序: seq1 建立 gen-a, seq2 的 gen-b 到达时换代 —— 已存
        // 行和连续区间清空。
        var second = WorkerActivityMerger()
        _ = try mergeTail(&second, result(genA, derived: "gen-a"), seq: 1)
        #expect(second.hi == genA.end)
        let replaced = try mergeTail(&second, result(genB, derived: "gen-b"), seq: 2)
        #expect(replaced == .merged(generationReplaced: true))
        #expect(second.derived == "gen-b")
        #expect(second.hi == genB.end,
                "换代后连续区间来自新代, 不残留旧代长度")
        #expect(second.end == genB.end)
        let newEntries = try projected(second)
        if case let .text(text) = newEntries.first?.content {
            #expect(text == "新代内容乙", "换代后只投影新代内容")
        } else {
            Issue.record("expected text after replacement")
        }

        // 同代的更晚请求不是换代。
        var third = WorkerActivityMerger()
        _ = try mergeTail(&third, result(genA, derived: "gen-a"), seq: 1)
        let sameGen = try mergeTail(&third, result(genA, derived: "gen-a"), seq: 3)
        #expect(sameGen == .merged(generationReplaced: false), "同代响应不是换代")
    }

    /// 坏新代不清空旧代 (复审必修 1 的纯机层保证): 页校验先于换代
    /// 判断 —— 一份格式非法的回包连换代资格都没有, 在同一个合并
    /// 机实例上旧代的行、区间与事实原样保留。
    @Test func malformedNewGenerationNeverEvictsTheOldOne() throws {
        var genA = DerivedDoc()
        genA.append(contentsOf: textLines(o: 0, u: 0, content: "旧代的合法内容"))
        var merger = WorkerActivityMerger()
        _ = try mergeTail(&merger, result(genA, derived: "gen-a", readThrough: 5_000), seq: 1)
        let beforeDerived = merger.derived
        let beforeHi = merger.hi
        let beforeEnd = merger.end
        let beforeReadThrough = merger.readThrough
        let beforeLines = merger.mergedLines()

        // 坏新代: 行没有换行终止符 —— 格式非法。
        let badRaw = "{\"o\":0,\"u\":0,\"k\":\"text\",\"i\":0,\"n\":1,\"d\":\"坏新代\"}"
        let badPage = Wire.WorkerActivityResult(
            lines: [Wire.WorkerActivityLine(position: 0, raw: badRaw)],
            b: 0, e: UInt64(badRaw.utf8.count), end: UInt64(badRaw.utf8.count),
            derived: "gen-evil", readThrough: 9_000, complete: true,
            sourceMissing: false, neverStarted: false, sourceLen: nil,
            trailingPartial: false, eventsTruncated: false, sourceGap: nil)
        #expect(throws: WorkerLookbackMergeRejection.self) {
            try mergeTail(&merger, badPage, seq: 2)
        }
        // 同一个实例上: 旧代分毫未动。
        #expect(merger.derived == beforeDerived, "坏新代不能换代")
        #expect(merger.hi == beforeHi)
        #expect(merger.end == beforeEnd)
        #expect(merger.readThrough == beforeReadThrough, "坏包不推进任何事实")
        #expect(merger.mergedLines().map { "\($0.position):\($0.raw)" }
            == beforeLines.map { "\($0.position):\($0.raw)" },
                "坏新代的行一片也不落地")
        let entries = try projected(merger)
        if case let .text(text) = entries.first?.content {
            #expect(text == "旧代的合法内容", "旧内容完整可读")
        } else {
            Issue.record("the old generation must survive intact")
        }
    }

    // MARK: tool versions by u

    /// 同一工具两个 u 版本: 更大 u 的完整单元取代旧版本; 只到一部分
    /// 片的新 u 绝不顶掉已显示的旧完整版本; 迟到的旧 u 不回退; 不同
    /// u 的片绝不混拼。
    @Test func toolVersionsNewestCompleteWinsPartialNeverTopples() throws {
        var doc = DerivedDoc()
        let v0 = toolContent(id: "a", title: "读取 x", status: .inProgress)
        let v1 = toolContent(id: "a", title: "读取 x(进行中)", status: .inProgress)
        let v2 = toolContent(id: "a", title: "读取 x", status: .completed)
        doc.append(fragLine(o: 0, u: 0, k: "tool", d: v0))
        doc.append(fragLine(o: 0, u: 1, k: "tool", d: v1))
        let cut = v2.index(v2.startIndex, offsetBy: v2.count / 2)
        let piece0 = String(v2[..<cut])
        let piece1 = String(v2[cut...])
        doc.append(fragLine(o: 0, u: 2, k: "tool", i: 0, n: 2, d: piece0))

        var merger = WorkerActivityMerger()
        _ = try mergeTail(&merger, result(doc, derived: "gen-a"), seq: 1)
        var entries = try projected(merger)
        #expect(entries.count == 1)
        if case let .tool(tool) = entries.first?.content {
            #expect(tool.status == .inProgress)
            #expect(tool.title == "读取 x(进行中)",
                    "u2 只到了一片: 已显示的仍是最大的完整单元 u1")
        } else {
            Issue.record("expected a tool entry")
        }

        // 第二片经尾补到达(同一序号位置更靠后): u2 齐, 完整的新版本
        // 才顶掉 u1。
        var doc2 = doc
        let boundary = doc2.end
        doc2.append(fragLine(o: 0, u: 2, k: "tool", i: 1, n: 2, d: piece1))
        let tail = result(doc2, derived: "gen-a", end: doc2.end, readThrough: 2_000)
        _ = try mergeTail(&merger, tail, seq: 2)
        entries = try projected(merger)
        #expect(merger.hi == doc2.end, "尾补页并入, 区间延伸到新 end")
        #expect(boundary < doc2.end)
        if case let .tool(tool) = entries.first?.content {
            #expect(tool.status == .completed,
                    "u2 片齐: 最大的完整单元取代旧版本")
        } else {
            Issue.record("expected the completed tool")
        }

        // 迟到的旧版本位置去重, 绝不回退显示。
        let stale = result(doc2, before: boundary, derived: "gen-a", end: doc2.end)
        _ = try mergeBackward(&merger, stale, seq: 3)
        entries = try projected(merger)
        if case let .tool(tool) = entries.first?.content {
            #expect(tool.status == .completed, "迟到的旧页不回退已显示的版本")
            #expect(tool.title == "读取 x", "不同 u 的片绝不混拼")
        } else {
            Issue.record("expected the completed tool after a stale page")
        }
    }

    // MARK: text/thinking reassembly

    /// 多片正文与思考重组(UTF-8 多字节、JSON 转义、换行): u 连续拼接,
    /// 遇到缺片/缺单元停在连续前缀。跨 o 回到旧 o 的更大 u 合法
    /// (工具重开/正文续写的真实写出形状)。
    @Test func textAndThinkingReassembleAcrossFragmentsAndUnits() throws {
        var doc = DerivedDoc()
        let longText = "正文开头αβγ\n引号\"转义\\反斜杠\u{1}\u{8}控制符" +
            String(repeating: "填满片段的重复文字🙂", count: 6)
        doc.append(contentsOf: textLines(o: 0, u: 0, content: longText, budget: 48))
        doc.append(contentsOf: fragLines(o: 1, u: 0, k: "thinking",
                                         content: "思考过程第一部分", budget: 48))
        // 跨 o 回到 o0 的更大 u —— 服务端连续写出的合法形状。
        doc.append(contentsOf: textLines(o: 0, u: 1, content: "。续写的尾巴", budget: 48))

        var merger = WorkerActivityMerger()
        _ = try mergeTail(&merger, result(doc, derived: "gen-a"), seq: 1)
        #expect(merger.tilesContinuously(), "区间内行链式铺满")
        let entries = try projected(merger)
        #expect(entries.count == 2)
        #expect(entries[0].ordinal == 0)
        #expect(entries[1].ordinal == 1)
        if case let .text(text) = entries[0].content {
            #expect(text == longText + "。续写的尾巴",
                    "u0 与 u1 连续拼接, 逐字节重组含多字节/转义/换行的原文")
        } else {
            Issue.record("expected text ordinal 0")
        }
        if case let .thinking(text) = entries[1].content {
            #expect(text == "思考过程第一部分")
        } else {
            Issue.record("expected thinking ordinal 1")
        }

        // 缺一片的单元停在连续前缀。
        var doc2 = doc
        let partial = "不完整单元的残片内容"
        let halfCut = partial.index(partial.startIndex, offsetBy: partial.count / 2)
        doc2.append(fragLine(o: 0, u: 2, k: "text", i: 0, n: 2,
                             d: String(partial[..<halfCut])))
        var merger2 = WorkerActivityMerger()
        _ = try mergeTail(&merger2, result(doc2, derived: "gen-a"), seq: 1)
        let entries2 = try projected(merger2)
        if case let .text(text) = entries2.first?.content {
            #expect(text == longText + "。续写的尾巴",
                    "缺片的 u2 不拼接, 显示停在连续前缀")
            #expect(!text.contains("不完整"), "残缺内容绝不混入")
        } else {
            Issue.record("expected text with a contiguous prefix stop")
        }

        // 单元 0 缺片的序号不显示: o2 只有 u1, 没有 u0。
        var doc3 = doc
        doc3.append(contentsOf: textLines(o: 2, u: 1, content: "没有单元零的孤儿", budget: 48))
        var merger3 = WorkerActivityMerger()
        _ = try mergeTail(&merger3, result(doc3, derived: "gen-a"), seq: 1)
        let entries3 = try projected(merger3)
        #expect(entries3.count == 2, "u0 尚缺的序号先不显示, 其片仍存着")
    }

    // MARK: end facts adoption

    /// 当前代首个有效响应无条件采纳完整事实 —— 包括 end == 0、
    /// readThrough == 0、complete == false、sourceMissing == true 的
    /// 全零形状: 它同样是服务器的真实回答, 绝不被「不更大」吞掉。
    @Test func firstResponseAdoptsAllFactsUnconditionally() throws {
        let doc = DerivedDoc()
        var merger = WorkerActivityMerger()
        _ = try mergeTail(&merger, result(
            doc, derived: "gen-a", end: 0, readThrough: 0, complete: false,
            sourceMissing: true, neverStarted: true, sourceLen: 0), seq: 1)
        #expect(merger.hasEndFacts, "首包必须采纳事实")
        #expect(merger.end == 0)
        #expect(merger.readThrough == 0)
        #expect(merger.complete == false)
        #expect(merger.sourceMissing == true, "sourceMissing 是全零首包的真实事实")
        #expect(merger.neverStarted == true)
        #expect(merger.sourceLen == 0)
    }

    /// 同 end 的来源事实按整体响应替换: complete 胜者整份取胜 ——
    /// readThrough 取自胜者本身, 绝不拼装 max(readThrough) 这种服务
    /// 端从未一起返回过的组合; 全打平时更晚发起的响应胜。
    @Test func sameEndFactsAreAdoptedWholesale() throws {
        var doc = DerivedDoc()
        doc.append(contentsOf: textLines(o: 0, u: 0, content: "一"))
        var merger = WorkerActivityMerger()
        // seq1: end=doc.end, complete=false, rt=5000, trailingPartial=true。
        _ = try mergeTail(&merger, result(
            doc, derived: "gen-a", readThrough: 5_000, complete: false,
            trailingPartial: true), seq: 1)
        #expect(merger.trailingPartial == true)
        // seq2: 同 end, complete=true, rt=4000 —— complete 胜者整份
        // 取胜: readThrough 是 4000 而不是 max(5000), trailingPartial
        // 是 false 而不是残留 true。
        _ = try mergeTail(&merger, result(
            doc, derived: "gen-a", readThrough: 4_000, complete: true,
            trailingPartial: false), seq: 2)
        #expect(merger.complete == true)
        #expect(merger.readThrough == 4_000,
                "胜者整份替换 —— 绝不拼装 max(readThrough)")
        #expect(merger.trailingPartial == false, "胜者整份替换全部来源事实")
        // seq3: 同 end 同 complete, rt 更小 —— 不胜, 不回退。
        _ = try mergeTail(&merger, result(
            doc, derived: "gen-a", readThrough: 3_000, complete: true,
            trailingPartial: true), seq: 3)
        #expect(merger.readThrough == 4_000, "更小的 readThrough 迟到不回退")
        #expect(merger.trailingPartial == false)
        // seq4: 完全打平(同 end/complete/rt)但更晚发起 —— 更晚的观测胜。
        _ = try mergeTail(&merger, result(
            doc, derived: "gen-a", readThrough: 4_000, complete: true,
            trailingPartial: true), seq: 4)
        #expect(merger.trailingPartial == true,
                "完全打平时更晚发起的响应整份取胜")
        #expect(merger.endFactsRequestSeq == 4)
        // seq5(发起次序却回退不了 —— seq 只能前进, 这里验证的是较小
        // end 永不回退): end 更小的迟到页不影响任何事实。
        let half = doc.positions[0]
        let lateSmall = result(doc, before: half, derived: "gen-a",
                               end: half, readThrough: 9_999, complete: false)
        _ = try mergeBackward(&merger, lateSmall, seq: 5)
        #expect(merger.end == doc.end, "较小的 end 迟到不回退 end")
        #expect(merger.complete == true)
        #expect(merger.readThrough == 4_000)
    }

    // MARK: contiguous interval merge and staging

    /// 只有与 [lo, hi) 相接或重叠的页才并入; 不接壤页暂存, 中间补齐
    /// 后自动级联并入。
    @Test func disjointPagesStageAndCascadeWhenMiddleArrives() throws {
        var doc = DerivedDoc()
        for index in 0..<6 {
            doc.append(contentsOf: textLines(o: UInt64(index), u: 0,
                                             content: "第\(index)条正文内容", budget: 400))
        }
        let p2 = doc.positions[2]
        let p4 = doc.positions[4]
        func manualPage(from startPos: UInt64, to endPos: UInt64) -> Wire.WorkerActivityResult {
            var lines: [Wire.WorkerActivityLine] = []
            for (i, pos) in doc.positions.enumerated() where pos >= startPos && pos < endPos {
                lines.append(Wire.WorkerActivityLine(position: pos, raw: doc.raws[i]))
            }
            return Wire.WorkerActivityResult(
                lines: lines, b: startPos, e: endPos, end: doc.end,
                derived: "gen-a", readThrough: 1_000, complete: false,
                sourceMissing: false, neverStarted: false, sourceLen: doc.end,
                trailingPartial: false, eventsTruncated: false, sourceGap: nil)
        }

        var merger = WorkerActivityMerger()
        _ = try mergeBackward(&merger, manualPage(from: p2, to: p4), seq: 1)
        #expect(merger.lo == p2 && merger.hi == p4)
        _ = try mergeBackward(&merger, manualPage(from: p4, to: doc.end), seq: 2)
        #expect(merger.hi == doc.end)
        #expect(merger.lo == p2)
        _ = try mergeBackward(&merger, manualPage(from: 0, to: p2), seq: 3)
        #expect(merger.lo == 0 && merger.hi == doc.end)
        #expect(merger.tilesContinuously())
        #expect(try projected(merger).count == 6)

        // 级联: 先读头尾两段(互不接壤), 中间后到, 两段都并入。
        var merger2 = WorkerActivityMerger()
        _ = try mergeBackward(&merger2, manualPage(from: 0, to: p2), seq: 1)
        _ = try mergeBackward(&merger2, manualPage(from: p4, to: doc.end), seq: 2)
        #expect(merger2.hi == p2, "不接壤的尾段先暂存, hi 不动")
        let stagedEntries = try projected(merger2)
        #expect(stagedEntries.count == 2, "暂存段不并入显示")
        _ = try mergeBackward(&merger2, manualPage(from: p2, to: p4), seq: 3)
        #expect(merger2.lo == 0 && merger2.hi == doc.end,
                "中间补齐后暂存页级联并入")
        #expect(merger2.tilesContinuously())
        #expect(try projected(merger2).count == 6)
    }

    // MARK: tail catch-up across hi

    /// 跨上次 end 的正文续写单元接在原条目后; 跨 end 重开同 id 工具
    /// 改写旧序号; 被 hi 截开的单元其余片不重不漏并入。
    @Test func tailIncrementMergesAcrossHiWithoutDuplication() throws {
        var doc = DerivedDoc()
        doc.append(fragLine(o: 0, u: 0, k: "tool",
                            d: toolContent(id: "a", title: "跑测试", status: .inProgress)))
        doc.append(fragLine(o: 0, u: 1, k: "tool",
                            d: toolContent(id: "a", title: "跑测试", status: .completed)))
        doc.append(contentsOf: textLines(o: 1, u: 0, content: "文本A", budget: 400))
        let endAtFirstBuild = doc.end

        var merger = WorkerActivityMerger()
        _ = try mergeTail(&merger, result(doc, derived: "gen-a", end: endAtFirstBuild), seq: 1)
        #expect(merger.hi == endAtFirstBuild)
        let firstEntries = try projected(merger)
        #expect(firstEntries.count == 2)
        if case let .text(text) = firstEntries[1].content {
            #expect(text == "文本A")
        } else {
            Issue.record("expected text A at ordinal 1")
        }

        // 同 id 工具重开(o0 u2/u3, 改写旧序号), 文本 B 续写到 o1 u1
        // —— 全部在上次 end 之后; (0,0)→(0,1)→(1,0)→(0,2)→(0,3)→(1,1)
        // 严格按服务端连续写出规律, 完全合法。
        doc.append(fragLine(o: 0, u: 2, k: "tool",
                            d: toolContent(id: "a", title: "跑测试(重开)", status: .inProgress)))
        doc.append(fragLine(o: 0, u: 3, k: "tool",
                            d: toolContent(id: "a", title: "跑测试(重开)", status: .completed)))
        doc.append(contentsOf: textLines(o: 1, u: 1, content: "文本B", budget: 400))
        let tailPage = result(doc, derived: "gen-a", end: doc.end, readThrough: 2_000)
        _ = try mergeTail(&merger, tailPage, seq: 2)
        #expect(merger.hi == doc.end, "尾补并入, hi 推进到新 end")
        #expect(merger.tilesContinuously(), "跨 hi 的行按位置去重, 不重不漏")
        let entries = try projected(merger)
        #expect(entries.count == 2, "改写旧序号的工具不开新序号")
        if case let .tool(tool) = entries[0].content {
            #expect(tool.title == "跑测试(重开)")
            #expect(tool.status == .completed,
                    "序号 0 显示重开后最大的完整单元")
        } else {
            Issue.record("expected the rewritten tool at ordinal 0")
        }
        if case let .text(text) = entries[1].content {
            #expect(text == "文本A文本B",
                    "跨上次 end 的正文续写单元接在原条目后")
        } else {
            Issue.record("expected merged text AB")
        }
        #expect((merger.hi ?? 0) - (merger.lo ?? 0) == doc.end)
    }

    /// 跨 hi 的多页取回: 尾部增量跨越多个分页预算时逐页链接, 中间
    /// 无缺无重 —— 有限 for, 超限即失败, 没有 while true。
    @Test func multiPageTailCatchUpChainsWithoutGaps() throws {
        var doc = DerivedDoc()
        doc.append(contentsOf: textLines(o: 0, u: 0, content: "首条", budget: 400))
        let firstEnd = doc.end
        for index in 1..<8 {
            doc.append(contentsOf: textLines(o: UInt64(index), u: 0,
                                             content: "追加的第\(index)条内容流水号", budget: 400))
        }
        var mergerB = WorkerActivityMerger()
        let firstLines = (0..<doc.positions.count).compactMap { i -> Wire.WorkerActivityLine? in
            let pos = doc.positions[i]
            return pos < firstEnd ? Wire.WorkerActivityLine(position: pos, raw: doc.raws[i]) : nil
        }
        _ = try mergeTail(&mergerB, Wire.WorkerActivityResult(
            lines: firstLines, b: 0, e: firstEnd, end: firstEnd,
            derived: "gen-a", readThrough: 1_000, complete: false,
            sourceMissing: false, neverStarted: false, sourceLen: firstEnd,
            trailingPartial: false, eventsTruncated: false, sourceGap: nil), seq: 1)
        #expect(mergerB.hi == firstEnd)

        // 逐页尾补: 预算只容一两行, 链式 before 直到 b ≤ hi ——
        // 有限循环, 超过行数 +2 页仍未合拢就是推进失败。
        var cursor: UInt64? = nil
        var pages = 0
        var seq: UInt64 = 2
        var closed = false
        for _ in 0..<(doc.lineCount + 2) {
            let page = result(doc, before: cursor, maxBytes: 90,
                              derived: "gen-a", end: doc.end, readThrough: 2_000)
            if cursor == nil {
                _ = try mergeTail(&mergerB, page, seq: seq)
            } else {
                _ = try mergeFill(&mergerB, page, seq: seq)
            }
            seq += 1
            pages += 1
            if page.b <= firstEnd { closed = true; break }
            cursor = page.b
        }
        #expect(closed, "尾补必须在有限页数内合拢")
        #expect(pages >= 2, "夹具必须真的跨多页")
        #expect(mergerB.hi == doc.end)
        #expect(mergerB.tilesContinuously())
        #expect(try projected(mergerB).count == 8, "全部条目不重不漏")
    }

    // MARK: strict write-order constraints (aligned with worker_derived.rs)

    /// 合法工具重开: `(0,0) → (1,0) → (0,1)` —— 跨 o 回到旧 o 的更
    /// 大 u 是服务端连续写出的真实形状, 必须继续合法。
    @Test func legalToolReopenAcrossOrdinalsPasses() throws {
        var doc = DerivedDoc()
        doc.append(fragLine(o: 0, u: 0, k: "tool",
                            d: toolContent(id: "a", title: "t", status: .inProgress)))
        doc.append(fragLine(o: 1, u: 0, k: "text", d: "中间文字"))
        doc.append(fragLine(o: 0, u: 1, k: "tool",
                            d: toolContent(id: "a", title: "t", status: .completed)))
        var merger = WorkerActivityMerger()
        _ = try mergeTail(&merger, result(doc, derived: "gen-a"), seq: 1)
        let entries = try projected(merger)
        #expect(entries.count == 2, "合法重开不报错误")
        if case let .tool(tool) = entries[0].content {
            #expect(tool.status == .completed)
        } else {
            Issue.record("expected the reopened tool")
        }
    }

    /// 区间两端的截断形状合法: 最开头的单元可从 i > 0 起连续到
    /// n-1, 最末尾的单元可停在 < n-1; 截断单元不齐全则不参与显示,
    /// 但绝不报错。
    @Test func intervalEdgeTruncationsAreLegal() throws {
        // 手工构造区间内容: 单元 (0,0) 三片, 区间从 i=1 开始(截头),
        // 到 (1,0) 的 i=0 为止(截尾, n=2)。截断区间的位置必然大于
        // 0 —— 文件开头不存在「截头」。
        var lines: [(position: UInt64, raw: String)] = []
        var cursor: UInt64 = 100
        func lay(_ raw: String) {
            lines.append((cursor, raw))
            cursor += UInt64(raw.utf8.count)
        }
        lay(fragLine(o: 0, u: 0, k: "text", i: 1, n: 3, d: "中"))
        lay(fragLine(o: 0, u: 0, k: "text", i: 2, n: 3, d: "尾"))
        lay(fragLine(o: 1, u: 0, k: "text", i: 0, n: 2, d: "下一段的开头"))
        let entries = try WorkerLookbackProjection.project(lines: lines)
        #expect(entries.isEmpty, "两个单元都不齐全 —— 无显示但无错误")
    }

    /// 单元中间截断切换非法: 片号必须逐次 +1; 切到别的单元时本单元
    /// 必须写到 i == n-1; 离开后永不回来; 交错即非法。
    @Test func interleavedOrIncompleteUnitsAreErrors() throws {
        // 片号跳跃: i0 之后直接 i2 —— 单页即非法, 合并期拒绝;
        // 直接投影验证精确分类。
        var docA = DerivedDoc()
        docA.append(fragLine(o: 0, u: 0, k: "text", i: 0, n: 3, d: "a"))
        docA.append(fragLine(o: 0, u: 0, k: "text", i: 2, n: 3, d: "c"))
        var mergerA = WorkerActivityMerger()
        #expect(throws: WorkerLookbackMergeRejection.self) {
            try mergeTail(&mergerA, result(docA, derived: "gen-a"), seq: 1)
        }
        var linesA: [(position: UInt64, raw: String)] = []
        var cursorA: UInt64 = 0
        for raw in docA.raws {
            linesA.append((cursorA, raw))
            cursorA += UInt64(raw.utf8.count)
        }
        #expect(throws: WorkerLookbackProjectionError.interleavedOrIncompleteUnits) {
            try WorkerLookbackProjection.project(lines: linesA)
        }

        // 未写满 n-1 就切到别的单元。
        var docB = DerivedDoc()
        docB.append(fragLine(o: 0, u: 0, k: "text", i: 0, n: 2, d: "a"))
        docB.append(fragLine(o: 1, u: 0, k: "text", i: 0, n: 1, d: "b"))
        var mergerB = WorkerActivityMerger()
        #expect(throws: WorkerLookbackMergeRejection.self) {
            try mergeTail(&mergerB, result(docB, derived: "gen-a"), seq: 1)
        }
        var linesB: [(position: UInt64, raw: String)] = []
        var cursorB: UInt64 = 0
        for raw in docB.raws {
            linesB.append((cursorB, raw))
            cursorB += UInt64(raw.utf8.count)
        }
        #expect(throws: WorkerLookbackProjectionError.interleavedOrIncompleteUnits) {
            try WorkerLookbackProjection.project(lines: linesB)
        }

        // 交错单元: (0,0) 写满后离开, 又回到 (0,0) —— 永不合法
        // (写满的单元任何一片都已在区间内, 回来即位置重复/单元交错,
        // 两个拒绝面都成立 —— 只要是投影错误即正确)。
        var docC = DerivedDoc()
        docC.append(fragLine(o: 0, u: 0, k: "text", i: 0, n: 2, d: "a"))
        docC.append(fragLine(o: 0, u: 0, k: "text", i: 1, n: 2, d: "b"))
        docC.append(fragLine(o: 1, u: 0, k: "text", i: 0, n: 1, d: "c"))
        docC.append(fragLine(o: 0, u: 0, k: "text", i: 0, n: 2, d: "d"))
        var mergerC = WorkerActivityMerger()
        #expect(throws: WorkerLookbackMergeRejection.self) {
            try mergeTail(&mergerC, result(docC, derived: "gen-a"), seq: 1)
        }
        var linesC: [(position: UInt64, raw: String)] = []
        var cursorC: UInt64 = 0
        for raw in docC.raws {
            linesC.append((cursorC, raw))
            cursorC += UInt64(raw.utf8.count)
        }
        #expect(throws: WorkerLookbackProjectionError.self) {
            try WorkerLookbackProjection.project(lines: linesC)
        }

        // 区间中间的单元从 i > 0 开始(不是截头): 非法 —— 前面的片
        // 若在区间内必已连续写出, 若不在只能是区间开头。
        var lines: [(position: UInt64, raw: String)] = []
        var cursor: UInt64 = 0
        func lay(_ raw: String) {
            lines.append((cursor, raw))
            cursor += UInt64(raw.utf8.count)
        }
        lay(fragLine(o: 0, u: 0, k: "text", i: 0, n: 1, d: "完整的第一条"))
        lay(fragLine(o: 1, u: 0, k: "text", i: 1, n: 2, d: "从中间冒出来的片"))
        #expect(throws: WorkerLookbackProjectionError.interleavedOrIncompleteUnits) {
            try WorkerLookbackProjection.project(lines: lines)
        }
    }

    /// 同一 (o,u,i) 在不同字节位置重复 —— 即使内容相同也非法:
    /// 服务端每片只写一次。
    @Test func duplicatedFragmentAtDifferentPositionsIsAnError() throws {
        var doc = DerivedDoc()
        doc.append(fragLine(o: 0, u: 0, k: "text", i: 0, n: 1, d: "唯一的片"))
        doc.append(fragLine(o: 0, u: 0, k: "text", i: 0, n: 1, d: "唯一的片"))
        // 单页内即非法 —— 合并期拒绝; 直接投影验证错误面。
        var merger = WorkerActivityMerger()
        #expect(throws: WorkerLookbackMergeRejection.self) {
            try mergeTail(&merger, result(doc, derived: "gen-a"), seq: 1)
        }
        var dupLines: [(position: UInt64, raw: String)] = []
        var dupCursor: UInt64 = 0
        for raw in doc.raws {
            dupLines.append((dupCursor, raw))
            dupCursor += UInt64(raw.utf8.count)
        }
        #expect(throws: WorkerLookbackProjectionError.self) {
            try WorkerLookbackProjection.project(lines: dupLines)
        }
        // 内容不同的重复更不用说 —— 同错。
        var doc2 = DerivedDoc()
        doc2.append(fragLine(o: 0, u: 0, k: "text", i: 0, n: 1, d: "甲"))
        doc2.append(fragLine(o: 0, u: 0, k: "text", i: 0, n: 1, d: "乙"))
        var merger2 = WorkerActivityMerger()
        #expect(throws: WorkerLookbackMergeRejection.self) {
            try mergeTail(&merger2, result(doc2, derived: "gen-a"), seq: 1)
        }
        var dup2Lines: [(position: UInt64, raw: String)] = []
        var dup2Cursor: UInt64 = 0
        for raw in doc2.raws {
            dup2Lines.append((dup2Cursor, raw))
            dup2Cursor += UInt64(raw.utf8.count)
        }
        #expect(throws: WorkerLookbackProjectionError.conflictingFragments) {
            try WorkerLookbackProjection.project(lines: dup2Lines)
        }
    }

    /// 次序违背: u0 序号必须严格递增; 同 o 的 u 必须严格递增; 同 o
    /// 一个种类; 同单元一个 n。
    @Test func orderingViolationsAreErrors() throws {
        // 单页写序违背在复审修订后于**合并期**即被拒绝(单页独立校
        // 验)—— 投影错误面由直接投影调用验证精确分类。u0 序号倒退:
        var docA = DerivedDoc()
        docA.append(contentsOf: textLines(o: 1, u: 0, content: "先来的序号一", budget: 400))
        docA.append(contentsOf: textLines(o: 0, u: 0, content: "后来的序号零", budget: 400))
        var mergerA = WorkerActivityMerger()
        #expect(throws: WorkerLookbackMergeRejection.self) {
            try mergeTail(&mergerA, result(docA, derived: "gen-a"), seq: 1)
        }
        #expect(mergerA.mergedLines().isEmpty, "坏页一片也不落地")
        var linesA: [(position: UInt64, raw: String)] = []
        var cursorA: UInt64 = 0
        for raw in docA.raws {
            linesA.append((cursorA, raw))
            cursorA += UInt64(raw.utf8.count)
        }
        #expect(throws: WorkerLookbackProjectionError.unitZeroOrdinalsNotIncreasing) {
            try WorkerLookbackProjection.project(lines: linesA)
        }

        // 同 o 的 u 倒退: 同样合并期拒绝 + 直接投影精确分类。
        var docB = DerivedDoc()
        docB.append(contentsOf: textLines(o: 0, u: 1, content: "先u1", budget: 400))
        docB.append(contentsOf: textLines(o: 0, u: 0, content: "后u0", budget: 400))
        var mergerB = WorkerActivityMerger()
        #expect(throws: WorkerLookbackMergeRejection.self) {
            try mergeTail(&mergerB, result(docB, derived: "gen-a"), seq: 1)
        }
        var linesB: [(position: UInt64, raw: String)] = []
        var cursorB: UInt64 = 0
        for raw in docB.raws {
            linesB.append((cursorB, raw))
            cursorB += UInt64(raw.utf8.count)
        }
        #expect(throws: WorkerLookbackProjectionError.unitNumbersRegressed) {
            try WorkerLookbackProjection.project(lines: linesB)
        }
        // 同 o 的 u 重复(离开后回来会先撞上单元规则, 但 u 重复本身
        // 也是次序违背 —— 用合法单元间隔构造): u0 写满 → o1 → 回
        // o0 还是 u0? 先被 interleaved 拒绝是合理的, 用 u 倒退直接
        // 验证 unitNumbersRegressed 即可(上行)。

        // 同 o 换种类。
        var docC = DerivedDoc()
        docC.append(fragLine(o: 0, u: 0, k: "text", d: "文字"))
        docC.append(fragLine(o: 0, u: 1, k: "thinking", d: "换了种类"))
        var mergerC = WorkerActivityMerger()
        #expect(throws: WorkerLookbackMergeRejection.self) {
            try mergeTail(&mergerC, result(docC, derived: "gen-a"), seq: 1)
        }
        var linesC: [(position: UInt64, raw: String)] = []
        var cursorC: UInt64 = 0
        for raw in docC.raws {
            linesC.append((cursorC, raw))
            cursorC += UInt64(raw.utf8.count)
        }
        #expect(throws: WorkerLookbackProjectionError.mixedKindsInOrdinal) {
            try WorkerLookbackProjection.project(lines: linesC)
        }

        // 同单元两片 n 不一致(连续写出形状内的违背)。
        var docD = DerivedDoc()
        docD.append(fragLine(o: 0, u: 0, k: "text", i: 0, n: 2, d: "甲"))
        docD.append(fragLine(o: 0, u: 0, k: "text", i: 1, n: 3, d: "乙"))
        var mergerD = WorkerActivityMerger()
        #expect(throws: WorkerLookbackMergeRejection.self) {
            try mergeTail(&mergerD, result(docD, derived: "gen-a"), seq: 1)
        }
        var linesD: [(position: UInt64, raw: String)] = []
        var cursorD: UInt64 = 0
        for raw in docD.raws {
            linesD.append((cursorD, raw))
            cursorD += UInt64(raw.utf8.count)
        }
        #expect(throws: WorkerLookbackProjectionError.inconsistentFragmentCounts) {
            try WorkerLookbackProjection.project(lines: linesD)
        }

        // 工具单元解码失败。
        var docE = DerivedDoc()
        docE.append(fragLine(o: 0, u: 0, k: "tool", d: "{\"not\":\"a tool\"}"))
        var mergerE = WorkerActivityMerger()
        #expect(throws: WorkerLookbackMergeRejection.self) {
            try mergeTail(&mergerE, result(docE, derived: "gen-a"), seq: 1)
        }
        var linesE: [(position: UInt64, raw: String)] = []
        var cursorE: UInt64 = 0
        for raw in docE.raws {
            linesE.append((cursorE, raw))
            cursorE += UInt64(raw.utf8.count)
        }
        #expect(throws: WorkerLookbackProjectionError.undecodableToolUnit) {
            try WorkerLookbackProjection.project(lines: linesE)
        }
    }

    // MARK: strict page validation

    /// 行必须 newline 终止; 超 F = 16 KiB 拒绝; 空页只允许 [0,0);
    /// 响应边界必须符合请求方向与 before。
    @Test func strictPageValidationRejectsMalformedShapes() throws {
        var merger = WorkerActivityMerger()

        // 无换行终止符。
        let noNewline = "{\"o\":0,\"u\":0,\"k\":\"text\",\"i\":0,\"n\":1,\"d\":\"x\"}"
        let pageNoNewline = Wire.WorkerActivityResult(
            lines: [Wire.WorkerActivityLine(position: 0, raw: noNewline)],
            b: 0, e: UInt64(noNewline.utf8.count), end: UInt64(noNewline.utf8.count),
            derived: "gen-a", readThrough: 1, complete: false,
            sourceMissing: false, neverStarted: false, sourceLen: nil,
            trailingPartial: false, eventsTruncated: false, sourceGap: nil)
        #expect(throws: WorkerLookbackMergeRejection.self) {
            try mergeTail(&merger, pageNoNewline, seq: 1)
        }

        // 超 F = 16 KiB 的行。
        let bigContent = String(repeating: "x", count: 17 * 1024)
        let bigRaw = fragLine(o: 0, u: 0, k: "text", d: bigContent)
        #expect(bigRaw.utf8.count > 16 * 1024)
        let pageBig = Wire.WorkerActivityResult(
            lines: [Wire.WorkerActivityLine(position: 0, raw: bigRaw)],
            b: 0, e: UInt64(bigRaw.utf8.count), end: UInt64(bigRaw.utf8.count),
            derived: "gen-a", readThrough: 1, complete: false,
            sourceMissing: false, neverStarted: false, sourceLen: nil,
            trailingPartial: false, eventsTruncated: false, sourceGap: nil)
        #expect(throws: WorkerLookbackMergeRejection.self) {
            try mergeTail(&merger, pageBig, seq: 2)
        }

        // 非零空页: 服务端在 before > 0 且有内容时每行 <= F <=
        // maxBytes, 非开头必有行 —— b == e > 0 的空页非法。
        let emptyNonzero = Wire.WorkerActivityResult(
            lines: [], b: 10, e: 10, end: 100,
            derived: "gen-a", readThrough: 1, complete: false,
            sourceMissing: false, neverStarted: false, sourceLen: nil,
            trailingPartial: false, eventsTruncated: false, sourceGap: nil)
        var backwardMerger = WorkerActivityMerger()
        #expect(throws: WorkerLookbackMergeRejection.self) {
            try backwardMerger.merge(emptyNonzero, requestSeq: 1,
                                     direction: .backward, beforeSent: 10)
        }

        // 合法空页 [0, 0): 通过。
        let emptyAtZero = Wire.WorkerActivityResult(
            lines: [], b: 0, e: 0, end: 0,
            derived: "gen-a", readThrough: 1, complete: false,
            sourceMissing: false, neverStarted: false, sourceLen: 0,
            trailingPartial: false, eventsTruncated: false, sourceGap: nil)
        var emptyMerger = WorkerActivityMerger()
        _ = try mergeTail(&emptyMerger, emptyAtZero, seq: 1)
        #expect(emptyMerger.lo == 0 && emptyMerger.hi == 0)

        // 响应边界: tail 必须 e == end。
        var doc = DerivedDoc()
        doc.append(contentsOf: textLines(o: 0, u: 0, content: "内容", budget: 400))
        var tailMismatch = result(doc, derived: "gen-a")
        tailMismatch = Wire.WorkerActivityResult(
            lines: tailMismatch.lines, b: tailMismatch.b, e: tailMismatch.e,
            end: doc.end + 500, derived: "gen-a", readThrough: 1,
            complete: false, sourceMissing: false, neverStarted: false,
            sourceLen: nil, trailingPartial: false, eventsTruncated: false,
            sourceGap: nil)
        var tailMerger = WorkerActivityMerger()
        #expect(throws: WorkerLookbackMergeRejection.self) {
            try tailMerger.merge(tailMismatch, requestSeq: 1,
                                 direction: .tail, beforeSent: nil)
        }

        // 响应边界: backward/fill 必须 e == beforeSent。
        let backwardPage = result(doc, before: doc.positions[0], derived: "gen-a")
        var backwardBoundaryMerger = WorkerActivityMerger()
        #expect(throws: WorkerLookbackMergeRejection.self) {
            try backwardBoundaryMerger.merge(backwardPage, requestSeq: 1,
                                             direction: .backward,
                                             beforeSent: backwardPage.e + 1)
        }
        // e == beforeSent 则合法。
        var okMerger = WorkerActivityMerger()
        _ = try okMerger.merge(backwardPage, requestSeq: 1,
                               direction: .backward, beforeSent: backwardPage.e)
        #expect(okMerger.established)
    }

    /// 安全整数边界: 超 2^53 - 1 的位置/end/区间端点一律拒绝 ——
    /// 经 Double 的 JSON 往返之外, 这样的值在合并语义里没有意义。
    @Test func positionsBeyondSafeIntegerAreRejected() throws {
        let ceiling = WorkerLookbackProtocol.safeIntegerMax
        #expect(ceiling == 9_007_199_254_740_991)
        let raw = fragLine(o: 0, u: 0, k: "text", d: "x")
        let huge = ceiling + 1
        // end 越界。
        let endBeyond = Wire.WorkerActivityResult(
            lines: [], b: 0, e: 0, end: huge,
            derived: "gen-a", readThrough: 1, complete: false,
            sourceMissing: false, neverStarted: false, sourceLen: nil,
            trailingPartial: false, eventsTruncated: false, sourceGap: nil)
        var merger = WorkerActivityMerger()
        #expect(throws: WorkerLookbackMergeRejection.self) {
            try mergeTail(&merger, endBeyond, seq: 1)
        }
        // 行位置越界。
        let posBeyond = Wire.WorkerActivityResult(
            lines: [Wire.WorkerActivityLine(position: ceiling, raw: raw)],
            b: ceiling, e: ceiling + UInt64(raw.utf8.count),
            end: ceiling + UInt64(raw.utf8.count),
            derived: "gen-a", readThrough: 1, complete: false,
            sourceMissing: false, neverStarted: false, sourceLen: nil,
            trailingPartial: false, eventsTruncated: false, sourceGap: nil)
        #expect(throws: WorkerLookbackMergeRejection.self) {
            try mergeTail(&merger, posBeyond, seq: 2)
        }
        // 边界值本身合法(恰为 2^53 - 1 不做加法溢出时): 构造一个
        // 恰在天花板内的空尾页不行 —— 空页只允许 [0,0); 用单行验证:
        // 位置 ceiling - len 行尾恰为 ceiling。
        let len = UInt64(raw.utf8.count)
        let atCeiling = Wire.WorkerActivityResult(
            lines: [Wire.WorkerActivityLine(position: ceiling - len, raw: raw)],
            b: ceiling - len, e: ceiling, end: ceiling,
            derived: "gen-a", readThrough: 1, complete: false,
            sourceMissing: false, neverStarted: false, sourceLen: nil,
            trailingPartial: false, eventsTruncated: false, sourceGap: nil)
        var okMerger = WorkerActivityMerger()
        _ = try mergeTail(&okMerger, atCeiling, seq: 1)
        #expect(okMerger.hi == ceiling, "恰在边界内的值合法")
    }

    /// 页内字节位置不连续/区间倒挂/e 超 end/同位置内容冲突/字节交叠
    /// 都是格式错误 —— 且被拒绝的回包是原子的: 行不半插入, 事实不
    /// 推进, 区间不扩展。
    @Test func malformedPagesAreRejectedAtomically() throws {
        var merger = WorkerActivityMerger()
        var doc = DerivedDoc()
        doc.append(contentsOf: textLines(o: 0, u: 0, content: "第一行", budget: 400))
        doc.append(contentsOf: textLines(o: 1, u: 0, content: "第二行", budget: 400))
        // 行位置跳过第一个位置 —— 不严密。
        let page = Wire.WorkerActivityResult(
            lines: [Wire.WorkerActivityLine(position: doc.positions[1], raw: doc.raws[1])],
            b: 0, e: doc.end, end: doc.end, derived: "gen-a",
            readThrough: 1_000, complete: false, sourceMissing: false,
            neverStarted: false, sourceLen: doc.end,
            trailingPartial: false, eventsTruncated: false, sourceGap: nil)
        #expect(throws: WorkerLookbackMergeRejection.self) {
            try mergeTail(&merger, page, seq: 1)
        }
        // b > e / e > end 同样非法。
        let inverted = Wire.WorkerActivityResult(
            lines: [], b: 10, e: 5, end: 100, derived: "gen-a",
            readThrough: 1_000, complete: false, sourceMissing: false,
            neverStarted: false, sourceLen: 0,
            trailingPartial: false, eventsTruncated: false, sourceGap: nil)
        #expect(throws: WorkerLookbackMergeRejection.self) {
            try mergeBackward(&merger, inverted, seq: 2)
        }
        let beyondEnd = Wire.WorkerActivityResult(
            lines: [], b: 5, e: 5, end: 3, derived: "gen-a",
            readThrough: 1_000, complete: false, sourceMissing: false,
            neverStarted: false, sourceLen: 0,
            trailingPartial: false, eventsTruncated: false, sourceGap: nil)
        #expect(throws: WorkerLookbackMergeRejection.self) {
            try mergeBackward(&merger, beyondEnd, seq: 3)
        }
        // 同位置内容冲突即错 —— 失败后合并机与失败前的快照完全一致。
        var doc2 = DerivedDoc()
        doc2.append(contentsOf: textLines(o: 0, u: 0, content: "原始", budget: 400))
        var merger4 = WorkerActivityMerger()
        _ = try mergeTail(&merger4, result(doc2, derived: "gen-a"), seq: 1)
        let snapshot = merger4
        let conflictRaw = "{\"o\":0,\"u\":0,\"k\":\"text\",\"i\":0,\"n\":1,\"d\":\"篡改\"}\n"
        let conflicting = Wire.WorkerActivityResult(
            lines: [Wire.WorkerActivityLine(position: 0, raw: conflictRaw)],
            b: 0, e: UInt64(conflictRaw.utf8.count),
            end: UInt64(conflictRaw.utf8.count), derived: "gen-a",
            readThrough: 9_000, complete: true, sourceMissing: false,
            neverStarted: false, sourceLen: doc2.end,
            trailingPartial: false, eventsTruncated: false, sourceGap: nil)
        #expect(throws: WorkerLookbackMergeRejection.conflictingLines(position: 0)) {
            try mergeTail(&merger4, conflicting, seq: 2)
        }
        // 原子性逐字段比对 (复审必修 7: 失败前快照, 失败后完全不变)。
        #expect(merger4.derived == snapshot.derived)
        #expect(merger4.lo == snapshot.lo && merger4.hi == snapshot.hi)
        #expect(merger4.end == snapshot.end, "坏包不推进 end")
        #expect(merger4.readThrough == snapshot.readThrough, "坏包不推进 readThrough")
        #expect(merger4.complete == snapshot.complete)
        #expect(merger4.mergedLines().map { "\($0.position):\($0.raw)" }
            == snapshot.mergedLines().map { "\($0.position):\($0.raw)" },
                "坏包一片也不落地")
        #expect(merger4.establishedRequestSeq == snapshot.establishedRequestSeq)

        // 交叠行(不同位置, 字节横跨已存行)同样整包拒绝。
        var doc5 = DerivedDoc()
        doc5.append(contentsOf: textLines(o: 0, u: 0, content: "abcdefgh", budget: 400))
        var merger5 = WorkerActivityMerger()
        _ = try mergeTail(&merger5, result(doc5, derived: "gen-a"), seq: 1)
        let overlapRaw = "{\"o\":9,\"u\":0,\"k\":\"text\",\"i\":0,\"n\":1,\"d\":\"x\"}\n"
        let overlapping = Wire.WorkerActivityResult(
            lines: [Wire.WorkerActivityLine(position: 2, raw: overlapRaw)],
            b: 2, e: 2 + UInt64(overlapRaw.utf8.count),
            end: 2 + UInt64(overlapRaw.utf8.count), derived: "gen-a",
            readThrough: 2_000, complete: false, sourceMissing: false,
            neverStarted: false, sourceLen: doc5.end,
            trailingPartial: false, eventsTruncated: false, sourceGap: nil)
        #expect(throws: WorkerLookbackMergeRejection.overlappingLines(position: 2)) {
            try mergeTail(&merger5, overlapping, seq: 2)
        }
        #expect(merger5.readThrough == 1_000, "交叠坏包同样不推进 end 事实")
        #expect(merger5.mergedLines().count == 1, "没有半插入的行")
    }

    /// 非法派生行: 种类不在词表/n 为 0/i 越界/非 JSON 都是
    /// malformedLine, 合法数据一个都不错。
    @Test func malformedLinesAreRejected() throws {
        for bad in [
            "{\"o\":0,\"u\":0,\"k\":\"notice\",\"i\":0,\"n\":1,\"d\":\"x\"}\n",
            "{\"o\":0,\"u\":0,\"k\":\"text\",\"i\":0,\"n\":0,\"d\":\"x\"}\n",
            "{\"o\":0,\"u\":0,\"k\":\"text\",\"i\":1,\"n\":1,\"d\":\"x\"}\n",
            "not json at all\n",
            "{\"o\":-1,\"u\":0,\"k\":\"text\",\"i\":0,\"n\":1,\"d\":\"x\"}\n",
        ] {
            #expect(throws: WorkerLookbackProjectionError.self) {
                try WorkerLookbackProjection.project(lines: [(0, bad)])
            }
        }
        let good = fragLine(o: 0, u: 0, k: "text", d: "好")
        let entries = try WorkerLookbackProjection.project(lines: [(0, good)])
        #expect(entries.count == 1)
    }

    // MARK: empty page establishes [0, 0)

    /// 空来源的第一页是空页 [0, 0): 建立区间, 无条目, lo == 0。
    @Test func emptySourceEstablishesAnEmptyInterval() throws {
        let doc = DerivedDoc()
        var merger = WorkerActivityMerger()
        let outcome = try mergeTail(&merger, result(
            doc, derived: "gen-a", end: 0, sourceLen: 0), seq: 1)
        #expect(outcome == .merged(generationReplaced: true))
        #expect(merger.lo == 0 && merger.hi == 0)
        #expect(merger.established)
        #expect(try projected(merger).isEmpty)
        let env = WorkerLookbackDecisionEnv(
            established: merger.established, lo: merger.lo,
            complete: merger.complete, inFlight: false, hasError: false)
        #expect(WorkerLookbackLogic.backwardDecision(env) == nil,
                "已读到开头(lo == 0)后向旧上翻 0 次请求")
    }
}

// MARK: decision machines

@Suite("worker lookback request decisions")
struct WorkerLookbackDecisionTests {

    private func env(established: Bool, lo: UInt64?, complete: Bool = false,
                     inFlight: Bool = false, hasError: Bool = false) -> WorkerLookbackDecisionEnv {
        WorkerLookbackDecisionEnv(established: established, lo: lo,
                                  complete: complete, inFlight: inFlight,
                                  hasError: hasError)
    }

    /// 未读过省略 before; 已有区间 before: lo; lo == 0 向旧 0 次;
    /// 在途/出错 0 次。
    @Test func backwardDecisionFollowsIntervalState() {
        let first = WorkerLookbackLogic.backwardDecision(env(established: false, lo: nil))
        #expect(first?.before == nil)
        #expect(first?.direction == .tail)
        let older = WorkerLookbackLogic.backwardDecision(env(established: true, lo: 480))
        #expect(older?.before == 480)
        #expect(older?.direction == .backward)
        #expect(WorkerLookbackLogic.backwardDecision(env(established: true, lo: 0)) == nil)
        #expect(WorkerLookbackLogic.backwardDecision(
            env(established: true, lo: 480, inFlight: true)) == nil)
        #expect(WorkerLookbackLogic.backwardDecision(
            env(established: true, lo: 480, hasError: true)) == nil)
    }

    /// 检查新写入: 已建立且 !complete 就提供; complete 读满或未建立
    /// 不提供; 出错/在途不发。
    @Test func checkNewOfferedOnlyWhenOpenEnded() {
        #expect(WorkerLookbackLogic.checkNewOffered(env(established: true, lo: 0, complete: false)))
        #expect(!WorkerLookbackLogic.checkNewOffered(env(established: true, lo: 0, complete: true)))
        #expect(WorkerLookbackLogic.checkNewOffered(env(established: true, lo: 30, complete: false)),
                "lo > 0 时检查新写入同样是有意义的用户意图")
        #expect(!WorkerLookbackLogic.checkNewOffered(env(established: false, lo: nil)))
        #expect(!WorkerLookbackLogic.checkNewOffered(env(established: true, lo: 0, hasError: true)))
        #expect(WorkerLookbackLogic.checkNewDecision(
            env(established: true, lo: 0, inFlight: true)) == nil)
        let decision = WorkerLookbackLogic.checkNewDecision(env(established: true, lo: 0))
        #expect(decision?.before == nil)
        #expect(decision?.direction == .tail)
    }

    /// 重试: INVALID_PARAMS/数据错误/尾补停滞从新 end 重读; 向旧失败
    /// 按当前 lo 重发; 尾部失败重发省略 before。
    @Test func retryDecisionRespectsFailureShape() {
        let invalid = WorkerLookbackLogic.retryDecision(
            failedDirection: .backward, needsFreshTail: true,
            env: env(established: true, lo: 480))
        #expect(invalid?.before == nil)
        #expect(invalid?.direction == .tail)
        let backward = WorkerLookbackLogic.retryDecision(
            failedDirection: .backward, needsFreshTail: false,
            env: env(established: true, lo: 480))
        #expect(backward?.before == 480)
        #expect(backward?.direction == .backward)
        let initial = WorkerLookbackLogic.retryDecision(
            failedDirection: .backward, needsFreshTail: false,
            env: env(established: false, lo: nil))
        #expect(initial?.before == nil)
        let tail = WorkerLookbackLogic.retryDecision(
            failedDirection: .fill, needsFreshTail: false,
            env: env(established: true, lo: 0))
        #expect(tail?.before == nil)
        #expect(tail?.direction == .tail)
        #expect(WorkerLookbackLogic.retryDecision(
            failedDirection: .backward, needsFreshTail: false,
            env: env(established: true, lo: 480, inFlight: true)) == nil)
    }

    /// 尾补续链的修订规则 (复审必修 2):
    /// - 链未接上 previousHi 时续发 before: 本页 b;
    /// - 一旦接上而 end 仍大于 hi ⇒ 读取期间尾部新增长, 必须
    ///   freshTail, 绝不继续往旧端翻;
    /// - backward 页发现 end > hi ⇒ freshTail, b == 0 也不是 stuck;
    /// - tail/fill 链到 b == 0 仍未接上才 stuck。
    @Test func fillContinuationChainsFromCurrentEnd() {
        func page(b: UInt64, e: UInt64, end: UInt64) -> Wire.WorkerActivityResult {
            // 页内容本身与续链决策无关 —— 决策只看边界与合并后事实;
            // 用合法空壳(行由调用方不需要)。
            Wire.WorkerActivityResult(
                lines: [], b: b, e: e, end: end, derived: "gen-a",
                readThrough: 1, complete: false, sourceMissing: false,
                neverStarted: false, sourceLen: end,
                trailingPartial: false, eventsTruncated: false, sourceGap: nil)
        }
        // end <= hi: 无续发。
        #expect(WorkerLookbackLogic.fillContinuation(
            response: page(b: 10, e: 20, end: 20), direction: .tail, beforeSent: nil,
            end: 20, hi: 20, previousHi: nil, generationReplaced: false) == .none)
        // 反例 1 的形状 (复审): 已有 [50,100), tail 得 [150,200)
        // 暂存, fill 得 [100,150) 但 end 涨到 250 —— 链合拢后
        // hi = 200 < end: 必须 freshTail, 绝不 .continue(before: 100)。
        #expect(WorkerLookbackLogic.fillContinuation(
            response: page(b: 100, e: 150, end: 250), direction: .fill, beforeSent: 150,
            end: 250, hi: 200, previousHi: 100, generationReplaced: false) == .freshTail,
                "链合拢而 end 仍大 ⇒ 尾部新增长, 必须 freshTail")
        // 同形状但 end 没涨 (end == hi == 200): 无续发。
        #expect(WorkerLookbackLogic.fillContinuation(
            response: page(b: 100, e: 150, end: 200), direction: .fill, beforeSent: 150,
            end: 200, hi: 200, previousHi: 100, generationReplaced: false) == .none)
        // 链未接上: 续发 before: 本页 b。
        #expect(WorkerLookbackLogic.fillContinuation(
            response: page(b: 120, e: 150, end: 250), direction: .fill, beforeSent: 150,
            end: 250, hi: 200, previousHi: 100, generationReplaced: false) == .continue(before: 120))
        // 反例 2 的形状: backward 到 b == 0, end > hi —— 正常发现尾
        // 增量, freshTail 而非 stuck。
        #expect(WorkerLookbackLogic.fillContinuation(
            response: page(b: 0, e: 50, end: 250), direction: .backward, beforeSent: 50,
            end: 250, hi: 200, previousHi: 200, generationReplaced: false) == .freshTail,
                "backward 到底而 end 增长 ⇒ freshTail, 绝不 stuck")
        // backward 非到底而 end 增长: 同样 freshTail。
        #expect(WorkerLookbackLogic.fillContinuation(
            response: page(b: 30, e: 50, end: 250), direction: .backward, beforeSent: 50,
            end: 250, hi: 200, previousHi: 200, generationReplaced: false) == .freshTail)
        // tail 链头未接上: 续发。
        #expect(WorkerLookbackLogic.fillContinuation(
            response: page(b: 150, e: 250, end: 250), direction: .tail, beforeSent: nil,
            end: 250, hi: 200, previousHi: 100, generationReplaced: false) == .continue(before: 150))
        // b == 0 的 fill 页在几何上总是接上任何 previousHi ≥ 0 的链
        // (连续覆盖 [0, end) 必含旧 hi) —— 因此「链到文件头仍未合拢」
        // 在自洽输入下不可达, .stuck 分支只是合同违背的防御性终态;
        // 此处验证它的映射: 一个 previousHi 比 0 还小的不可能输入
        // 不存在, 但 b == 0 且 end 未涨时不再续发。
        #expect(WorkerLookbackLogic.fillContinuation(
            response: page(b: 0, e: 120, end: 250), direction: .fill, beforeSent: 120,
            end: 250, hi: 250, previousHi: 100, generationReplaced: false) == .none,
                "fill 到文件头且 end 已合拢 ⇒ 无续发")
        // 换代后的页: previousHi 属旧代不作数, b == 0 重新展开。
        #expect(WorkerLookbackLogic.fillContinuation(
            response: page(b: 0, e: 120, end: 250), direction: .fill, beforeSent: 120,
            end: 250, hi: 200, previousHi: 100, generationReplaced: true) == .freshTail,
                "换代后链语境作废, 重新展开")
        // 换代页的尾补方向 (复审 P2-3): generationReplaced 且 hi < end
        // 时, 即使本页 b > 0(新代旧端还有未读)也直接 .freshTail 补
        // 尾 —— 顺着旧 .fill 链多读一页只会走向新代的旧端。
        #expect(WorkerLookbackLogic.fillContinuation(
            response: page(b: 60, e: 120, end: 250), direction: .fill, beforeSent: 120,
            end: 250, hi: 200, previousHi: 100, generationReplaced: true) == .freshTail,
                "换代 b > 0 也直接 freshTail —— 不顺旧链往旧端翻")
        #expect(WorkerLookbackLogic.fillContinuation(
            response: page(b: 150, e: 250, end: 250), direction: .tail, beforeSent: nil,
            end: 250, hi: 200, previousHi: 100, generationReplaced: true) == .freshTail,
                "换代 tail 页同样 freshTail")
        // 换代但尾部无缺口 (end <= hi): 无续发。
        #expect(WorkerLookbackLogic.fillContinuation(
            response: page(b: 60, e: 250, end: 250), direction: .tail, beforeSent: nil,
            end: 250, hi: 250, previousHi: 100, generationReplaced: true) == .none,
                "换代但已读满 ⇒ 无续发")
        // lo == 0 且 end 增长的尾页 (8 日方案的到头后发现): b == 0
        // 且 previousHi == 0 —— b <= previousHi 已合拢, freshTail。
        #expect(WorkerLookbackLogic.fillContinuation(
            response: page(b: 0, e: 250, end: 300), direction: .tail, beforeSent: nil,
            end: 300, hi: 250, previousHi: 200, generationReplaced: false) == .freshTail,
                "lo == 0 的链合拢而 end 又涨 ⇒ freshTail 不报 stuck")
    }
}

// MARK: scroll trigger machine

@Suite("worker lookback scroll trigger")
struct WorkerLookbackScrollTriggerTests {

    /// 拖动远离顶部挂起, 惯性进入顶部触发一次; 停稳/布局清除未消费
    /// 意图; 首次打开/切页签/纯布局 0 次。
    @Test func inertiaIntoTopFiresOnceAndSettleClears() {
        var trigger = WorkerLookbackScrollTrigger()
        // 没有任何输入: 进入顶部也不触发(没有挂起的意图)。
        #expect(trigger.nearTopEntered(movingTowardOlder: true) == .none, "无输入不输出")

        // 远离顶部朝旧端拖动: 挂起, 不触发。
        #expect(trigger.draggedTowardOlder(nearTop: false) == .none)
        // 同一手势内重复 onChanged: 幂等, 不叠加。
        #expect(trigger.draggedTowardOlder(nearTop: false) == .none)
        // 抬手: 意图留给惯性。
        trigger.dragEnded()
        // 惯性进入顶部: 恰触发一次。
        #expect(trigger.nearTopEntered(movingTowardOlder: true) == .fire,
                "惯性到达顶部触发一次")
        // 已消费: 再次进入/停留不重复。
        #expect(trigger.nearTopEntered(movingTowardOlder: true) == .none)

        // 新一轮: 远离顶部拖动挂起, 滚动停稳后意图清除 ——
        // 之后再进入顶部 0 次(停手即失效)。
        var second = WorkerLookbackScrollTrigger()
        #expect(second.draggedTowardOlder(nearTop: false) == .none)
        second.dragEnded()
        second.scrollSettled()
        #expect(second.nearTopEntered(movingTowardOlder: true) == .none,
                "停稳后再到顶部 0 次 —— 停手不误发")

        // 视口扩大而无偏移下降 (复审 P2): 进入顶部但内容并未朝旧
        // 端移动 —— 意图就此消费作废, 既不误触发也不留存。
        var viewportGrowth = WorkerLookbackScrollTrigger()
        #expect(viewportGrowth.draggedTowardOlder(nearTop: false) == .none)
        viewportGrowth.dragEnded()
        #expect(viewportGrowth.nearTopEntered(movingTowardOlder: false) == .none,
                "视口扩大不是浏览意图 —— 不触发")
        #expect(viewportGrowth.nearTopEntered(movingTowardOlder: true) == .none,
                "意图已被消费作废 —— 之后真正移动也不再触发")

        // 布局变化清除: 拖动挂起后前插落地, 意图消亡。
        var third = WorkerLookbackScrollTrigger()
        #expect(third.draggedTowardOlder(nearTop: false) == .none)
        third.dragEnded()
        third.contentLayoutChanged()
        #expect(third.nearTopEntered(movingTowardOlder: true) == .none,
                "布局变化后再到顶部 0 次")
    }

    /// 已在顶部朝旧端拖动立即触发一次, 一次连续手势至多一次。
    @Test func dragAtTopFiresImmediatelyOncePerGesture() {
        var trigger = WorkerLookbackScrollTrigger()
        #expect(trigger.draggedTowardOlder(nearTop: true) == .fire,
                "在顶部朝旧拖动立即触发")
        // 同一手势内的后续 onChanged: 0 次。
        #expect(trigger.draggedTowardOlder(nearTop: true) == .none)
        #expect(trigger.draggedTowardOlder(nearTop: false) == .none)
        trigger.dragEnded()
        // 手势结束后进入顶部也不补发(已消费)。
        #expect(trigger.nearTopEntered(movingTowardOlder: true) == .none)

        // 新手势可以再次触发 —— 拖动用戶的新输入是新的合法意图。
        var second = WorkerLookbackScrollTrigger()
        #expect(second.draggedTowardOlder(nearTop: true) == .fire)
        // 未抬手再次跨过阈值: 同一手势, 0 次。
        #expect(second.draggedTowardOlder(nearTop: true) == .none)
    }

    /// 拖动途中进入顶部: 同一手势的挂起意图在 nearTopEntered 消费,
    /// 恰一次。
    @Test func dragCrossingIntoTopConsumesOnce() {
        var trigger = WorkerLookbackScrollTrigger()
        #expect(trigger.draggedTowardOlder(nearTop: false) == .none)
        // 继续拖动(同一手势), 内容进入顶部: 消费一次。
        #expect(trigger.nearTopEntered(movingTowardOlder: true) == .fire)
        #expect(trigger.nearTopEntered(movingTowardOlder: true) == .none)
    }
}

// MARK: honest annotations

@Suite("worker lookback honest annotations")
struct WorkerLookbackNotesTests {

    private func env(readThrough: UInt64 = 1_767_225_600_000,
                     complete: Bool = false,
                     lo: UInt64? = 0, hi: UInt64? = 100, end: UInt64 = 100,
                     sourceMissing: Bool = false, neverStarted: Bool = false,
                     sourceLen: UInt64? = 100, trailingPartial: Bool = false,
                     eventsTruncated: Bool = false,
                     sourceGap: Wire.WorkerSourceGap? = nil,
                     entryCount: Int = 3, hasError: Bool = false) -> WorkerLookbackNoteEnv {
        WorkerLookbackNoteEnv(
            readThrough: readThrough, complete: complete, lo: lo, hi: hi,
            end: end, sourceMissing: sourceMissing, neverStarted: neverStarted,
            sourceLen: sourceLen, trailingPartial: trailingPartial,
            eventsTruncated: eventsTruncated, sourceGap: sourceGap,
            entryCount: entryCount, hasError: hasError)
    }

    /// 段顶两条固定标注 + 各事实分支按规格区分; 出错时条目不数
    /// 「暂无可显示」。
    @Test func noteBranchesFollowFactsExactly() {
        let neverStarted = WorkerLookbackNotes.notes(
            env(sourceMissing: true, neverStarted: true, sourceLen: nil, entryCount: 0))
        #expect(neverStarted.contains(.neverStartedNoRecords))
        #expect(!neverStarted.contains(.recordsNotFound))
        let missing = WorkerLookbackNotes.notes(
            env(sourceMissing: true, neverStarted: false, sourceLen: nil, entryCount: 0))
        #expect(missing.contains(.recordsNotFound))
        #expect(!missing.contains(.neverStartedNoRecords))
        // 两种真实空态 (终审): sourceLen == 0 是空文件; sourceLen > 0
        // 或 nil 是「有记录但暂无可投影」—— 文案互相区分。
        let empty = WorkerLookbackNotes.notes(env(sourceLen: 0, entryCount: 0))
        #expect(empty.contains(.emptySourceFile))
        #expect(!empty.contains(.nothingDisplayable))
        #expect(!empty.contains(.neverStartedNoRecords))
        #expect(!empty.contains(.recordsNotFound))
        let hasRecords = WorkerLookbackNotes.notes(env(sourceLen: 100, entryCount: 0))
        #expect(hasRecords.contains(.nothingDisplayable))
        #expect(!hasRecords.contains(.emptySourceFile))
        let unknownLen = WorkerLookbackNotes.notes(env(sourceLen: nil, entryCount: 0))
        #expect(unknownLen.contains(.nothingDisplayable),
                "sourceLen 未知按「有记录」处理 —— 不误报空文件")
        #expect(!unknownLen.contains(.emptySourceFile))
        // 出错时: 条目数是失败现场残留, 不下空缺结论 (复审必修 1)。
        let errored = WorkerLookbackNotes.notes(
            env(sourceLen: 0, entryCount: 0, hasError: true))
        #expect(!errored.contains(.nothingDisplayable),
                "出错时不误报「暂无可显示的早期活动」")
        #expect(!errored.contains(.emptySourceFile),
                "出错时也不误报「来源记录为空」")
        // 有错但确实有条目: 同样不出现空缺标注。
        let erroredWithEntries = WorkerLookbackNotes.notes(env(hasError: true))
        #expect(!erroredWithEntries.contains(.nothingDisplayable))
        let full = WorkerLookbackNotes.notes(env())
        #expect(!full.contains(.nothingDisplayable))
        #expect(!full.contains(.neverStartedNoRecords))
        #expect(!full.contains(.recordsNotFound))
        let skipped = WorkerLookbackNotes.notes(
            env(eventsTruncated: true, sourceGap: .skippedLines))
        #expect(skipped.contains(.skippedLinesGap))
        #expect(!skipped.contains(.stoppedSavingGap))
        let stopped = WorkerLookbackNotes.notes(
            env(eventsTruncated: true, sourceGap: .stoppedSaving))
        #expect(stopped.contains(.stoppedSavingGap))
        #expect(!stopped.contains(.skippedLinesGap))
        #expect(!full.contains(.skippedLinesGap) && !full.contains(.stoppedSavingGap))
        #expect(WorkerLookbackNotes.notes(env(trailingPartial: true)).contains(.trailingPartialLine))
        #expect(WorkerLookbackNotes.notes(
            env(complete: true, lo: 0, hi: 100, end: 100)).contains(.reachedEarliestAndEnded))
        #expect(!WorkerLookbackNotes.notes(
            env(complete: false, lo: 0, hi: 100, end: 100)).contains(.reachedEarliestAndEnded))
        #expect(!WorkerLookbackNotes.notes(
            env(complete: true, lo: 30, hi: 100, end: 100)).contains(.reachedEarliestAndEnded))
        #expect(full.contains(.projectedFromStoredMessages))
        if case .readThrough = full.first {} else {
            Issue.record("readThrough note must come first")
        }
    }

    /// 文案: 缺口两条措辞与规格逐字一致, 不含停止位置。
    @Test func noteWordingIsExact() {
        #expect(WorkerLookbackNotes.render(.skippedLinesGap)
            == "后端日志跳过了 8 MiB 预算内放不下的行，之后较小的行仍可能写入；缺口位置未知，回看可能缺文字或条目，工具状态可能停在旧值")
        #expect(WorkerLookbackNotes.render(.stoppedSavingGap)
            == "后端在某处停止保存（超出 8 MiB 合计预算或写入失败），此后的记录没有存下")
        #expect(WorkerLookbackNotes.render(.projectedFromStoredMessages)
            == "由已存消息投影，不含运行时提示")
        #expect(WorkerLookbackNotes.render(.neverStartedNoRecords)
            == "任务没有启动过，没有早期活动可回看")
        #expect(WorkerLookbackNotes.render(.recordsNotFound)
            == "没有找到可回看的记录")
        // 两种真实空态的文案逐字且互相区分 (终审 P2-7)。
        #expect(WorkerLookbackNotes.render(.emptySourceFile) == "来源记录为空（0 字节）")
        #expect(WorkerLookbackNotes.render(.nothingDisplayable) == "有记录，但暂无可显示的早期活动")
        #expect(WorkerLookbackNotes.render(.emptySourceFile)
            != WorkerLookbackNotes.render(.nothingDisplayable))
        #expect(WorkerLookbackNotes.render(.nothingDisplayable)
            != WorkerLookbackNotes.render(.neverStartedNoRecords))
        #expect(WorkerLookbackNotes.render(.nothingDisplayable)
            != WorkerLookbackNotes.render(.recordsNotFound))
        #expect(WorkerLookbackNotes.render(.readThrough(1_767_225_600_000)).hasPrefix("已读到 "))
        #expect(WorkerLookbackNotes.render(.trailingPartialLine).contains("残行"))
    }
}

// MARK: anchor restore with derived isolation

@Suite("lookback anchor restore")
struct WorkerLookbackAnchorTests {

    /// 同代回看锚点命中行校准恢复; 换代或缺失回退页偏移; 锚点解析
    /// 按末段取序号, derived 含冒号也不错认。
    @Test func lookbackAnchorsResolveWithinTheSameGeneration() {
        // 同代命中。
        let hit = WorkerActivityPageResolve.anchor(
            "lb:gen-a:3", closedSegments: [], openStreamId: 1, openRows: 0,
            lookbackDerived: "gen-a", lookbackOrdinals: [1, 3])
        #expect(hit == .lookbackRow(ordinal: 3))
        // 换代: 键里的旧代与当前代不符 —— 不命中。
        #expect(WorkerActivityPageResolve.anchor(
            "lb:gen-old:3", closedSegments: [], openStreamId: 1, openRows: 0,
            lookbackDerived: "gen-new", lookbackOrdinals: [1, 3]) == nil,
                "换代后旧锚点失效")
        // 序号缺失(回读尚浅)不命中。
        #expect(WorkerActivityPageResolve.anchor(
            "lb:gen-a:9", closedSegments: [], openStreamId: 1, openRows: 0,
            lookbackDerived: "gen-a", lookbackOrdinals: [1, 3]) == nil)
        // 没有当前代(未建立)不命中。
        #expect(WorkerActivityPageResolve.anchor(
            "lb:gen-a:3", closedSegments: [], openStreamId: 1, openRows: 0,
            lookbackDerived: nil, lookbackOrdinals: [1, 3]) == nil)
        // derived 含冒号的 UUID 形状也能正确解析 —— 按末段取序号。
        let colonHit = WorkerActivityPageResolve.anchor(
            "lb:018f4c2e-aaaa:bbbb:7", closedSegments: [], openStreamId: 1, openRows: 0,
            lookbackDerived: "018f4c2e-aaaa:bbbb", lookbackOrdinals: [7])
        #expect(colonHit == .lookbackRow(ordinal: 7))
        // 实时行键不受影响。
        #expect(WorkerActivityPageResolve.anchor(
            "s1:2", closedSegments: [], openStreamId: 1, openRows: 3,
            lookbackDerived: "gen-a", lookbackOrdinals: [1]) == .openRow(index: 2))

        // restorePlan 集成: 同代命中走行校准; 换代回退页偏移。
        var memory = WorkerPageMemory(anchorKey: "lb:gen-a:3", following: false)
        memory.offsetY = 480
        memory.rowViewportY = 120
        let hitPlan = WorkerActivityPageResolve.restorePlan(
            memory: memory, closedSegments: [], openStreamId: 1, openRows: 0,
            lookbackDerived: "gen-a", lookbackOrdinals: [1, 3])
        guard case let .rowCalibration(expandSegment, rowKey, savedY) = hitPlan else {
            Issue.record("same-generation lookback anchor must calibrate by row")
            return
        }
        #expect(expandSegment == nil)
        #expect(rowKey == "lb:gen-a:3")
        #expect(savedY == 120)
        memory.anchorKey = "lb:gen-old:3"
        let missPlan = WorkerActivityPageResolve.restorePlan(
            memory: memory, closedSegments: [], openStreamId: 1, openRows: 0,
            lookbackDerived: "gen-new", lookbackOrdinals: [1, 3])
        #expect(missPlan == .pageOffset(target: 480),
                "换代或缺失回退页偏移")
    }
}

// MARK: position preservation math

@Suite("lookback prepend position keeping")
struct WorkerLookbackPositionKeepTests {

    /// 前插位移把滚动位置补偿同一个 delta; 用户滚动在数学上被排除
    /// (文档位置不随滚动变化); 跟随底部或没有基线时绝不写。
    @Test func correctionCompensatesLayoutDisplacementOnly() {
        #expect(WorkerLookbackPositionKeep.correctedOffset(
            previousDocumentY: 500, currentDocumentY: 740,
            currentOffset: 480, following: false) == 720)
        #expect(WorkerLookbackPositionKeep.correctedOffset(
            previousDocumentY: 500, currentDocumentY: 500,
            currentOffset: 900, following: false) == nil)
        #expect(WorkerLookbackPositionKeep.correctedOffset(
            previousDocumentY: nil, currentDocumentY: 740,
            currentOffset: 480, following: false) == nil)
        #expect(WorkerLookbackPositionKeep.correctedOffset(
            previousDocumentY: 500, currentDocumentY: 740,
            currentOffset: 480, following: true) == nil)
        #expect(WorkerLookbackPositionKeep.correctedOffset(
            previousDocumentY: 500, currentDocumentY: 500.3,
            currentOffset: 480, following: false) == nil)
        #expect(WorkerLookbackPositionKeep.correctedOffset(
            previousDocumentY: 500, currentDocumentY: 100,
            currentOffset: 200, following: false) == 0)
    }
}

// MARK: - 复审 P1/P2 新增: 暂存卫生、页字节契约、首行规则

@Suite("worker lookback staging hygiene and byte contracts")
struct WorkerLookbackStagingHygieneTests {

    /// 单页非法的坏页在暂存前就拒绝 (复审 P1-2): 不相接的页如果本
    /// 身携带非法片段 JSON/写序违背, 它绝不进入 lines/staged —— 合
    /// 并机保持空态, 行不落地, 事实不推进。
    @Test func intrinsicallyBadPagesNeverEnterTheCache() throws {
        // 单页写序违背: 片号跳跃 i0 → i2 (页内连续覆盖但内容非法)。
        var doc = DerivedDoc()
        doc.append(fragLine(o: 0, u: 0, k: "text", i: 0, n: 3, d: "a"))
        doc.append(fragLine(o: 0, u: 0, k: "text", i: 2, n: 3, d: "c"))
        var merger = WorkerActivityMerger()
        #expect(throws: WorkerLookbackMergeRejection.self) {
            try mergeTail(&merger, result(doc, derived: "gen-a"), seq: 1)
        }
        #expect(merger.mergedLines().isEmpty, "坏页一片也不落地")
        #expect(!merger.hasEndFacts, "坏页不推进事实")

        // 单页非法片段 JSON。
        let badJson = "definitely not json\n"
        let pageBadJson = Wire.WorkerActivityResult(
            lines: [Wire.WorkerActivityLine(position: 0, raw: badJson)],
            b: 0, e: UInt64(badJson.utf8.count), end: UInt64(badJson.utf8.count),
            derived: "gen-a", readThrough: 1, complete: false,
            sourceMissing: false, neverStarted: false, sourceLen: nil,
            trailingPartial: false, eventsTruncated: false, sourceGap: nil)
        var merger2 = WorkerActivityMerger()
        #expect(throws: WorkerLookbackMergeRejection.self) {
            try mergeTail(&merger2, pageBadJson, seq: 1)
        }
        #expect(merger2.mergedLines().isEmpty)

        // 单页坏工具单元(解码失败)同样拒绝。
        var docBadTool = DerivedDoc()
        docBadTool.append(fragLine(o: 0, u: 0, k: "tool", d: "{\"not\":\"a tool\"}"))
        var merger3 = WorkerActivityMerger()
        #expect(throws: WorkerLookbackMergeRejection.self) {
            try mergeTail(&merger3, result(docBadTool, derived: "gen-a"), seq: 1)
        }

        // 合法分页不误伤: 截断形状(首行 i > 0, 位置 > 0)依然合法。
        var lines: [(position: UInt64, raw: String)] = []
        var cursor: UInt64 = 0
        func lay(_ raw: String) {
            lines.append((cursor, raw))
            cursor += UInt64(raw.utf8.count)
        }
        // 先用一段把位置推离 0 —— 构造「区间从中间开始」的单页形状
        // 需要 b > 0: 手工构造页行(位置从 100 起)。
        lines = []
        cursor = 100
        lay(fragLine(o: 0, u: 0, k: "text", i: 1, n: 3, d: "中"))
        lay(fragLine(o: 0, u: 0, k: "text", i: 2, n: 3, d: "尾"))
        let truncatedPage = Wire.WorkerActivityResult(
            lines: lines.map { Wire.WorkerActivityLine(position: $0.position, raw: $0.raw) },
            b: 100, e: cursor, end: cursor + 500,
            derived: "gen-a", readThrough: 1, complete: false,
            sourceMissing: false, neverStarted: false, sourceLen: nil,
            trailingPartial: false, eventsTruncated: false, sourceGap: nil)
        var merger4 = WorkerActivityMerger()
        _ = try mergeBackward(&merger4, truncatedPage, seq: 1)
        #expect(merger4.lo == 100, "合法截断分页照常并入")
    }

    /// 文件开头的首行必须是 i == 0 (复审 P2-7): 位置 0 之前不存在
    /// 任何字节, 首行是 i > 0 的片中段即非法; 位置 > 0 才允许截头。
    @Test func fileStartingFirstLineMustBeFragmentZero() throws {
        // position == 0 且首行 i == 1: 非法。
        let first = fragLine(o: 0, u: 0, k: "text", i: 1, n: 3, d: "中")
        let second = fragLine(o: 0, u: 0, k: "text", i: 2, n: 3, d: "尾")
        var lines: [(position: UInt64, raw: String)] = [(0, first)]
        lines.append((UInt64(first.utf8.count), second))
        #expect(throws: WorkerLookbackProjectionError.interleavedOrIncompleteUnits) {
            try WorkerLookbackProjection.project(lines: lines)
        }
        // position > 0 的同样形状合法(分页截断)。
        let offsetLines: [(position: UInt64, raw: String)] = [
            (100, first),
            (100 + UInt64(first.utf8.count), second),
        ]
        #expect(try WorkerLookbackProjection.project(lines: offsetLines).isEmpty,
                "截头单元不齐全不显示 —— 但绝不报错")
    }

    /// 整页字节硬上限 (复审 P2-7): `[b, e)` 超过 64 KiB 即非法。
    @Test func pagesBeyondPageMaxBytesAreRejected() throws {
        // 构造一页行, 总字节恰超 64 KiB。用大行(近 16 KiB)五段。
        var doc = DerivedDoc()
        let chunk = String(repeating: "x", count: 15_000)
        for index in 0..<5 {
            doc.append(fragLine(o: UInt64(index), u: 0, k: "text", d: chunk))
        }
        #expect(doc.end > 64 * 1024, "夹具必须真的超过 64 KiB")
        let wholePage = result(doc, before: nil, maxBytes: 200_000, derived: "gen-a")
        #expect(wholePage.e - wholePage.b > 64 * 1024)
        var merger = WorkerActivityMerger()
        #expect(throws: WorkerLookbackMergeRejection.self) {
            try mergeTail(&merger, wholePage, seq: 1)
        }
        // 恰在上限内的一页合法: 前四段。
        var docSmall = DerivedDoc()
        for index in 0..<4 {
            docSmall.append(fragLine(o: UInt64(index), u: 0, k: "text", d: chunk))
        }
        #expect(docSmall.end <= 64 * 1024)
        var okMerger = WorkerActivityMerger()
        _ = try mergeTail(&okMerger, result(docSmall, derived: "gen-a"), seq: 1)
        #expect(okMerger.hi == docSmall.end)
    }

    /// 逐字节相等 (复审 P2-7): 同位置行的内容比较按 UTF-8 字节 —
    /// 规范等价但字节不同的序列是冲突, 字节相同的重复是合法重读。
    @Test func samePositionComparisonIsByteExact() throws {
        var doc = DerivedDoc()
        // NFC 与 NFD 的 é: Unicode 规范等价, UTF-8 字节不同。
        let nfc = "\u{e9}"
        let nfd = "e\u{301}"
        #expect(Array(nfc.utf8) != Array(nfd.utf8), "UTF-8 字节不同(规范等价)")
        let rawNfc = fragLine(o: 0, u: 0, k: "text", d: nfc)
        // 手工构造 NFD 版本(fragLine 对 d 的编码是 JSON 字符串 —
        // 两种分解编码出不同的 UTF-8)。注意: Swift String 的 ==
        // 是规范等价 —— 这两个 raw 作为 String 反而相等, 这正是
        // 合并机必须按字节比较的原因。
        let rawNfd = fragLine(o: 0, u: 0, k: "text", d: nfd)
        #expect(Array(rawNfc.utf8) != Array(rawNfd.utf8),
                "raw 行的 UTF-8 字节不同")
        doc.append(rawNfc)
        var merger = WorkerActivityMerger()
        _ = try mergeTail(&merger, result(doc, derived: "gen-a"), seq: 1)
        // 同位置回读 NFD 字节: 规范等价但字节不同 —— 冲突。
        let nfdPage = Wire.WorkerActivityResult(
            lines: [Wire.WorkerActivityLine(position: 0, raw: rawNfd)],
            b: 0, e: UInt64(rawNfd.utf8.count), end: UInt64(rawNfd.utf8.count),
            derived: "gen-a", readThrough: 2, complete: false,
            sourceMissing: false, neverStarted: false, sourceLen: nil,
            trailingPartial: false, eventsTruncated: false, sourceGap: nil)
        var conflictMerger = merger
        #expect(throws: WorkerLookbackMergeRejection.conflictingLines(position: 0)) {
            try mergeTail(&conflictMerger, nfdPage, seq: 2)
        }
        // 同位置回读完全相同的字节: 合法重读, 位置去重。
        let samePage = Wire.WorkerActivityResult(
            lines: [Wire.WorkerActivityLine(position: 0, raw: rawNfc)],
            b: 0, e: UInt64(rawNfc.utf8.count), end: UInt64(rawNfc.utf8.count),
            derived: "gen-a", readThrough: 3, complete: false,
            sourceMissing: false, neverStarted: false, sourceLen: nil,
            trailingPartial: false, eventsTruncated: false, sourceGap: nil)
        _ = try mergeTail(&merger, samePage, seq: 3)
        #expect(merger.mergedLines().count == 1, "字节相同的重读去重")
    }

    /// discardStaged (复审 P1-2): 连续区间保持有效, 未并入的暂存
    /// 页连同行整体消失; 同代重读那些范围得以干净落地。
    @Test func discardStagedKeepsTheIntervalAndDropsTheRest() throws {
        var doc = DerivedDoc()
        for index in 0..<6 {
            doc.append(contentsOf: textLines(o: UInt64(index), u: 0,
                                             content: "第\(index)条", budget: 400))
        }
        let p2 = doc.positions[2]
        let p4 = doc.positions[4]
        func manualPage(from startPos: UInt64, to endPos: UInt64) -> Wire.WorkerActivityResult {
            var lines: [Wire.WorkerActivityLine] = []
            for (i, pos) in doc.positions.enumerated() where pos >= startPos && pos < endPos {
                lines.append(Wire.WorkerActivityLine(position: pos, raw: doc.raws[i]))
            }
            return Wire.WorkerActivityResult(
                lines: lines, b: startPos, e: endPos, end: doc.end,
                derived: "gen-a", readThrough: 1_000, complete: false,
                sourceMissing: false, neverStarted: false, sourceLen: doc.end,
                trailingPartial: false, eventsTruncated: false, sourceGap: nil)
        }
        var merger = WorkerActivityMerger()
        _ = try mergeBackward(&merger, manualPage(from: 0, to: p2), seq: 1)
        _ = try mergeBackward(&merger, manualPage(from: p4, to: doc.end), seq: 2)
        #expect(merger.hi == p2, "尾段暂存中")
        #expect(merger.mergedLines().count == 2)
        // discardStaged: 区间不动, 暂存行消失。
        merger.discardStaged()
        #expect(merger.lo == 0 && merger.hi == p2, "连续区间保持有效")
        #expect(merger.mergedLines().count == 2, "并入的行不动")
        #expect(merger.tilesContinuously())
        // 重新读回那段范围: 干净落地, 级联照常。
        _ = try mergeBackward(&merger, manualPage(from: p2, to: p4), seq: 3)
        #expect(merger.hi == p4)
        _ = try mergeBackward(&merger, manualPage(from: p4, to: doc.end), seq: 4)
        #expect(merger.hi == doc.end, "重读段重新并入, 不再撞坏行")
        #expect(merger.tilesContinuously())
        #expect(try projected(merger).count == 6)
    }
}

// MARK: - 复审 P1: 终态尾补恢复入口

@Suite("worker lookback tail-entry recovery")
struct WorkerLookbackTailEntryTests {

    private func env(established: Bool = true, lo: UInt64? = 0, hi: UInt64? = 100,
                     end: UInt64 = 100, complete: Bool = false,
                     inFlight: Bool = false, hasError: Bool = false) -> WorkerLookbackDecisionEnv {
        WorkerLookbackDecisionEnv(established: established, lo: lo, hi: hi,
                                  end: end, complete: complete,
                                  inFlight: inFlight, hasError: hasError)
    }

    /// 被打断场景的原子事实 (复审 P1-1): `[0, H)` 已读, complete
    /// 先到, hi < end —— 「加载更早」与「检查新写入」都不适用, 但
    /// 「补齐剩余活动」必须提供, 且它发的是省略 before 的尾部读。
    @Test func interruptedTailFillOffersResumeGap() {
        // 完整读满: 无入口。
        #expect(WorkerLookbackLogic.tailEntryOffered(
            env(hi: 100, end: 100, complete: true)) == nil)
        // !complete: checkNew 风味。
        #expect(WorkerLookbackLogic.tailEntryOffered(
            env(hi: 100, end: 100, complete: false)) == .checkNew)
        // !complete 且有缺口: 仍是 checkNew(补链连同新增长一起补)。
        #expect(WorkerLookbackLogic.tailEntryOffered(
            env(hi: 80, end: 100, complete: false)) == .checkNew)
        // 被打断的原子场景: complete && hi < end ⇒ resumeGap。
        #expect(WorkerLookbackLogic.tailEntryOffered(
            env(hi: 80, end: 100, complete: true)) == .resumeGap,
                "complete 但尾部有缺口 ⇒ 补齐剩余活动入口")
        // 出错或在途: 无入口。
        #expect(WorkerLookbackLogic.tailEntryOffered(
            env(hi: 80, end: 100, complete: true, hasError: true)) == nil)
        // 未建立: 无入口。
        #expect(WorkerLookbackLogic.tailEntryOffered(
            env(established: false, hi: nil, end: 0, complete: true)) == nil)

        // resumeGap 的决策: 省略 before 的尾部读。
        let decision = WorkerLookbackLogic.tailFillDecision(
            env(hi: 80, end: 100, complete: true))
        #expect(decision?.before == nil)
        #expect(decision?.direction == .tail)
        // 在途 0 次。
        #expect(WorkerLookbackLogic.tailFillDecision(
            env(hi: 80, end: 100, complete: true, inFlight: true)) == nil)
        // 读满后 0 次 —— 不重复打扰服务器。
        #expect(WorkerLookbackLogic.tailFillDecision(
            env(hi: 100, end: 100, complete: true)) == nil)
    }

    /// checkNewOffered 的既有语义保持: 只是 tailEntry 的 checkNew
    /// 风味 —— complete 的任务不提供, 即使 lo == 0。
    @Test func checkNewOfferedStaysTheCheckNewFlavor() {
        #expect(WorkerLookbackLogic.checkNewOffered(
            env(hi: 80, end: 100, complete: false)))
        #expect(!WorkerLookbackLogic.checkNewOffered(
            env(hi: 80, end: 100, complete: true)),
                "complete 的任务没有「检查新写入」— 缺口走「补齐剩余」")
    }
}

// MARK: - 终审新增: 原子换代、视口作废、双帧保位

@Suite("worker lookback final-review contracts")
struct WorkerLookbackFinalReviewTests {

    /// 纯机原子换代 (终审 P2-2): 已装入旧代 A 的合并机喂入「页边
    /// 界合法但片号非法的新代 B」—— 直接调用 merge(不经副本纪
    /// 律)也绝不丢旧代: 抛错且 derived、行、区间、事实完整保留。
    @Test func generationReplacementIsAtomicInsideTheMerger() throws {
        var genA = DerivedDoc()
        genA.append(contentsOf: textLines(o: 0, u: 0, content: "旧代的合法内容"))
        var merger = WorkerActivityMerger()
        _ = try mergeTail(&merger, result(genA, derived: "gen-a", readThrough: 5_000), seq: 1)
        let beforeLines = merger.mergedLines().map { "\($0.position):\($0.raw)" }
        let beforeHi = merger.hi
        let beforeLo = merger.lo
        let beforeEnd = merger.end
        let beforeReadThrough = merger.readThrough

        // 新代 B: 行有换行、字节严密、边界合法 —— 但片号跳跃
        // (i0 之后直接 i2), 单页内容非法。
        var genB = DerivedDoc()
        genB.append(fragLine(o: 0, u: 0, k: "text", i: 0, n: 3, d: "x"))
        genB.append(fragLine(o: 0, u: 0, k: "text", i: 2, n: 3, d: "z"))
        let evilPage = result(genB, derived: "gen-evil", readThrough: 9_000, complete: true)
        #expect(throws: WorkerLookbackMergeRejection.self) {
            try merger.merge(evilPage, requestSeq: 2, direction: .tail, beforeSent: nil)
        }
        // 直接调用后的合并机: 旧代分毫未动。
        #expect(merger.derived == "gen-a", "坏新代绝不能换代 —— 即使绕过副本纪律")
        #expect(merger.hi == beforeHi && merger.lo == beforeLo)
        #expect(merger.end == beforeEnd)
        #expect(merger.readThrough == beforeReadThrough)
        #expect(merger.mergedLines().map { "\($0.position):\($0.raw)" } == beforeLines,
                "旧代的行一片不少")
        let entries = try projected(merger)
        #expect(entries.count == 1, "旧代投影完好")

        // 合法新代照常换代 —— 原子性不妨碍正常流程。
        var genC = DerivedDoc()
        genC.append(contentsOf: textLines(o: 0, u: 0, content: "合法的新代"))
        _ = try merger.merge(result(genC, derived: "gen-c"), requestSeq: 3,
                             direction: .tail, beforeSent: nil)
        #expect(merger.derived == "gen-c")
    }

    /// 视口扩大不误触 (终审 P2-4): 复现「偏移 700→650 仍在屏外,
    /// 视口扩大到 720 偏移不变」—— viewportResized 作废旧阈值下
    /// 的意图, 之后进入顶部 0 次。
    @Test func viewportGrowthDuringInertiaNeverFires() {
        var trigger = WorkerLookbackScrollTrigger()
        // 远离顶部拖动(偏移 700, 视口 600: 顶部阈值 600, 不在顶部)
        // —— 意图挂起。
        #expect(trigger.draggedTowardOlder(nearTop: false) == .none)
        // 惯性把偏移推到 650 —— 仍在屏外; 抬手。
        trigger.dragEnded()
        // 页头横条消失, 视口扩大到 720: 阈值变化, 意图立即作废。
        trigger.viewportResized()
        // 偏移不变但 nearTop 变真 —— 即使带着「移动过」的事实上报,
        // 意图已死, 0 次触发。
        #expect(trigger.nearTopEntered(movingTowardOlder: true) == .none,
                "视口扩大后偏移不变的 nearTop 翻转绝不触发")
    }

    /// 首帧无锚也采集基线 (终审必修 1): 首个可测量帧尚无锚点时
    /// 基线照存; 次帧前插使原首行下移、新行成为首行, 用上一帧
    /// 锚点三元组正确输出补偿 —— 而不是因首帧没存基线而跳过。
    /// 测试驱动的是生产方法 measureDocumentY/processFrame。
    @Test func firstMeasurableFrameSavesBaselineWithoutAnAnchor() {
        // 首帧: 尚无锚点(nil), 但两行已测量 —— 基线必须入库。
        let frame1Measured = WorkerLookbackPositionKeep.measureDocumentY(
            positions: ["s1:0": 20.0, "s1:1": 140.0], offset: 480.0)
        let frame1 = WorkerLookbackPositionKeep.processFrame(
            previousBaseline: [:], measured: frame1Measured,
            anchor: nil, currentOffset: 480.0, following: false)
        #expect(frame1.baseline["s1:0"] == 500.0,
                "首帧无锚也存基线 —— 文档坐标 = 视口坐标 + 偏移")
        #expect(frame1.baseline["s1:1"] == 620.0)
        #expect(frame1.correction == nil, "无锚点无补偿 —— 但基线已在")

        // 首帧之后定锚: 视图顺序是先补偿(用上一帧锚点)再换锚。
        // 次帧: 回看行前插, "s1:0" 被推到视口 260(文档 740),
        // 新行 "lb:gen-a:0" 占据原首位并成为新首行 —— 但补偿用
        // 的是上一帧锚点 "s1:0", 它在基线与本帧测量中都在。
        let frame2Measured = WorkerLookbackPositionKeep.measureDocumentY(
            positions: ["lb:gen-a:0": 20.0, "s1:0": 260.0, "s1:1": 380.0],
            offset: 480.0)
        let frame2 = WorkerLookbackPositionKeep.processFrame(
            previousBaseline: frame1.baseline, measured: frame2Measured,
            anchor: "s1:0", currentOffset: 480.0, following: false)
        #expect(frame2.correction == 720.0,
                "前插 +240 ⇒ 补偿 +240 —— 不是 nil: 首帧基线救回了本帧补偿")
        // 若首帧没存基线(旧行为), previousBaseline["s1:0"] 缺失:
        let skipped = WorkerLookbackPositionKeep.processFrame(
            previousBaseline: [:], measured: frame2Measured,
            anchor: "s1:0", currentOffset: 480.0, following: false)
        #expect(skipped.correction == nil,
                "对照: 基线缺失 ⇒ 补偿必然跳过 —— 这正是修复的形状")
    }

    /// 双帧前插保位 (终审 P2-5): 新行插在原首行上方并成为首个可
    /// 见行、旧锚点行仍在 positions 中 —— 用旧锚点的上一帧文档坐
    /// 标算出正确补偿; 先换锚点的错误顺序下补偿必然缺失。
    @Test func prependCompensationUsesThePreviousFramesAnchor() {
        // 上一帧: 首行 "s1:0" 文档位置 500, 当前偏移 480。
        // 本帧: 回看新行前插, "s1:0" 被推到 740 —— 用旧锚点补偿。
        let correction = WorkerLookbackPositionKeep.correctedOffset(
            previousDocumentY: 500, currentDocumentY: 740,
            currentOffset: 480, following: false)
        #expect(correction == 720,
                "旧锚点位移 +240 ⇒ 滚动位置补偿 +240, 读者原位不动")
        // 错误顺序的数学后果: 新锚点(前插行)上一帧不存在 ⇒ 基线
        // 缺失 ⇒ correctedOffset 返回 nil, 本帧补偿丢失 —— 这正是
        // 视图必须先补偿再换锚点的原因。
        #expect(WorkerLookbackPositionKeep.correctedOffset(
            previousDocumentY: nil, currentDocumentY: 240,
            currentOffset: 480, following: false) == nil,
                "新锚点无基线 ⇒ 换锚点后再补偿必然跳过")
    }
}


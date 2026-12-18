import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

/// The keyed window rows in load order, derived from the same array
/// production renders (`rows(for:)`'s history cases) — never a second
/// model-facing probe (§8.3 清理: historyRowsForTest 已删).
@MainActor
private func windowRows(_ model: AppModel, _ sessionId: String) -> [(key: String, row: Wire.HistoryRow)] {
    model.rows(for: sessionId).compactMap { row in
        if case let .history(wire, key) = row { return (key, wire) }
        return nil
    }
}


/// iphone-loading-design §8.3 item 6: 「真用同一个原始会话经 Rust
/// project_history 生成真实投影…Swift 从近期100条翻到最早逐键/字段
/// 对比…别同源自证」。The shared fixture
/// `mobile/fixtures/wire/history-projection-shared.json` carries ONE
/// canonical raw session plus the pages the REAL Rust `project_history`
/// produces for it — drift-guarded byte-for-byte by
/// `src/context/history_fixture_tests.rs`. This suite never re-derives
/// any row: the fixture pages are the server truth for the scripted
/// connection AND the key/field expectation for the assembled window.
/// Audit §5 use cases live in the raw session: same-text-different-id
/// (5/105), multi-block message (102), compression point (150..160),
/// genuinely cross-page tool result (use at 399, result message at 401).

@Suite("rust projection key-by-key comparison")
@MainActor
struct RustProjectionComparisonTests {
    struct SharedFixture {
        let document: JSONValue
        let pages: [JSONValue]
    }

    private func loadSharedFixture() throws -> SharedFixture {
        let document = try fixtureJSON("history-projection-shared.json")
        let pages = try #require(document["pages"]?.array)
        #expect(pages.count == 5, "the Rust-projected page chain is complete")
        return SharedFixture(document: document, pages: pages)
    }

    /// The server truth straight out of the shared fixture: page 0 is
    /// the newest page; `beforeMessageId` selects the next older page
    /// whose upper bound sits below it.
    private func sharedRoutes(_ fixture: SharedFixture) -> (String, JSONValue?) -> JSONValue? {
        sharedRoutes(fixture.pages)
    }

    private func sharedRoutes(_ pages: [JSONValue]) -> (String, JSONValue?) -> JSONValue? {
        let base = fixtureRoutes()
        return { method, params in
            guard method == "session/history" else {
                return base(method, params)
            }
            guard let before = params?["beforeMessageId"]?.number.map(UInt64.init) else {
                return pages.first
            }
            for page in pages {
                if let last = page["lastMessageId"]?.number.map(UInt64.init), last < before {
                    return page
                }
            }
            // Should never happen in a correct walk — the client stops
            // at hasMoreBefore=false. An honest miss beats a wrong page.
            return .object([
                "rows": .array([]),
                "firstMessageId": .null,
                "lastMessageId": .null,
                "hasMoreBefore": .bool(false),
                "legacyFormat": .bool(false),
            ])
        }
    }

    /// Every key of the fixture projection in window order, plus the
    /// parallel per-row field expectation.
    private struct ExpectedRow {
        let key: String
        let fields: [String: JSONValue]
    }

    private func expectedRows(_ fixture: SharedFixture) throws -> [ExpectedRow] {
        try expectedRows(fixture.pages)
    }

    private func expectedRows(_ pages: [JSONValue]) throws -> [ExpectedRow] {
        var out: [ExpectedRow] = []
        var occurrences: [UInt64: Int] = [:]
        for page in pages.reversed() {
            for row in try #require(page["rows"]?.array) {
                let key: String
                if row["kind"] == .string("compressionPoint") {
                    key = "c:" + (row["blockId"]?.string ?? "?")
                } else {
                    let id = try #require(row["messageId"]?.number.map(UInt64.init))
                    let index = occurrences[id] ?? 0
                    occurrences[id] = index + 1
                    key = "m:\(id):\(index)"
                }
                var rowFields: [String: JSONValue] = [:]
                if case let .object(map) = row { rowFields = map }
                out.append(ExpectedRow(key: key, fields: rowFields))
            }
        }
        return out
    }

    /// The exact row fields of the client's Wire projection, keyed the
    /// same way the fixture expectation is — the comparison surface.
    private func fields(of row: Wire.HistoryRow) -> [String: JSONValue] {
        var out: [String: JSONValue] = [:]
        if let id = row.messageId { out["messageId"] = .number(Double(id)) }
        switch row {
        case let .user(_, text):
            out["kind"] = .string("user")
            out["text"] = .string(text)
        case let .assistantText(_, text):
            out["kind"] = .string("assistantText")
            out["text"] = .string(text)
        case let .thinking(_, text):
            out["kind"] = .string("thinking")
            out["text"] = .string(text)
        case .hiddenReasoning:
            out["kind"] = .string("hiddenReasoning")
        case let .toolCall(_, callId, name, input, taskId, result):
            out["kind"] = .string("toolCall")
            out["callId"] = .string(callId)
            out["name"] = .string(name)
            if let input { out["input"] = input }
            if let taskId { out["taskId"] = .string(taskId) }
            if let result { out["result"] = result }
        case let .runtimeContinuation(_, text):
            out["kind"] = .string("runtimeContinuation")
            out["text"] = .string(text)
        case let .summary(_, topic, summary):
            out["kind"] = .string("summary")
            out["topic"] = .string(topic)
            out["summary"] = .string(summary)
        case let .compressionPoint(blockId, topic, summary, covered):
            out["kind"] = .string("compressionPoint")
            out["blockId"] = .string(blockId)
            out["topic"] = .string(topic)
            out["summary"] = .string(summary)
            out["coveredMessages"] = .number(Double(covered))
        case let .other(_, label, content):
            out["kind"] = .string("other")
            out["label"] = .string(label)
            if let content { out["content"] = content }
        }
        return out
    }

    /// Boot a harness whose session/history serves the given fixture
    /// pages, view the session and page to the earliest — the shared
    /// walk every comparison performs. Returns the booted model.
    @MainActor
    private func bootFullyPaged(
        route: @escaping (String, JSONValue?) -> JSONValue?
    ) async throws -> AppModel {
        let (model, _, factory, _) = makeHarness()
        factory.route = route
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.openProject(PK)
        await expectPublished("sessions listed", model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let session = model.sessions[PK]!.first!
        await model.view(session: session, projectKey: PK)
        if model.historyCursors[SID] == nil {
            // len-0 sessions have no cursor at all — the window is
            // already complete.
            await expectPublished("history evaluated", model.$historyHasMore) {
                $0[SID] != nil
            }
        }
        for _ in 0..<12 {
            guard model.historyHasMore[SID] == true,
                  model.historyCursors[SID] != nil else { break }
            let before = model.historyCursors[SID] ?? .max
            await model.loadOlderHistory(sessionId: SID)
            await expectPublished("cursor advanced below \(before)",
                                  model.$historyCursors) {
                ($0[SID] ?? .max) < before
            }
        }
        #expect(model.historyHasMore[SID] != true, "the earliest page is reached")
        return model
    }

    /// Key-by-key, field-by-field comparison of one assembled window
    /// against the fixture projection of the same page chain.
    @MainActor
    private func compareWindow(_ model: AppModel,
                               againstPages pages: [JSONValue],
                               label: String) throws {
        let expected = try expectedRows(pages)
        let itemRows = windowRows(model, SID)
        #expect(itemRows.map(\.key) == expected.map(\.key),
                "\(label): every key of the Rust projection, in order")
        #expect(itemRows.count == expected.count)
        var mismatches: [String] = []
        for (item, expectation) in zip(itemRows, expected) {
            let actual = fields(of: item.row)
            for (field, want) in expectation.fields {
                if !jsonEquivalent(actual[field], want) {
                    mismatches.append("\(expectation.key).\(field)")
                }
            }
            for field in actual.keys where expectation.fields[field] == nil
                && field != "kind" {
                mismatches.append("\(expectation.key).\(field): client-only field")
            }
        }
        #expect(mismatches.isEmpty, "\(label) field mismatches: \(mismatches.prefix(6))")
        // Ordering is asserted key-by-key above: itemRows is the exact
        // array production renders, compared against the fixture order
        // element by element — a monotone-sort proxy would add nothing.
    }

    /// 主验收: 从近期100条逐页翻到最早,装配窗口与 Rust 投影逐键逐字段。
    @Test func fullyLoadedWindowMatchesRustProjectionKeyByKey() async throws {
        let fixture = try loadSharedFixture()
        let model = try await bootFullyPaged(route: sharedRoutes(fixture.pages))
        #expect(model.historyCursors[SID] == 1, "the window starts at message 1")
        try compareWindow(model, againstPages: fixture.pages, label: "main")

        // Audit use-case assertions on the REAL projection now:
        let rows = RowsReducer.displayRows(model.rows(for: SID))
        // 1. same text at different IDs stays two distinct rows.
        let duplicateTextRows = rows.filter {
            if case let .user(_, text) = $0 { return text == "同文不同ID的相同文本" }
            return false
        }
        #expect(duplicateTextRows.count == 2,
                "same text different IDs — identity is never the content")
        #expect(duplicateTextRows[0].key != duplicateTextRows[1].key)
        // 2. multi-block message: message 102's rows are adjacent in
        //    block order.
        let keys = rows.map(\.key)
        if let thinkingIdx = keys.firstIndex(of: "hist:m:102:0"),
           keys.count > thinkingIdx + 1 {
            #expect(keys[thinkingIdx + 1] == "hist:m:102:1",
                    "multi-block message rows are adjacent in block order")
        } else {
            Issue.record("message 102's first row missing")
        }
        // 3. the compression point survived paging.
        let compression = rows.first {
            if case let .system(_, _, text, _) = $0 {
                return text.contains("压缩")
            }
            return false
        }
        #expect(compression != nil, "the compression point survived paging")
        // 4. genuinely cross-page tool result: call-x's use row (message
        //    399) carries the result whose own message id is 401 — a
        //    message of the NEWEST page, merged backwards across the
        //    page boundary by the Rust projection itself.
        let callX = flatten(rows).first {
            if case let .tool(_, tool) = $0 { return tool.callId == "call-x" }
            return false
        }
        #expect(callX != nil)
        if case let .tool(_, tool)? = callX {
            #expect(tool.resultPreview == "cross-page result content for call-x",
                    "the cross-page result is on the row")
            #expect(tool.running == false)
        }
        // 5. the cross-page use row and the same-page pair group as the
        //    projection shapes them; member keys survive grouping.
        let flatKeys = flatten(rows).map(\.key).filter { $0.hasPrefix("hist:") }
        let windowKeys = windowRows(model, SID).map { "hist:" + $0.key }
        #expect(Set(flatKeys) == Set(windowKeys),
                "flattened display rows are exactly the window's rows")
        #expect(flatKeys.count == Set(flatKeys).count, "no key appears twice")
        // 6. anchor recovery through members for every grouped member.
        for row in rows {
            if case let .toolGroup(groupKey, _, members) = row {
                for member in members {
                    #expect(ChatAnchorResolve.topLevelKey(for: member.key, in: rows) == groupKey,
                            "every member resolves to the group after the re-key")
                }
            }
        }
    }

    /// Structural JSON equality insensitive to integer/float width —
    /// serde_json renders ids as integers, the client's decoder stores
    /// all numbers in one channel.
    private func jsonEquivalent(_ lhs: JSONValue?, _ rhs: JSONValue) -> Bool {
        guard let lhs else { return false }
        switch (lhs, rhs) {
        case let (.number(a), .number(b)): return a == b
        case let (.string(a), .string(b)): return a == b
        case let (.bool(a), .bool(b)): return a == b
        case (.null, .null): return true
        case let (.array(a), .array(b)):
            guard a.count == b.count else { return false }
            return zip(a, b).allSatisfy { jsonEquivalent($0, $1) }
        case let (.object(a), .object(b)):
            guard Set(a.keys) == Set(b.keys) else { return false }
            return a.keys.allSatisfy { jsonEquivalent(a[$0], b[$0] ?? .null) }
        default: return false
        }
    }

    /// Flatten display rows, expanding tool groups into their members —
    /// the row identity universe the transcript actually renders.
    private func flatten(_ rows: [RowsReducer.DisplayRow]) -> [RowsReducer.DisplayRow] {
        rows.flatMap { row -> [RowsReducer.DisplayRow] in
            if case let .toolGroup(_, _, members) = row { return members }
            return [row]
        }
    }

    /// 分页边界矩阵(审计 0/1/99/100/101):共享夹具里由真实 Rust
    /// project_history 生成、并由 Rust 漂移守卫逐字节核验的小会话
    /// 页面链 — Swift 逐链走过、与记录逐键逐字段比对,不另造期望。
    @Test(arguments: ["len-0", "len-1", "len-99", "len-100", "len-101"])
    func boundaryCaseWindowMatchesRustProjection(caseName: String) async throws {
        let fixture = try loadSharedFixture()
        let cases = try #require(fixture.document["cases"]?.array)
        let theCase = try #require(cases.first { $0["name"]?.string == caseName })
        let pages = try #require(theCase["pages"]?.array)
        let model = try await bootFullyPaged(route: sharedRoutes(pages))
        try compareWindow(model, againstPages: pages, label: caseName)
        // The walk terminated exactly at the recorded earliest page.
        if try #require(theCase["length"]?.number) == 0 {
            #expect(model.history[SID]?.isEmpty != false,
                    "len-0: the empty window is honest")
        } else {
            let earliest = try #require(pages.last)
            #expect(model.historyCursors[SID] == earliest["firstMessageId"]?.number.map(UInt64.init),
                    "\(caseName): cursor sits at the earliest page's first message")
        }
    }

    /// 夹具完整性(迁移自 RustFixtureBoundaryTests 的独有断言):跨页
    /// 工具结果必须真跨页、压缩点恰一次 — 与 Rust 漂移守卫两侧互证。
    @Test func sharedFixtureKeepsGenuineCrossPageBoundaries() throws {
        let document = try fixtureJSON("history-projection-shared.json")
        let pages = try #require(document["pages"]?.array)
        let newest = try #require(pages.first)
        #expect(newest["firstMessageId"]?.number == 401)
        var usePageIndex: Int?
        for (index, page) in pages.enumerated() {
            for row in page["rows"]?.array ?? [] {
                if row["kind"] == .string("toolCall"), row["callId"] == .string("call-x") {
                    usePageIndex = index
                    #expect(row["result"]?["messageId"] == .number(401),
                            "result.messageId pins the cross-page merge")
                }
            }
        }
        #expect(try #require(usePageIndex) > 0,
                "the use row is on an OLDER page than the result message")
        for page in pages {
            for row in page["rows"]?.array ?? [] {
                #expect(row["messageId"] != .number(401),
                        "the pure result message projects no row of its own")
            }
        }
        var compressionCount = 0
        for page in pages {
            compressionCount += (page["rows"]?.array ?? []).filter {
                $0["kind"] == .string("compressionPoint")
            }.count
        }
        #expect(compressionCount == 1)
    }

    /// live 全窗比较(审计补缺):先翻到最早建立完整窗口,再注入未
    /// 确认的 live 片段 — 历史键序不变,未确认片段共存且不降级。
    @Test func unconfirmedLiveFragmentCoexistsWithFullyPagedWindow() async throws {
        let fixture = try loadSharedFixture()
        let (model, _, factory, _) = makeHarness()
        factory.route = sharedRoutes(fixture.pages)
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.openProject(PK)
        await expectPublished("sessions", model.$sessions) { !($0[PK] ?? []).isEmpty }
        let session = model.sessions[PK]!.first!
        await model.view(session: session, projectKey: PK)
        await expectPublished("engine", model.$engines) { $0[SID] != nil }
        // Page to the earliest FIRST — the live fragment must coexist
        // with the fully assembled window, not just the initial page.
        await expectPublished("newest page landed", model.$historyCursors) {
            $0[SID] != nil
        }
        for _ in 0..<12 {
            guard model.historyHasMore[SID] == true,
                  model.historyCursors[SID] != nil else { break }
            let before = model.historyCursors[SID] ?? .max
            await model.loadOlderHistory(sessionId: SID)
            await expectPublished("cursor below \(before)", model.$historyCursors) {
                ($0[SID] ?? .max) < before
            }
        }
        #expect(model.historyCursors[SID] == 1)
        let windowKeysBefore = windowRows(model, SID).map(\.key)
        let conn = factory.connection(0)
        conn.emit(.sessionEvent(sessionEvent("turn/started", seq: 8,
            payload: "\"turnId\":\"run:1\",\"text\":\"问\",\"beforeMessageId\":150")))
        conn.emit(.sessionEvent(sessionEvent("message/delta", afterSeq: 8,
            payload: "\"messageId\":\"run:1:999:0\",\"kind\":\"answer\",\"delta\":\"没说完的话\"")))
        conn.emit(.sessionEvent(sessionEvent("turn/finished", seq: 9,
            payload: "\"turnId\":\"run:1\",\"outcome\":\"modelFailed\",\"error\":\"连接重置\"")))
        await expectPublished("turn finished", model.$engines) {
            $0[SID]?.activeTurnId == nil
        }
        // The fully paged window is untouched by the live fragment…
        #expect(windowRows(model, SID).map(\.key) == windowKeysBefore,
                "the full window survives the live fragment key-by-key")
        let rows = RowsReducer.displayRows(model.rows(for: SID))
        let unconfirmed = rows.filter {
            if case .unconfirmed = $0 { return true }
            return false
        }
        #expect(unconfirmed.count == 1, "the unconfirmed fragment renders as itself, once")
        let asAssistant = rows.filter {
            if case let .assistant(_, text, _) = $0 { return text == "没说完的话" }
            return false
        }
        #expect(asAssistant.isEmpty, "never rendered as a successful answer")
    }
}

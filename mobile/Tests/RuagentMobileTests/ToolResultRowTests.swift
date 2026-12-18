import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

/// Live tool-result rows (live-tool-result-1201), the iOS mirror of
/// desktop/tests/tool_result_rows_tests.ts: the finish event's own output
/// preview lands on the row the moment its call completes — independent
/// of the batch and of the turn's end — and the persisted history result
/// always wins once it exists.

// MARK: - shared wire helpers

private func snapshotFixture() -> Wire.Snapshot {
    let url = URL(fileURLWithPath: #filePath)
        .deletingLastPathComponent()
        .deletingLastPathComponent()
        .deletingLastPathComponent()
        .appendingPathComponent("fixtures/wire/session-attach-snapshot.json")
    return try! JSONDecoder().decode(Wire.Snapshot.self, from: Data(contentsOf: url))
}

private func ingest(_ engine: inout SyncEngine, seq: UInt64, kind: String,
                    _ payload: [String: JSONValue]) {
    let json: [String: JSONValue] = [
        "sessionId": .string("s"), "epoch": .string(engine.epoch),
        "kind": .string(kind), "seq": .number(Double(seq)),
        "payload": .object(payload),
    ]
    let event = try! JSONDecoder().decode(
        Wire.SessionEventNotification.self,
        from: Data((try! JSONValue.object(json).serialized()).utf8))
    #expect(engine.ingest(event) == .accepted)
}

private func propose(_ callId: String, _ tool: String, taskId: String? = nil) -> [String: JSONValue] {
    var payload: [String: JSONValue] = [
        "turnId": .string("t1"), "step": .number(1), "callId": .string(callId),
        "toolName": .string(tool),
        "argumentsPreview": .string("{\"path\":\"x\"}"),
        "argumentsTruncated": .bool(false),
    ]
    if let taskId { payload["taskId"] = .string(taskId) }
    return payload
}

private func finish(_ callId: String, _ tool: String, _ outcome: String,
                    preview: (text: String, truncated: Bool)? = nil,
                    taskId: String? = nil) -> [String: JSONValue] {
    var payload: [String: JSONValue] = [
        "turnId": .string("t1"), "callId": .string(callId),
        "toolName": .string(tool), "outcome": .string(outcome),
        "elapsedMs": .number(10), "outputChars": .number(42),
    ]
    if let preview {
        payload["outputPreview"] = .object([
            "text": .string(preview.text), "truncated": .bool(preview.truncated),
        ])
    }
    if let taskId { payload["taskId"] = .string(taskId) }
    return payload
}

private func tools(in rows: [RowsReducer.DisplayRow]) -> [RowsReducer.ToolView] {
    var found: [RowsReducer.ToolView] = []
    func walk(_ list: [RowsReducer.DisplayRow]) {
        for row in list {
            if case let .tool(_, tool) = row { found.append(tool) }
            if case let .toolGroup(_, _, inner) = row { walk(inner) }
            if case let .delegation(_, _, tool) = row { found.append(tool) }
        }
    }
    walk(rows)
    return found
}

private func liveToolRows(_ engine: SyncEngine) -> [RowsReducer.ToolView] {
    tools(in: RowsReducer.displayRows(engine.durable.map { AppModel.ChatRow.live($0) }))
}

@Suite("tool result rows")
struct ToolResultRowTests {

    @Test func finishedCallShowsItsOwnResultWhileBatchAndTurnStillRun() {
        var engine = SyncEngine(snapshot: snapshotFixture())
        let base = engine.seq
        ingest(&engine, seq: base + 1, kind: "tool/proposed", propose("c-a", "file_read"))
        ingest(&engine, seq: base + 2, kind: "tool/proposed", propose("c-b", "list_files"))
        // Only the FIRST of the batch finishes — no turn/finished anywhere.
        ingest(&engine, seq: base + 3, kind: "tool/finished",
               finish("c-a", "file_read", "succeeded", preview: ("first-output-body", false)))
        let rows = liveToolRows(engine)
        let a = rows.first { $0.callId == "c-a" }
        let b = rows.first { $0.callId == "c-b" }
        #expect(a?.running == false)
        #expect(a?.resultPreview == "first-output-body")
        #expect(a?.resultTruncated == false)
        #expect(a?.resultIsError == false)
        #expect(b?.running == true)
        #expect(b?.resultPreview == nil, "the still-running mate has no result")
    }

    @Test func errorFinishShowsTheErrorItself() {
        var engine = SyncEngine(snapshot: snapshotFixture())
        let base = engine.seq
        ingest(&engine, seq: base + 1, kind: "tool/proposed", propose("c-err", "file_read"))
        ingest(&engine, seq: base + 2, kind: "tool/finished",
               finish("c-err", "file_read", "executionFailed", preview: ("error: path is not a file", false)))
        let tool = liveToolRows(engine).first { $0.callId == "c-err" }
        #expect(tool?.resultPreview == "error: path is not a file")
        #expect(tool?.resultIsError == true)
    }

    @Test func truncatedLongOutputKeepsTheFlag() {
        var engine = SyncEngine(snapshot: snapshotFixture())
        let base = engine.seq
        // The wire fixture uses the production shape: 4000 chars plus
        // the trailing ellipsis the history view shows for the same output.
        let long = String(repeating: "x", count: 4000) + "…"
        ingest(&engine, seq: base + 1, kind: "tool/proposed", propose("c-long", "file_read"))
        ingest(&engine, seq: base + 2, kind: "tool/finished",
               finish("c-long", "file_read", "succeeded", preview: (long, true)))
        let tool = liveToolRows(engine).first { $0.callId == "c-long" }
        #expect(tool?.resultTruncated == true)
        #expect(tool?.resultPreview?.count == 4001)
        #expect(tool?.resultPreview?.hasSuffix("…") == true)
    }

    @Test func genuinelyEmptyOutputIsPresentAndEmptyNotAbsent() {
        var engine = SyncEngine(snapshot: snapshotFixture())
        let base = engine.seq
        ingest(&engine, seq: base + 1, kind: "tool/proposed", propose("c-empty", "file_read"))
        ingest(&engine, seq: base + 2, kind: "tool/finished",
               finish("c-empty", "file_read", "succeeded", preview: ("", false)))
        let tool = liveToolRows(engine).first { $0.callId == "c-empty" }
        #expect(tool?.resultPreview == "", "present-and-empty is a real empty output")
    }

    @Test func oldKernelEventWithoutPreviewFallsBack() {
        var engine = SyncEngine(snapshot: snapshotFixture())
        let base = engine.seq
        ingest(&engine, seq: base + 1, kind: "tool/proposed", propose("c-old", "file_read"))
        ingest(&engine, seq: base + 2, kind: "tool/finished",
               finish("c-old", "file_read", "succeeded"))
        let tool = liveToolRows(engine).first { $0.callId == "c-old" }
        #expect(tool?.running == false, "the outcome still lands")
        #expect(tool?.resultPreview == nil, "no preview: nothing fabricated")
    }

    @Test func successfulDelegationStaysACard() {
        var engine = SyncEngine(snapshot: snapshotFixture())
        let base = engine.seq
        ingest(&engine, seq: base + 1, kind: "tool/proposed", propose("c-del", "work_agent", taskId: "task-1"))
        ingest(&engine, seq: base + 2, kind: "tool/finished",
               finish("c-del", "work_agent", "succeeded",
                      preview: ("{\"worker\":{\"status\":\"completed\"}}", false), taskId: "task-1"))
        let display = RowsReducer.displayRows(engine.durable.map { AppModel.ChatRow.live($0) })
        let card = display.first {
            if case .delegation = $0 { return true }
            return false
        }
        #expect(card != nil, "the successful work_agent call renders as its card")
        if case let .delegation(_, _, tool) = card {
            #expect(tool.resultIsError == false)
            #expect(tool.resultPreview?.contains("\"completed\"") == true)
        }
    }

    @Test func failedDelegationRendersAsErrorToolRow() {
        var engine = SyncEngine(snapshot: snapshotFixture())
        let base = engine.seq
        ingest(&engine, seq: base + 1, kind: "tool/proposed", propose("c-dfail", "work_agent", taskId: "task-2"))
        ingest(&engine, seq: base + 2, kind: "tool/finished",
               finish("c-dfail", "work_agent", "executionFailed",
                      preview: ("error: profile missing", false), taskId: "task-2"))
        let display = RowsReducer.displayRows(engine.durable.map { AppModel.ChatRow.live($0) })
        #expect(!display.contains {
            if case .delegation = $0 { return true }
            return false
        }, "a failed delegation is never a card")
        let tool = liveToolRows(engine).first { $0.callId == "c-dfail" }
        #expect(tool?.resultIsError == true)
        #expect(tool?.resultPreview == "error: profile missing")
    }
}

/// History overlay cases: the finish event lands on a resultless history
/// row; a persisted result is terminal and never repainted.
@Suite("tool result history overlay")
struct ToolResultHistoryOverlayTests {

    private func historyRow(_ callId: String, result: JSONValue?) throws -> Wire.HistoryRow {
        var parts = "\"kind\":\"toolCall\",\"messageId\":5,\"callId\":\"\(callId)\",\"name\":\"file_read\",\"input\":{\"path\":\"x\"}"
        if let result {
            parts += ",\"result\":\(try result.serialized())"
        }
        return try JSONDecoder().decode(Wire.HistoryRow.self, from: Data("{\(parts)}".utf8))
    }

    private func display(_ engine: SyncEngine, history: [Wire.HistoryRow]) -> [RowsReducer.DisplayRow] {
        var rows: [AppModel.ChatRow] = history.map { .history($0, key: "h\($0.messageId ?? 0)") }
        rows.append(contentsOf: engine.durable.map { .live($0) })
        return RowsReducer.displayRows(rows)
    }

    @Test func resultlessHistoryRowGainsTheLivePreview() throws {
        var engine = SyncEngine(snapshot: snapshotFixture())
        let base = engine.seq
        ingest(&engine, seq: base + 1, kind: "tool/proposed", propose("c-h", "file_read"))
        let history = [try historyRow("c-h", result: nil)]
        ingest(&engine, seq: base + 2, kind: "tool/finished",
               finish("c-h", "file_read", "succeeded", preview: ("late-output", false)))
        let rows = tools(in: display(engine, history: history)).filter { $0.callId == "c-h" }
        #expect(rows.count == 1, "one row — the live finish merges into the history row")
        #expect(rows.first?.resultPreview == "late-output")
        #expect(rows.first?.running == false)
    }

    @Test func persistedResultAlwaysWinsOverLivePreview() throws {
        var engine = SyncEngine(snapshot: snapshotFixture())
        let base = engine.seq
        ingest(&engine, seq: base + 1, kind: "tool/proposed", propose("c-w", "file_read"))
        ingest(&engine, seq: base + 2, kind: "tool/finished",
               finish("c-w", "file_read", "succeeded", preview: ("live-error-shape", false)))
        let result: JSONValue = .object([
            "messageId": .number(6), "preview": .string("persisted-truth"),
            "truncated": .bool(false), "isError": .bool(false),
        ])
        let history = [try historyRow("c-w", result: result)]
        let rows = tools(in: display(engine, history: history)).filter { $0.callId == "c-w" }
        #expect(rows.count == 1)
        #expect(rows.first?.resultPreview == "persisted-truth", "the persisted result is terminal")
    }
}

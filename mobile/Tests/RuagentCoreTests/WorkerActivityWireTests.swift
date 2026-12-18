import Foundation
import Testing
@testable import RuagentCore
@testable import RuagentMobile

/// worker/activity wire verification (iphone-loading-remaining §4 /
/// design §2): the exact JSON shapes the Rust server
/// (`src/protocol/worker.rs`, `handlers/workers.rs`) writes
/// and reads — camelCase keys, end/derived/readThrough/complete always
/// present, position/sourceLen uint64, maxBytes omitted when absent —
/// plus the bounded-read deadline table and the INVALID_PARAMS error
/// vocabulary. Pure in-memory: no daemon, no socket, no pairing.

@Suite("worker/activity wire shapes")
struct WorkerActivityWireTests {

    /// Params encode: first request omits `before` entirely (never
    /// null); maxBytes/before present exactly when set.
    @Test func paramsEncodeOmitsAbsentBefore() throws {
        let first = Wire.WorkerActivityParams(
            sessionId: "s", taskId: "t", before: nil, maxBytes: nil)
        let data = try JSONEncoder().encode(first)
        let object = try JSONSerialization.jsonObject(with: data) as! [String: Any]
        #expect(object.count == 2, "first request: only sessionId/taskId")
        #expect(object["sessionId"] as? String == "s")
        #expect(object["taskId"] as? String == "t")
        #expect(object["before"] == nil, "first request omits before (not null)")
        #expect(object["maxBytes"] == nil)

        let paged = Wire.WorkerActivityParams(
            sessionId: "s", taskId: "t", before: 4096, maxBytes: 65_536)
        let pagedData = try JSONEncoder().encode(paged)
        let pagedObject = try JSONSerialization.jsonObject(with: pagedData) as! [String: Any]
        #expect(pagedObject.count == 4)
        #expect(pagedObject["before"] as? UInt64 == 4096)
        #expect(pagedObject["maxBytes"] as? Int == 65_536)
        #expect(pagedObject["session_id"] == nil, "camelCase, no snake_case keys")
    }

    /// Result decode: a byte-exact fixture of the server response —
    /// every wire-required field present, camelCase keys, positions as
    /// integers — decodes into the typed shape losslessly.
    @Test func resultDecodesServerFixtureExactly() throws {
        // Shape mirrors derive_worker_lines/WorkerActivityResult in
        // protocol/worker.rs serialized by serde.
        let json = """
        {
            "lines": [
                {"position": 0, "raw": "{\\"o\\":0,\\"u\\":0,\\"k\\":\\"tool\\",\\"i\\":0,\\"n\\":1,\\"d\\":\\"x\\"}\\n"},
                {"position": 64, "raw": "{\\"o\\":1,\\"u\\":0,\\"k\\":\\"text\\",\\"i\\":0,\\"n\\":1,\\"d\\":\\"y\\"}\\n"}
            ],
            "b": 0,
            "e": 128,
            "end": 256,
            "derived": "018f4c2e-aaaa-bbbb-cccc-ddddeeeeffff",
            "readThrough": 1767225600000,
            "complete": false,
            "sourceMissing": false,
            "neverStarted": false,
            "sourceLen": 300,
            "trailingPartial": true,
            "eventsTruncated": true,
            "sourceGap": "skippedLines"
        }
        """
        let result = try JSONDecoder().decode(
            Wire.WorkerActivityResult.self, from: json.data(using: .utf8)!)
        #expect(result.lines.count == 2)
        #expect(result.lines[0].position == 0)
        #expect(result.lines[1].position == 64)
        #expect(result.lines[0].raw.hasSuffix("\n"), "raw lines are newline-terminated")
        #expect(result.b == 0)
        #expect(result.e == 128)
        #expect(result.end == 256)
        #expect(result.derived == "018f4c2e-aaaa-bbbb-cccc-ddddeeeeffff")
        #expect(result.readThrough == 1_767_225_600_000)
        #expect(!result.complete)
        #expect(!result.sourceMissing)
        #expect(!result.neverStarted)
        #expect(result.sourceLen == 300)
        #expect(result.trailingPartial)
        #expect(result.eventsTruncated)
        #expect(result.sourceGap == .skippedLines)
    }

    /// sourceGap: the exact two variants, distinct, and any future
    /// server vocabulary lands on nil — never crashing, never
    /// mislabeled as the other gap kind.
    @Test func sourceGapVocabularyIsExactlyTheTwoKinds() throws {
        #expect(Wire.WorkerSourceGap(rawValue: "skippedLines") == .skippedLines)
        #expect(Wire.WorkerSourceGap(rawValue: "stoppedSaving") == .stoppedSaving)
        #expect(Wire.WorkerSourceGap(rawValue: "stoppedSaving") != .skippedLines)
        #expect(Wire.WorkerSourceGap(rawValue: "someFutureKind") == nil,
                "future server vocabulary decodes as absent, never mislabeled")
    }

    /// Optional absence: sourceLen/sourceGap absent decode as nil;
    /// null sourceLen also tolerated.
    @Test func optionalFieldsAbsenceAndNull() throws {
        let json = """
        {
            "lines": [], "b": 0, "e": 0, "end": 0,
            "derived": "gen", "readThrough": 7,
            "complete": true, "sourceMissing": false, "neverStarted": false,
            "trailingPartial": false, "eventsTruncated": false
        }
        """
        let result = try JSONDecoder().decode(
            Wire.WorkerActivityResult.self, from: json.data(using: .utf8)!)
        #expect(result.sourceLen == nil)
        #expect(result.sourceGap == nil)
        #expect(result.end == 0)
        #expect(result.readThrough == 7)

        let withNull = """
        {
            "lines": [], "b": 0, "e": 0, "end": 0,
            "derived": "gen", "readThrough": 7,
            "complete": true, "sourceMissing": false, "neverStarted": false,
            "trailingPartial": false, "eventsTruncated": false,
            "sourceLen": null, "sourceGap": null
        }
        """
        let nulled = try JSONDecoder().decode(
            Wire.WorkerActivityResult.self, from: withNull.data(using: .utf8)!)
        #expect(nulled.sourceLen == nil)
        #expect(nulled.sourceGap == nil)
    }

    /// worker/activity is a bounded read: it appears in the client
    /// deadline table alongside the other reads, and never trades
    /// places with the realtime push event vocabulary.
    @Test func workerActivityIsABoundedRead() {
        #expect(KernelClient.bounded("worker/activity"))
        #expect(KernelClient.bounded("worker/window"))
        #expect(!KernelClient.bounded("worker/activityDelta"),
                "the realtime push event is not the RPC method")
    }

    /// Unknown sourceGap vocabulary: a real JSONDecoder against a full
    /// fixture — future kinds land on nil, never crash the decode and
    /// never mislabel as the other known kind.
    @Test func unknownSourceGapDecodesAsAbsentNeverMislabeled() throws {
        func decode(gap: String) throws -> Wire.WorkerActivityResult {
            let json = """
            {
                "lines": [], "b": 0, "e": 0, "end": 0,
                "derived": "gen", "readThrough": 7,
                "complete": true, "sourceMissing": false, "neverStarted": false,
                "trailingPartial": false, "eventsTruncated": false,
                "sourceGap": "\(gap)"
            }
            """
            return try JSONDecoder().decode(
                Wire.WorkerActivityResult.self, from: json.data(using: .utf8)!)
        }
        let future = try decode(gap: "someFutureGapKind")
        #expect(future.sourceGap == nil,
                "unknown kind decodes as absent — never rejects the page")
        let knownSkipped = try decode(gap: "skippedLines")
        #expect(knownSkipped.sourceGap == .skippedLines)
        #expect(knownSkipped.sourceGap != .stoppedSaving,
                "known kinds never mislabel as the other")
        let knownStopped = try decode(gap: "stoppedSaving")
        #expect(knownStopped.sourceGap == .stoppedSaving)
    }

    /// Safe-integer rejection: positions and end fields beyond
    /// 2^53 - 1 are corrupt at decode time — the JSON number path can
    /// no longer represent them exactly.
    @Test func safeIntegerRejectionAtDecodeTime() throws {
        func json(end: Int64, position: Int64) -> String {
            """
            {
                "lines": [{"position": \(position), "raw": "{}\\n"}],
                "b": 0, "e": 0, "end": \(end),
                "derived": "gen", "readThrough": 7,
                "complete": true, "sourceMissing": false, "neverStarted": false,
                "trailingPartial": false, "eventsTruncated": false
            }
            """
        }
        let beyond = Int64(9_007_199_254_740_991) + 1
        #expect(throws: DecodingError.self) {
            try JSONDecoder().decode(Wire.WorkerActivityResult.self,
                                     from: json(end: beyond, position: 0).data(using: .utf8)!)
        }
        #expect(throws: DecodingError.self) {
            try JSONDecoder().decode(Wire.WorkerActivityResult.self,
                                     from: json(end: 10, position: beyond).data(using: .utf8)!)
        }
        // The ceiling itself decodes fine.
        let ceiling = Int64(9_007_199_254_740_991)
        let atCeiling = try JSONDecoder().decode(
            Wire.WorkerActivityResult.self,
            from: json(end: ceiling, position: 0).data(using: .utf8)!)
        #expect(atCeiling.end == UInt64(ceiling))
    }

    /// Wire → merger → projection roundtrip (复审测试加固): 夹具的
    /// 行是字节严密连续的真实派生行, 工具单元的 `d` 是合法完整
    /// `WorkerTool` JSON —— 解码后的结果必须原样通过合并机的严格
    /// 页校验与投影机的写序约束, 投影出与内容一致的条目。
    @Test func wireFixtureSurvivesTheRealMergerAndProjection() throws {
        // 与服务端写者逐字节同形的两行: (0,0) 工具单元 + (1,0) 文本。
        let toolContent = "{\"id\":\"t1\",\"title\":\"读取 x\",\"status\":\"completed\",\"readOnly\":true}"
        let encodedTool = (try? JSONValue.string(toolContent).serialized()) ?? "\"\""
        let raw1 = "{\"o\":0,\"u\":0,\"k\":\"tool\",\"i\":0,\"n\":1,\"d\":\(encodedTool)}\n"
        let encodedText = (try? JSONValue.string("正文一行").serialized()) ?? "\"\""
        let raw2 = "{\"o\":1,\"u\":0,\"k\":\"text\",\"i\":0,\"n\":1,\"d\":\(encodedText)}\n"
        let pos1 = UInt64(raw1.utf8.count)
        let end = pos1 + UInt64(raw2.utf8.count)
        let json = """
        {
            "lines": [
                {"position": 0, "raw": \(raw1.debugDescription)},
                {"position": \(pos1), "raw": \(raw2.debugDescription)}
            ],
            "b": 0,
            "e": \(end),
            "end": \(end),
            "derived": "gen-wire",
            "readThrough": 1767225600000,
            "complete": true,
            "sourceMissing": false,
            "neverStarted": false,
            "sourceLen": \(end),
            "trailingPartial": false,
            "eventsTruncated": false
        }
        """
        let result = try JSONDecoder().decode(
            Wire.WorkerActivityResult.self, from: json.data(using: .utf8)!)
        // 真实合并机: 严格页校验 + 单页内容校验 + 落地。
        var merger = WorkerActivityMerger()
        let outcome = try merger.merge(
            result, requestSeq: 1, direction: .tail, beforeSent: nil)
        #expect(outcome == .merged(generationReplaced: true))
        #expect(merger.tilesContinuously(), "wire 夹具字节严密铺满")
        // 真实投影机: 写序约束通过, 工具按 WorkerTool 解码。
        let entries = try WorkerLookbackProjection.project(lines: merger.mergedLines())
        #expect(entries.count == 2)
        if case let .tool(tool) = entries[0].content {
            #expect(tool.id == "t1")
            #expect(tool.title == "读取 x")
            #expect(tool.status == .completed)
        } else {
            Issue.record("expected the wire tool to project as a tool entry")
        }
        if case let .text(text) = entries[1].content {
            #expect(text == "正文一行")
        } else {
            Issue.record("expected the wire text entry")
        }
    }

    /// 可消费样本: 一个 cancelled 的 WorkerTool 单元是合法线缆 JSON,
    /// 经投影机原样产出 cancelled 终态工具条目 (§4.7 的样本要求 —
    /// 工具状态, 绝不塞进任务状态)。
    @Test func cancelledToolSampleIsConsumableThroughTheProjection() throws {
        let toolContent = "{\"id\":\"cx\",\"title\":\"编译\",\"status\":\"cancelled\",\"readOnly\":false}"
        let encoded = (try? JSONValue.string(toolContent).serialized()) ?? "\"\""
        let raw = "{\"o\":0,\"u\":0,\"k\":\"tool\",\"i\":0,\"n\":1,\"d\":\(encoded)}"
        let entries = try WorkerLookbackProjection.project(lines: [
            (position: 0, raw: raw)
        ])
        #expect(entries.count == 1)
        if case let .tool(tool) = entries[0].content {
            #expect(tool.status == .cancelled)
            #expect(tool.status.isTerminal, "cancelled is terminal in the projection")
        } else {
            Issue.record("the cancelled sample must project as a tool entry")
        }
    }

    /// RpcErrorData 的 min/max 透传 (复审 P2-8): INVALID_PARAMS 的
    /// 取值边界在整包 JSON 解码中原样存活, 缺失时为零值。
    @Test func rpcErrorDataCarriesMinMax() throws {
        let json = """
        {"code": "INVALID_PARAMS", "min": 16384, "max": 65536}
        """
        let data = try JSONDecoder().decode(
            Wire.RpcErrorData.self, from: json.data(using: .utf8)!)
        #expect(data.code == Wire.ErrorCode.invalidParams)
        #expect(data.min == 16_384)
        #expect(data.max == 65_536)
        // 缺失为零值 —— 不拒绝。
        let bare = try JSONDecoder().decode(
            Wire.RpcErrorData.self,
            from: "{\"code\": \"INVALID_PARAMS\"}".data(using: .utf8)!)
        #expect(bare.min == nil)
        #expect(bare.max == nil)
    }

    /// INVALID_PARAMS vocabulary: the server uses INVALID_PARAMS for
    /// maxBytes outside [16384, 65536]; the client constant matches the
    /// wire string exactly and carries the Chinese error copy.
    @Test func invalidParamsVocabularyAndCopy() {
        #expect(Wire.ErrorCode.invalidParams.rawValue == "INVALID_PARAMS")
        let copy = describeRpcError(
            code: Wire.ErrorCode.invalidParams.rawValue, message: "maxBytes outside [16384, 65536]")
        #expect(copy.contains("INVALID_PARAMS"), "stable code passes through verbatim")
        #expect(copy.contains("参数无效"), "localized explanation for INVALID_PARAMS")
        #expect(copy.contains("maxBytes outside"),
                "server message appended verbatim — never re-translated")
    }
    @Test func toolStatusVocabularyIncludesTerminalCancelled() throws {
        // v8: cancelled is a legal terminal tool status (antigravity
        // emits it); unknown values fail decoding, never a default.
        let cancelled = try JSONDecoder().decode(
            Wire.ToolStatus.self, from: Data(#""cancelled""#.utf8))
        #expect(cancelled == .cancelled)
        #expect(cancelled.isTerminal)
        for terminal in ["completed", "failed", "cancelled"] {
            let status = try JSONDecoder().decode(
                Wire.ToolStatus.self, from: Data("\"\(terminal)\"".utf8))
            #expect(status.isTerminal)
        }
        for open in ["pending", "in_progress"] {
            let status = try JSONDecoder().decode(
                Wire.ToolStatus.self, from: Data("\"\(open)\"".utf8))
            #expect(!status.isTerminal)
        }
        #expect(throws: (any Error).self) {
            try JSONDecoder().decode(
                Wire.ToolStatus.self, from: Data(#""bogus""#.utf8))
        }
    }

}

@Suite("cancelled tool live ordering")
struct CancelledToolLiveTests {

    private func snapshot(seq: UInt64 = 0) throws -> Wire.Snapshot {
        try JSONDecoder().decode(Wire.Snapshot.self, from: Data(("""
            {"session":{"id":"s1","title":"t","status":"active","projectKey":"p"},
             "status":{"state":"running"},
             "model":{"providerId":"local","modelId":"m"},
             "workers":[],"workingState":{"revision":0,"todos":[]},
             "epoch":"e1","seq":\(seq)}
            """).utf8))
    }

    private func event(afterSeq: UInt64, kind: String, payload: String) throws -> Wire.SessionEventNotification {
        try JSONDecoder().decode(
            Wire.SessionEventNotification.self,
            from: Data(("""
                {"sessionId":"s1","epoch":"e1","afterSeq":\(afterSeq),"kind":"\(kind)","payload":{\(payload)}}
                """).utf8))
    }

    /// Live acceptance: a cancelled tool status closes the call — it
    /// never reads as in-progress afterwards, and terminal rows are
    /// not resurrected by the activity (the plan's live cancelled
    /// acceptance, §4.7).
    @Test func cancelledToolClosesWithoutResurrection() throws {
        var engine = try SyncEngine(snapshot: snapshot())
        // Build the row through the durable path (queued), then feed
        // ephemeral tool traffic exactly as the wire carries it.
        _ = engine.ingest(try JSONDecoder().decode(
            Wire.SessionEventNotification.self,
            from: Data(#"""
                {"sessionId":"s1","epoch":"e1","seq":1,"kind":"worker/queued","payload":{"taskId":"t1","delegationPrompt":"d"}}
                """#.utf8)))
        _ = engine.ingest(try event(afterSeq: 1, kind: "worker/tool", payload: #"""
            "taskId":"t1","tool":{"id":"c1","title":"build","status":"in_progress","readOnly":false}
            """#))
        #expect(engine.workers["t1"]?.entries.count == 1)
        if case let .tool(tool)? = engine.workers["t1"]?.entries.last {
            #expect(tool.status == .inProgress)
        } else { Issue.record("the open tool call is recorded") }
        // The cancelled update replaces the call IN PLACE with its
        // terminal status — no new entry, no open call left.
        _ = engine.ingest(try event(afterSeq: 1, kind: "worker/tool", payload: #"""
            "taskId":"t1","tool":{"id":"c1","title":"build","status":"cancelled","readOnly":false}
            """#))
        #expect(engine.workers["t1"]?.entries.count == 1, "the update never appends")
        if case let .tool(tool)? = engine.workers["t1"]?.entries.last {
            #expect(tool.status == .cancelled, "cancelled lands as terminal")
        } else { Issue.record("the cancelled call is the same entry") }
        // Terminal rows stay terminal: the cancelled activity never
        // resurrects a finished worker.
        _ = engine.ingest(try JSONDecoder().decode(
            Wire.SessionEventNotification.self,
            from: Data(#"""
                {"sessionId":"s1","epoch":"e1","seq":2,"kind":"worker/finished","payload":{"taskId":"t1","result":{"taskId":"t1","status":"completed","summary":"done","sessionId":"w","changedFiles":[],"tests":[],"remainingIssues":[],"usage":{"inputTokens":0,"outputTokens":0,"cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"totalTokens":0}}}}
                """#.utf8)))
        _ = engine.ingest(try event(afterSeq: 2, kind: "worker/tool", payload: #"""
            "taskId":"t1","tool":{"id":"c2","title":"late","status":"cancelled","readOnly":false}
            """#))
        #expect(engine.workers["t1"]?.phase.isTerminal == true,
                "late cancelled traffic never resurrects a terminal row")
    }
}

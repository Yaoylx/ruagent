import Foundation
import Testing
@testable import RuagentCore

/// Fixtures in `mobile/fixtures/wire` (committed) are produced by
/// `cargo test --test daemon remote_fixture_dump` — real daemon replies
/// (remote projection), never hand-shaped Swift JSON. Override the
/// directory with `RUAGENT_WIRE_FIXTURES`.
private func fixtureDir() -> URL {
    if let env = ProcessInfo.processInfo.environment["RUAGENT_WIRE_FIXTURES"] {
        return URL(fileURLWithPath: env)
    }
    // Tests/.. → mobile/fixtures/wire
    return URL(fileURLWithPath: #filePath)
        .deletingLastPathComponent()
        .deletingLastPathComponent()
        .deletingLastPathComponent()
        .appendingPathComponent("fixtures/wire")
}

private func fixture<T: Decodable>(_ type: T.Type, _ name: String) throws -> T {
    try JSONDecoder().decode(
        T.self, from: Data(contentsOf: fixtureDir().appendingPathComponent(name)))
}

private func decode<T: Decodable>(_ type: T.Type, _ json: String) throws -> T {
    try JSONDecoder().decode(T.self, from: Data(json.utf8))
}

@Suite("real wire fixtures (remote projection)")
struct FixtureTests {

    @Test func initializeResult() throws {
        let result = try fixture(Wire.InitializeResult.self, "initialize-result.json")
        #expect(result.protocolVersion == 8)
        #expect(result.auth.deviceId != nil)
        #expect(result.auth.deviceToken?.count ?? 0 >= 32)
        #expect(result.pid == nil)
        #expect(result.auth.scope == .remote(grantedProjectKeys: []))
    }

    @Test func projectList() throws {
        let projects = try fixture([Wire.ProjectSummary].self, "project-list.json")
        #expect(!projects.isEmpty)
        // Remote projection: no absolute root.
        #expect(projects[0].root == nil)
    }

    @Test func sessionCreateAndAttach() throws {
        let created = try fixture(Wire.SessionCreateResult.self, "session-create.json")
        #expect(created.snapshot.activeTurn?.turnId == created.turnId)
        let snapshot = try fixture(Wire.Snapshot.self, "session-attach-snapshot.json")
        #expect(snapshot.status == .running)
        #expect(snapshot.activeTurn != nil)
        #expect(!snapshot.epoch.isEmpty && snapshot.seq > 0)
    }

    @Test func sessionListOwnerProjection() throws {
        let sessions = try fixture([Wire.SessionSummary].self, "session-list.json")
        #expect(sessions[0].owner == .thisServer)
    }

    @Test func historyPage() throws {
        let page = try fixture(Wire.SessionHistoryResult.self, "session-history.json")
        #expect(page.firstMessageId == 1)
        // The fixture MUST carry the first user record — a page without
        // it is a producer bug, not a decoder failure: bail loudly here
        // instead of crashing on the index or passing vacuously.
        let first = try #require(page.rows.first, "fixture page must carry the first user record")
        if case let .user(id, text) = first {
            #expect(id == 1 && text == "fixture first prompt")
        } else {
            Issue.record("first row must be .user")
        }
    }

    @Test func isolatedSessionProjection() throws {
        // session-worktree-fork: remote isolation projection. The branch
        // decodes; the checkout path is never on the wire.
        let sessions = try fixture([Wire.SessionSummary].self, "session-list-isolated.json")
        guard let isolated = sessions.first(where: { $0.isolation != nil }) else {
            Issue.record("isolated fixture must contain an isolated session")
            return
        }
        #expect(isolated.isolation?.branch.hasPrefix("refs/heads/ruagent/") == true)
        let snapshot = try fixture(Wire.Snapshot.self, "session-attach-isolated.json")
        #expect(snapshot.session.checkout?.branch.hasPrefix("refs/heads/ruagent/") == true)
        // Desensitization: no absolute path anywhere in the raw bytes.
        for name in ["session-list-isolated.json", "session-attach-isolated.json"] {
            let raw = try String(contentsOf: fixtureDir().appendingPathComponent(name), encoding: .utf8)
            #expect(!raw.contains("/w/"), "\(name) must not leak the managed checkout path")
            #expect(!raw.contains(#""path""#) || raw.contains(#""path":null"#), "\(name) must not carry a checkout path")
        }
    }

    @Test func kernelStatus() throws {
        let status = try fixture([Wire.KernelSessionStatus].self, "kernel-status.json")
        #expect(status[0].turnRunning)
    }

    @Test func futureUnknownErrorCodePreservesRawWireValues() throws {
        // A daemon newer than this client answers with a code the client
        // never heard of. Decoding must NOT fail into invalidResponse: the
        // raw code and the server's original message (untranslated,
        // formatting intact) both survive end-to-end.
        let wire = #"{"code":-32000,"message":"server 原文\nwith format","data":{"code":"FUTURE_THING","sessionId":"s1"}}"#
        let body = try JSONDecoder().decode(Wire.RpcErrorBody.self, from: Data(wire.utf8))
        #expect(body.data?.code.rawValue == "FUTURE_THING")
        #expect(body.message == "server 原文\nwith format")
        let err = KernelError.rpc(code: body.code, message: body.message, data: body.data)
        #expect(err.dataCode == "FUTURE_THING")
        // display path: raw code shown, original message verbatim, no localized guess
        let shown = describeRpcError(code: err.dataCode, message: body.message)
        #expect(shown == "FUTURE_THING：server 原文\nwith format")
        // known codes still decode into the same static values as before
        let known = #"{"code":-32000,"message":"m","data":{"code":"TURN_MISMATCH"}}"#
        let kb = try JSONDecoder().decode(Wire.RpcErrorBody.self, from: Data(known.utf8))
        #expect(kb.data?.code == .turnMismatch)
        let knownRaw: String? = kb.data?.code.rawValue
        #expect(describeRpcError(code: knownRaw, message: "m").contains("TURN_MISMATCH"))
        #expect(describeRpcError(code: knownRaw, message: "m").contains("（m）"))
    }

    @Test func turnStopMismatchError() throws {
        let frame = try fixture(JSONValue.self, "turn-stop-result.json")
        let body = try frame["error"]?.decode(Wire.RpcErrorBody.self)
        #expect(body?.data?.code == .turnMismatch)
        // Wire value is SCREAMING_SNAKE (`code` is non-optional ErrorCode):
        #expect(body?.data?.code.rawValue == "TURN_MISMATCH")
    }
}

@Suite("tagged wire unions")
struct UnionTests {
    @Test func hostStatus() throws {
        #expect(try decode(Wire.HostStatus.self, #"{"state":"running"}"#) == .running)
        #expect(try decode(Wire.HostStatus.self, #"{"state":"failed","message":"boom"}"#)
                == .failed(message: "boom"))
    }

    @Test func sessionOwner() throws {
        #expect(try decode(Wire.SessionOwner.self, #"{"kind":"heldByOther"}"#) == .heldByOther)
        #expect(try decode(Wire.SessionOwner.self, #"{"kind":"stale"}"#) == .stale(pid: nil))
    }

    @Test func workerAnswerEncoding() throws {
        let value = try JSONValue(encoding: Wire.WorkerAnswer.selected(optionId: "allow_once"))
        #expect(value["kind"]?.string == "selected")
        #expect(value["optionId"]?.string == "allow_once")
    }

    @Test func historyRowKinds() throws {
        let cp = try decode(Wire.HistoryRow.self, """
            {"kind":"compressionPoint","blockId":"b1","topic":"t",
             "summary":"s","coveredMessages":5}
            """)
        if case let .compressionPoint(blockId, _, _, covered) = cp {
            #expect(blockId == "b1" && covered == 5)
        } else { Issue.record("expected compressionPoint") }
    }
}

@Suite("sync engine")
struct SyncEngineTests {
    private func snapshot(seq: UInt64 = 0) throws -> Wire.Snapshot {
        try decode(Wire.Snapshot.self, """
            {"session":{"id":"s1","title":"t","status":"active","projectKey":"p"},
             "status":{"state":"running"},
             "model":{"providerId":"local","modelId":"m"},
             "workers":[],"workingState":{"revision":0,"todos":[]},
             "epoch":"e1","seq":\(seq)}
            """)
    }

    private func event(seq: UInt64? = nil, afterSeq: UInt64? = nil,
                       epoch: String = "e1", kind: String,
                       payload: String? = nil) throws -> Wire.SessionEventNotification {
        var parts = "\"sessionId\":\"s1\",\"epoch\":\"\(epoch)\",\"kind\":\"\(kind)\""
        if let seq { parts += ",\"seq\":\(seq)" }
        if let afterSeq { parts += ",\"afterSeq\":\(afterSeq)" }
        if let payload { parts += ",\"payload\":{\(payload)}" }
        return try decode(Wire.SessionEventNotification.self, "{\(parts)}")
    }

    @Test func duplicateSeqIsDropped() throws {
        var engine = try SyncEngine(snapshot: snapshot(seq: 5))
        // A released hold overlapping the snapshot is a duplicate, not a gap.
        // M2 D3: duplicates are IGNORED — distinct from accepted, so no
        // side effect may follow them.
        #expect(engine.ingest(try event(seq: 5, kind: "turn/started")) == .ignored)
    }

    @Test func staleEphemeralIsIgnored() throws {
        var engine = try SyncEngine(snapshot: snapshot(seq: 3))
        // An ephemeral event anchored before the snapshot's seq was
        // already folded into it (M2 D3): ignored, and it renders nothing.
        #expect(engine.ingest(try event(afterSeq: 2, kind: "message/delta",
            payload: "\"messageId\":\"m\",\"delta\":\"old\"")) == .ignored)
        #expect(engine.liveStream == "")
        // …while a fresh one is accepted.
        #expect(engine.ingest(try event(afterSeq: 3, kind: "message/delta",
            payload: "\"messageId\":\"m\",\"delta\":\"new\"")) == .accepted)
        #expect(engine.liveStream == "new")
    }

    @Test func gapAndEpochResync() throws {
        var engine = try SyncEngine(snapshot: snapshot())
        _ = engine.ingest(try event(seq: 1, kind: "turn/started"))
        #expect(engine.ingest(try event(seq: 3, kind: "turn/finished")) == .needsResync)
        var other = try SyncEngine(snapshot: snapshot())
        #expect(other.ingest(try event(seq: 1, epoch: "e2", kind: "turn/started")) == .needsResync)
        // Ephemeral epoch mismatch resyncs too.
        var eph = try SyncEngine(snapshot: snapshot())
        #expect(eph.ingest(try event(afterSeq: 0, epoch: "e2", kind: "message/delta")) == .needsResync)
    }

    @Test func afterSeqAnchoring() throws {
        var engine = try SyncEngine(snapshot: snapshot(seq: 3))
        _ = engine.ingest(try event(afterSeq: 2, kind: "message/delta",
            payload: "\"messageId\":\"m\",\"delta\":\"old\""))
        #expect(engine.liveStream == "")
        _ = engine.ingest(try event(afterSeq: 3, kind: "message/delta",
            payload: "\"messageId\":\"m\",\"delta\":\"new\""))
        #expect(engine.liveStream == "new")
    }

    @Test func streamOrderedByMessageIdNotLength() throws {
        var engine = try SyncEngine(snapshot: snapshot())
        _ = engine.ingest(try event(seq: 1, kind: "turn/started"))
        _ = engine.ingest(try event(afterSeq: 1, kind: "message/delta",
            payload: "\"messageId\":\"m1\",\"delta\":\"aa\""))
        _ = engine.ingest(try event(afterSeq: 1, kind: "message/delta",
            payload: "\"messageId\":\"m2\",\"delta\":\"b\""))
        _ = engine.ingest(try event(afterSeq: 1, kind: "message/delta",
            payload: "\"messageId\":\"m1\",\"delta\":\"a\""))
        #expect(engine.liveStream == "aaab")
    }

    @Test func questionLifecycle() throws {
        var engine = try SyncEngine(snapshot: snapshot())
        // The shared table answers questions only for a live row:
        // seed it exactly the way the host queues the worker first.
        _ = engine.ingest(try event(seq: 1, kind: "worker/queued",
            payload: """
                "taskId":"t1","delegationPrompt":"do it"
                """))
        _ = engine.ingest(try event(seq: 2, kind: "worker/controlReady",
            payload: """
                "address":{"taskId":"t1","generation":"g1"}
                """))
        _ = engine.ingest(try event(seq: 3, kind: "worker/inputRequested",
            payload: """
                "address":{"taskId":"t1","generation":"g1"},
                "question":{"requestId":"q1","method":"session/request_permission","title":"allow?"}
                """))
        let key = Wire.QuestionKey(
            address: .init(taskId: "t1", generation: "g1"), requestId: "q1")
        #expect(engine.questionAddresses[key]?.generation == "g1")
        _ = engine.ingest(try event(seq: 4, kind: "worker/inputResolved",
            payload: """
                "requestId":"q1","address":{"taskId":"t1","generation":"g1"}
                """))
        #expect(engine.pendingQuestions.isEmpty)
    }

    @Test func workerActivityMerges() throws {
        var engine = try SyncEngine(snapshot: snapshot())
        // Ephemeral traffic merges into the LIVE row only: the shared
        // table never invents a row out of noise, so the row is seeded
        // the durable way first — `worker/queued` is durable, so it
        // carries a real contiguous seq.
        _ = engine.ingest(try event(seq: 1, kind: "worker/queued",
            payload: "\"taskId\":\"t\",\"delegationPrompt\":\"do it\""))
        _ = engine.ingest(try event(afterSeq: 1, kind: "worker/activityDelta",
            payload: "\"taskId\":\"t\",\"text\":\"a\""))
        _ = engine.ingest(try event(afterSeq: 1, kind: "worker/activityDelta",
            payload: "\"taskId\":\"t\",\"text\":\"b\""))
        #expect(engine.workers["t"]?.entries == [.text(text: "ab")])
        // Noise for a row that never existed lands NOWHERE — no phantom.
        _ = engine.ingest(try event(afterSeq: 1, kind: "worker/activityDelta",
            payload: "\"taskId\":\"ghost\",\"text\":\"x\""))
        #expect(engine.workers["ghost"] == nil,
                "ephemeral traffic never fabricates a worker row")
    }
}

@Suite("pairing & drafts")
struct PairingDraftTests {
    @Test func pairingStrings() {
        #expect(PairingString("inv123:sec456")?.inviteId == "inv123")
        #expect(PairingString("ruagent://pair?host=h&code=i:s")?.host == "h")
        #expect(PairingString("nocolon") == nil)
        #expect(PairingString.wsURL(host: "m.ts.net")?.absoluteString
                == "wss://m.ts.net/ruagent")
        #expect(PairingString.wsURL(host: "bad host") == nil)
    }

    @Test func pendingSurvivesEditsAndRelaunch() {
        let store = DraftStore(suite: "ruagent.test.\(UUID().uuidString)")
        let key = DraftKey(serverHost: "h1", deviceId: "d1",
                           projectKey: "p1", sessionId: "s1")
        let op = store.markPending(key, PendingOp(kind: .turnStart, text: "hello"))
        store.updateText(key, text: "hello + more")
        let draft = store.load(key)
        // Distinct ops coexist — a stop on an unconfirmed turn keeps both.
        _ = store.markPending(key, PendingOp(kind: .turnStop, targetId: "t9"))
        let after = store.load(key)
        #expect(after?.pending.count == 2)
        #expect(after?.pending[0].text == "hello")
        #expect(after?.pending[1].targetId == "t9")
        #expect(after?.text == "hello + more")
        store.clearPending(key, opId: op.id)
        #expect(store.load(key)?.pending.count == 1)
        #expect(store.load(key)?.text == "hello + more")
        // A different device sees nothing (isolation).
        let other = DraftKey(serverHost: "h1", deviceId: "d2",
                             projectKey: "p1", sessionId: "s1")
        #expect(store.load(other) == nil)
        store.clearScope(serverHost: "h1", deviceId: "d1")
        #expect(store.load(key) == nil)
    }
}

@Suite("context summary wire")
struct ContextSummaryTests {

    @Test func currentReportDecodesLimitsAndLastSent() throws {
        let report = try decode(Wire.ContextSummary.self, """
            {"occupancy":0.42,"zone":"normal","cacheReadRatio":0.6,
             "predictionStatus":"ready","calibrationStatus":"fixed",
             "limits":{"contextWindow":262144,"maxInputTokens":128000,"maxOutputTokens":128000},
             "lastSent":{"model":"local/first","actualInput":10094,
               "cachedRead":9996,"cachedCreated":64,"sameConfig":true},
             "contextMap":null}
            """)
        #expect(report.limits?.contextWindow == 262144)
        #expect(report.limits?.maxInputTokens == 128000)
        #expect(report.limits?.maxOutputTokens == 128000)
        // Capacity decomposition: min(window - output, input).
        if let limits = report.limits {
            #expect(min(limits.contextWindow - limits.maxOutputTokens, limits.maxInputTokens) == 128000)
        } else { Issue.record("limits must decode") }
        let sent = report.lastSent
        #expect(sent?.model == "local/first")
        #expect(sent?.actualInput == 10094)
        // Cache read and cache creation are distinct usage fields.
        #expect(sent?.cachedRead == 9996)
        #expect(sent?.cachedCreated == 64)
        #expect(sent?.sameConfig == true)
    }

    @Test func reportBeforeLimitsAndLastSentStillDecodes() throws {
        // Older kernels send neither key; both are optional.
        let report = try decode(Wire.ContextSummary.self, """
            {"cacheReadRatio":null,"calibrationStatus":"fixed",
             "contextMap":null,"occupancy":null,"predictionStatus":"dirty","zone":null}
            """)
        #expect(report.limits == nil)
        #expect(report.lastSent == nil)
        #expect(report.predictionStatus == "dirty")
    }

    @Test func blockCountsDecodeAsRealValuesOrMissing() throws {
        let report = try decode(Wire.ContextSummary.self, """
            {"predictionStatus":"ready","blockCounts":{"active":2,"inactive":1},
             "contextMap":null}
            """)
        #expect(report.blockCounts?.active == 2)
        #expect(report.blockCounts?.inactive == 1)
        // A real zero is a value, distinct from a missing key.
        let zeros = try decode(Wire.ContextSummary.self, """
            {"predictionStatus":"ready","blockCounts":{"active":0,"inactive":0},
             "contextMap":null}
            """)
        #expect(zeros.blockCounts?.active == 0)
        #expect(zeros.blockCounts?.inactive == 0)
        let missing = try decode(Wire.ContextSummary.self, """
            {"predictionStatus":"ready","contextMap":null}
            """)
        #expect(missing.blockCounts == nil)
    }

    @Test func unreportedCacheFieldsDecodeAsMissingNotZero() throws {
        let report = try decode(Wire.ContextSummary.self, """
            {"predictionStatus":"ready",
             "lastSent":{"model":"m","actualInput":500,"sameConfig":false},
             "contextMap":null}
            """)
        let sent = report.lastSent
        #expect(sent?.sameConfig == false)
        // And an absent key decodes as unknown, distinct from a mismatch.
        let older = try decode(Wire.ContextSummary.self, """
            {"predictionStatus":"ready",
             "lastSent":{"model":"m","actualInput":500},
             "contextMap":null}
            """)
        #expect(older.lastSent?.sameConfig == nil)
        #expect(sent?.cachedRead == nil)
        #expect(sent?.cachedCreated == nil)
    }

}


@Suite("context summary real projection")
struct ContextSummaryRealProjectionTests {

    /// The fixture is a verbatim dump of the daemon's production
    /// `context/summary` RPC answer (tests/daemon.rs
    /// remote_fixture_dump): decoding it through the typed shape is
    /// the exact contract — every key lands, nulls are real answers,
    /// never dropped data.
    @Test func realSummaryProjectionDecodesEveryKey() throws {
        let url = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .appendingPathComponent("fixtures/wire/context-report.json")
        let data = try Data(contentsOf: url)
        // The fixture itself proves the wire key: camelCase, never
        // the snake_case of the local document.
        let raw = try #require(
            try JSONSerialization.jsonObject(with: data) as? [String: Any])
        #expect(raw.keys.contains("contextMap"), "the wire key is contextMap")
        #expect(!raw.keys.contains("context_map"), "snake_case never crosses the wire")
        let summary = try JSONDecoder().decode(Wire.ContextSummary.self, from: data)
        #expect(summary.predictionStatus == "dirty")
        #expect(summary.calibrationStatus == "fixed")
        #expect(summary.blockCounts?.active == 0)
        #expect(summary.blockCounts?.inactive == 0)
        #expect(summary.limits?.contextWindow == 110000)
        // Explicit nulls decode as nil VALUES of present keys — never
        // as missing data, never as dropped keys.
        #expect(raw.keys.contains("occupancy"))
        #expect(summary.occupancy == nil)
        // A summary carrying a real map decodes it fully — the type
        // error that silently dropped non-null maps cannot regress.
        let withMap = try JSONDecoder().decode(Wire.ContextSummary.self, from: Data(#"""
            {"predictionStatus":"ready","blockCounts":{"active":0,"inactive":0},
             "contextMap":{"capacity":100000,"estimate":42000,"localEstimate":41000,
               "calibration":null,"safetyMargin":1000,"toolReserve":0,"occupancy":0.42,
               "zone":"normal","stale":false,"compressAt":80000,"headroomRequests":null,
               "classes":[],"series":[1,2,3]}}
            """#.utf8))
        #expect(withMap.contextMap != nil, "a non-null contextMap decodes, never drops")
        #expect(withMap.contextMap?.capacity == 100000)
        #expect(withMap.contextMap?.estimate == 42000)
        #expect(withMap.contextMap?.series == [1, 2, 3])
    }
}

@Suite("sync engine retry discard (T10 iOS)")
struct SyncEngineRetryTests {
    private func snapshot(seq: UInt64 = 0) throws -> Wire.Snapshot {
        try JSONDecoder().decode(Wire.Snapshot.self, from: Data(("""
            {"session":{"id":"s1","title":"t","status":"active","projectKey":"p"},
             "status":{"state":"running"},
             "model":{"providerId":"local","modelId":"m"},
             "workers":[],"workingState":{"revision":0,"todos":[]},
             "epoch":"e1","seq":\(seq)}
            """).utf8))
    }

    private func event(seq: UInt64? = nil, afterSeq: UInt64? = nil,
                       kind: String, payload: String? = nil) throws -> Wire.SessionEventNotification {
        var parts = "\"sessionId\":\"s1\",\"epoch\":\"e1\",\"kind\":\"\(kind)\""
        if let seq { parts += ",\"seq\":\(seq)" }
        if let afterSeq { parts += ",\"afterSeq\":\(afterSeq)" }
        if let payload { parts += ",\"payload\":{\(payload)}" }
        return try JSONDecoder().decode(
            Wire.SessionEventNotification.self, from: Data("{\(parts)}".utf8))
    }

    @Test func retryingDropsUncommittedRowsKeepsCompleted() throws {
        var engine = try SyncEngine(snapshot: snapshot())
        _ = engine.ingest(try event(seq: 1, kind: "turn/started",
            payload: "\"turnId\":\"t1\",\"text\":\"hi\",\"startedAtMs\":0"))
        // A completed row of the previous step (streaming: false).
        _ = engine.ingest(try event(seq: 2, kind: "message/completed",
            payload: "\"messageId\":\"run:1:1:0\",\"kind\":\"answer\",\"text\":\"committed\",\"sourceMessageId\":3"))
        // Two uncommitted rows of the current attempt.
        _ = engine.ingest(try event(afterSeq: 2, kind: "message/delta",
            payload: "\"messageId\":\"run:1:1:1\",\"kind\":\"answer\",\"delta\":\"half\""))
        _ = engine.ingest(try event(afterSeq: 2, kind: "message/delta",
            payload: "\"messageId\":\"run:1:1:2\",\"kind\":\"answer\",\"delta\":\"frag\""))
        #expect(engine.stream.count == 2)
        _ = engine.ingest(try event(afterSeq: 2, kind: "model/status",
            payload: "\"status\":{\"state\":\"retrying\",\"attempt\":2,\"maxAttempts\":8,\"delayMs\":5000,\"deadlineMs\":5000,\"reason\":\"transport\",\"discardIds\":[\"run:1:1:1\",\"run:1:1:2\"]}"))
        #expect(engine.stream.isEmpty, "uncommitted rows leave the stream")
        #expect(engine.streamOrder.isEmpty)
        let texts = engine.durable.compactMap { item -> String? in
            if case let .text(_, _, kind, text, streaming, _, _) = item {
                return "\(kind):\(text):\(streaming)"
            }
            return nil
        }
        #expect(texts.contains("answer:committed:false"), "the completed row survives: \(texts)")
        #expect(!texts.contains { $0.contains("half") || $0.contains("frag") },
                "discarded rows are gone: \(texts)")
        #expect(engine.modelStatus?["state"]?.string == "retrying")
    }

    @Test func snapshotRetryHydratesStatus() throws {
        let snap = try JSONDecoder().decode(Wire.Snapshot.self, from: Data("""
            {"session":{"id":"s1","title":"t","status":"active","projectKey":"p"},
             "status":{"state":"running"},
             "model":{"providerId":"local","modelId":"m"},
             "workers":[],"workingState":{"revision":0,"todos":[]},
             "activeTurn":{"turnId":"t1","text":"hi","startedAtMs":0,"stopRequested":false,
               "partialMessages":[],
               "retry":{"attempt":2,"maxAttempts":8,"delayMs":5000,"deadlineMs":123456,"reason":"serverError"}},
             "epoch":"e1","seq":0}
            """.utf8))
        let engine = try SyncEngine(snapshot: snap)
        #expect(engine.modelStatus?["state"]?.string == "retrying",
                "the retry wait survives re-attach")
        #expect(engine.modelStatus?["deadlineMs"]?.number == 123456)
    }
}

@Suite("worker rows wire fixture")
struct WorkerRowsFixtureTests {

    /// The committed fixture — whose exact bytes the Rust test
    /// `worker_rows_wire_matches_mobile_fixture` pins to the production
    /// serialization of real converted records — decodes through the
    /// strict Swift type with every field exact. Moved here from the
    /// card tests: nothing in it depends on the card state machine.
    @Test func workerRowsWireMatchesServer() throws {
        let rows = try fixture([Wire.WorkerRow].self, "worker-rows.json")
        // The count must be required BEFORE any indexing: an `#expect`
        // failure does not stop execution and a short fixture would
        // crash the test on a bare subscript.
        try #require(rows.count == 3, "fixture must carry exactly the three pinned rows")

        let running = rows[0]
        #expect(running.taskId == "task-fixture-a")
        #expect(running.profile == "worker-pi")
        #expect(running.status == "running")
        #expect(running.createdAtMs == 1_764_000_001_000)
        #expect(running.updatedAtMs == 1_764_000_002_000)
        #expect(running.result == nil, "a running row carries no result")
        #expect(running.promptPreview.count == 160,
                "the fixture prompt preview is exactly the 160-character bound")
        #expect(running.promptPreview.hasPrefix("implement the feature"))

        let completed = rows[1]
        #expect(completed.taskId == "task-fixture-b")
        #expect(completed.status == "completed")
        #expect(completed.result == "done: three findings fixed")
        #expect(completed.createdAtMs == 1_764_000_000_000)
        #expect(completed.updatedAtMs == 1_764_000_003_000)
        #expect(completed.promptPreview == "review the diff")

        let failed = rows[2]
        #expect(failed.taskId == "task-fixture-c")
        #expect(failed.status == "failed")
        #expect(failed.result == "worker process exited before producing a result")
        #expect(failed.createdAtMs == 1_764_000_004_000)
        #expect(failed.updatedAtMs == 1_764_000_006_000)
        #expect(failed.profile == "worker-codex")
        #expect(failed.promptPreview == "repair the build")

        // The strict decoder REJECTS rows missing required fields — the
        // same enforcement the batch validation relies on.
        let incomplete = try JSONDecoder().decode(JSONValue.self, from: Data("""
        [{"taskId": "x", "profile": "p"}]
        """.utf8))
        #expect(throws: (any Error).self) {
            _ = try incomplete.decode([Wire.WorkerRow].self)
        }
    }
}

import Foundation
import RuagentCore
import RuagentMobile

/// Headless driver for machines where `swift test` cannot run (CLT
/// lacks the Testing module and cannot load macro plugins). Compiled
/// with plain `swiftc`; exercises the REAL fixture JSON from
/// `mobile/fixtures/wire` plus the SyncEngine/DraftStore/AppModel logic
/// through a scripted `ServerConnection` fake.
///
/// Usage: `driver <fixtureDir>`

var failures = 0
var checks = 0
func expect(_ condition: Bool, _ label: String,
            file: String = #fileID, line: Int = #line) {
    checks += 1
    if !condition {
        failures += 1
        print("FAIL \(file):\(line): \(label)")
    } else {
        print("ok  \(label)")
    }
}

let fixtureDir = CommandLine.arguments.count > 1
    ? CommandLine.arguments[1] : "fixtures/wire"

func fixture<T: Decodable>(_ type: T.Type, _ name: String) throws -> T {
    try JSONDecoder().decode(
        T.self, from: Data(contentsOf: URL(fileURLWithPath: fixtureDir)
            .appendingPathComponent(name)))
}

// Fixture ids read back from the committed files (a regenerated dump
// needs no edits).
let snapFixture = try! fixture(Wire.Snapshot.self, "session-attach-snapshot.json")
let PK = snapFixture.session.projectKey
let SID = snapFixture.session.id
let EPOCH = snapFixture.epoch
let SNAPSEQ = snapFixture.seq

func event(seq: UInt64? = nil, afterSeq: UInt64? = nil,
           epoch: String = EPOCH, kind: String,
           payload: String? = nil) throws -> Wire.SessionEventNotification {
    var parts = "\"sessionId\":\"\(SID)\",\"epoch\":\"\(epoch)\",\"kind\":\"\(kind)\""
    if let seq { parts += ",\"seq\":\(seq)" }
    if let afterSeq { parts += ",\"afterSeq\":\(afterSeq)" }
    if let payload { parts += ",\"payload\":{\(payload)}" }
    return try JSONDecoder().decode(
        Wire.SessionEventNotification.self,
        from: Data("{\(parts)}".utf8))
}

// MARK: fixtures decode

do {
    let initResult = try fixture(Wire.InitializeResult.self, "initialize-result.json")
    expect(initResult.protocolVersion == 8, "initialize protocolVersion=8")
    expect(initResult.auth.deviceToken != nil, "device token present")
    let snapshot = snapFixture
    expect(snapshot.epoch == EPOCH && snapshot.seq == SNAPSEQ, "snapshot epoch/seq")
    expect(snapshot.activeTurn?.text == "fixture first prompt", "activeTurn text")
    let list = try fixture([Wire.SessionSummary].self, "session-list.json")
    expect(list[0].owner == .thisServer, "owner thisServer")
    let page = try fixture(Wire.SessionHistoryResult.self, "session-history.json")
    if case let .user(id, text) = page.rows[0] {
        expect(id == 1 && text == "fixture first prompt", "history user row")
    } else { expect(false, "history row kind") }
    let frame = try fixture(JSONValue.self, "turn-stop-result.json")
    let body = try frame["error"]?.decode(Wire.RpcErrorBody.self)
    expect(body?.data?.code.rawValue == "TURN_MISMATCH", "TURN_MISMATCH error")
} catch {
    expect(false, "fixture decode threw \(error)")
}

// MARK: SyncEngine merge rules

do {
    let snapshot = try fixture(Wire.Snapshot.self, "session-attach-snapshot.json")
    var engine = SyncEngine(snapshot: snapshot)
    expect(engine.activeTurnText == "fixture first prompt", "engine shows snapshot activeTurn.text")
    expect(engine.durable.contains { $0.id.hasPrefix("snap:") }, "snapshot turn prompt in durable")

    // duplicate seq → drop (released-hold overlap), NOT resync
    expect(engine.ingest(try event(seq: SNAPSEQ, kind: "turn/started")) == .ignored,
           "seq<=seq dropped")
    // gap → resync
    expect(engine.ingest(try event(seq: SNAPSEQ + 5, kind: "turn/finished")) == .needsResync,
           "seq gap → resync")

    var fresh = SyncEngine(snapshot: snapshot)
    expect(fresh.ingest(try event(afterSeq: 2, epoch: "other", kind: "message/delta",
        payload: "\"messageId\":\"m\",\"delta\":\"x\"")) == .needsResync,
        "ephemeral epoch mismatch → resync")
    var anchored = SyncEngine(snapshot: snapshot)
    expect(anchored.ingest(try event(afterSeq: SNAPSEQ - 1, kind: "message/delta",
        payload: "\"messageId\":\"m\",\"delta\":\"old\"")) == .ignored
           && anchored.liveStream == "",
           "afterSeq<seq ephemeral dropped")
    _ = anchored.ingest(try event(afterSeq: SNAPSEQ, kind: "message/delta",
        payload: "\"messageId\":\"m\",\"delta\":\"new\""))
    expect(anchored.liveStream == "new", "afterSeq==seq applied")

    // identical texts stay distinct rows (identity, not content)
    var dup = SyncEngine(snapshot: snapshot)
    _ = dup.ingest(try event(seq: SNAPSEQ + 1, kind: "message/completed",
        payload: "\"messageId\":\"a\",\"kind\":\"answer\",\"text\":\"same\""))
    _ = dup.ingest(try event(seq: SNAPSEQ + 2, kind: "message/completed",
        payload: "\"messageId\":\"b\",\"kind\":\"answer\",\"text\":\"same\""))
    expect(dup.durable.count == 3, "identical-text messages are distinct")

    // composite question identity: same requestId, different workers.
    // The questions enter through the production gates — the row must
    // exist and controlReady must bind its generation, or the request
    // is noise the engine never records.
    var q = SyncEngine(snapshot: snapshot)
    var qseq = SNAPSEQ
    func queue(_ engine: inout SyncEngine, _ task: String, _ generation: String) throws {
        qseq += 1
        _ = engine.ingest(try event(seq: qseq, kind: "worker/queued",
            payload: "\"taskId\":\"\(task)\",\"delegationPrompt\":\"d\""))
        qseq += 1
        _ = engine.ingest(try event(seq: qseq, kind: "worker/controlReady",
            payload: "\"address\":{\"taskId\":\"\(task)\",\"generation\":\"\(generation)\"}"))
    }
    try queue(&q, "w1", "g1")
    try queue(&q, "w2", "g2")
    qseq += 1
    _ = q.ingest(try event(seq: qseq, kind: "worker/inputRequested",
        payload: """
            "address":{"taskId":"w1","generation":"g1"},
            "question":{"requestId":"q1","method":"_pi/input","title":"?"}
            """))
    qseq += 1
    _ = q.ingest(try event(seq: qseq, kind: "worker/inputRequested",
        payload: """
            "address":{"taskId":"w2","generation":"g2"},
            "question":{"requestId":"q1","method":"_pi/input","title":"?"}
            """))
    expect(q.pendingQuestions.count == 2, "cross-worker same requestId kept")
    qseq += 1
    _ = q.ingest(try event(seq: qseq, kind: "worker/inputResolved",
        payload: "\"requestId\":\"q1\",\"address\":{\"taskId\":\"w1\",\"generation\":\"g1\"}"))
    expect(q.pendingQuestions.count == 1
           && q.pendingQuestions.keys.first?.taskId == "w2",
           "resolve matches (taskId,generation,requestId)")

    // finished worker result kept on the activity
    var w = SyncEngine(snapshot: snapshot)
    _ = w.ingest(try event(seq: SNAPSEQ + 1, kind: "worker/finished",
        payload: """
            "taskId":"w1","result":{"taskId":"w1","status":"completed","summary":"done",
            "changedFiles":["a.rs"],"tests":[{"command":"cargo test","status":"passed"}],
            "remainingIssues":[],"usage":{"inputTokens":1,"outputTokens":2,
            "cachedReadTokens":0,"cacheCreationTokens":0,"reasoningTokens":0,"totalTokens":3}}
            """))
    expect(w.workers["w1"]?.result?.summary == "done", "WorkResult.summary is String")
    expect({ if case .finished = w.workers["w1"]?.phase { return true }; return false }(),
           "finished phase visible")
}

// MARK: DraftStore pending records

do {
    let store = DraftStore(suite: "ruagent.driver.\(UUID().uuidString)")
    let key = DraftKey(serverHost: "h", deviceId: "d", projectKey: "p", sessionId: "s")
    let op = store.markPending(key, PendingOp(kind: .turnStart, text: "hi"))
    let op2 = store.markPending(key, PendingOp(kind: .turnStop, targetId: "t1"))
    store.updateText(key, text: "editing")
    let draft = store.load(key)
    expect(draft?.pending.count == 2, "distinct ops don't share one record")
    expect(draft?.text == "editing", "updateText preserves pending")
    store.clearPending(key, opId: op.id)
    expect(store.load(key)?.pending.map(\.id) == [op2.id],
           "clearPending removes only that record")
    store.clearScope(serverHost: "h", deviceId: "d")
    expect(store.load(key) == nil, "clearScope drops records")
}

// MARK: AppModel over a scripted connection

final class FakeConnection: ServerConnection, @unchecked Sendable {
    private let lock = NSLock()
    private var sink: AsyncStream<KernelClient.Notification>.Continuation
    private var live = false
    private var gateAll = false
    private var gateContinuations: [CheckedContinuation<Void, Never>] = []
    var route: (String, JSONValue?) -> JSONValue?
    private var requests: [String] = []

    init(route: @escaping (String, JSONValue?) -> JSONValue?) {
        self.route = route
        var c: AsyncStream<KernelClient.Notification>.Continuation!
        notifications = AsyncStream { c = $0 }
        sink = c
    }

    let notifications: AsyncStream<KernelClient.Notification>
    var isAlive: Bool { lock.withLock { live } }

    func connect(clientInfo: Wire.ClientInfo,
                 deviceToken: String?,
                 redeem: Wire.InitializeRedeem?) async throws -> Wire.InitializeResult {
        lock.withLock { live = true }
        return try fixture(Wire.InitializeResult.self, "initialize-result.json")
    }

    func request(method: String, params: JSONValue?) async throws -> JSONValue {
        lock.withLock { requests.append(method) }
        if lock.withLock({ gateAll }) {
            await withCheckedContinuation { c in
                lock.withLock { gateContinuations.append(c) }
            }
            throw KernelError.disconnected
        }
        guard lock.withLock({ live }) else { throw KernelError.disconnected }
        if let result = route(method, params) { return result }
        throw KernelError.rpc(code: -32601, message: "unrouted \(method)", data: nil)
    }

    func detach() {
        lock.withLock { live = false }
        sink.finish()
    }

    func drop() {
        lock.withLock { live = false }
        let list = lock.withLock { () -> [CheckedContinuation<Void, Never>] in
            let l = gateContinuations; gateContinuations = []; return l
        }
        list.forEach { $0.resume() }
        sink.finish()
    }

    func emit(_ note: KernelClient.Notification) { sink.yield(note) }
    func gateNext() { lock.withLock { gateAll = true } }
    func sentMethods() -> [String] { lock.withLock { requests } }
}

func routes() -> (String, JSONValue?) -> JSONValue? {
    { method, params in
        switch method {
        case "project/list": return try? fixtureJSON("project-list.json")
        case "kernel/status": return try? fixtureJSON("kernel-status.json")
        case "session/list":
            // Targeted reads only: rows in the requested id order.
            guard let value = try? fixtureJSON("session-list.json"),
                  case let .array(rows) = value else { return nil }
            guard let params, case let .object(object) = params,
                  let idsValue = object["sessionIds"], case let .array(items) = idsValue
            else { return .array(rows) }
            var byId: [String: JSONValue] = [:]
            for row in rows {
                guard case let .object(rowObject) = row,
                      let idValue = rowObject["id"], case let .string(id) = idValue else { continue }
                byId[id] = row
            }
            let wanted = items.compactMap { item -> String? in
                if case let .string(id) = item { return id }
                return nil
            }
            return .array(wanted.compactMap { byId[$0] })
        case "session/window":
            guard let value = try? fixtureJSON("session-list.json"),
                  case let .array(rows) = value else { return nil }
            var ids: [JSONValue] = []
            for row in rows {
                guard case let .object(rowObject) = row,
                      let idValue = rowObject["id"], case let .string(id) = idValue else { continue }
                ids.append(.string(id))
            }
            var count = rows.count
            if let params, case let .object(object) = params,
               let rowsValue = object["rows"], case let .number(number) = rowsValue {
                count = max(0, min(Int(number), rows.count))
            }
            return .object([
                "ids": .array(ids),
                "rows": .array(Array(rows.prefix(count))),
            ])
        case "session/history": return try? fixtureJSON("session-history.json")
        case "session/attach": return try? fixtureJSON("session-attach-snapshot.json")
        case "session/open": return (try? fixtureJSON("session-open.json"))?["result"]
        case "session/create": return try? fixtureJSON("session-create.json")
        case "turn/start": return .object(["turnId": .string("t-new")])
        case "turn/stop": return .object([:])
        case "worker/answer": return .object([:])
        default: return nil
        }
    }
}

func fixtureJSON(_ name: String) throws -> JSONValue {
    try JSONDecoder().decode(
        JSONValue.self,
        from: Data(contentsOf: URL(fileURLWithPath: fixtureDir)
            .appendingPathComponent(name)))
}

@MainActor
func until(_ label: String, _ condition: @MainActor () -> Bool) async {
    for _ in 0..<300 where !condition() {
        try? await Task.sleep(nanoseconds: 20_000_000)
    }
    expect(condition(), "until: \(label)")
}

@MainActor
func appModelTests() async {
    do {
        let store = MemorySecretStore()
        let fake = FakeConnection(route: routes())
        var next: FakeConnection? = fake
        let model = AppModel(
            store: store,
            draftSuite: "ruagent.driver.\(UUID().uuidString)",
            userDefaults: UserDefaults(suiteName: "ruagent.driver.\(UUID().uuidString).defaults")!,
            connectionFactory: { _ in
                defer { next = nil }
                return next ?? FakeConnection(route: routes())
            })
        try! store.save("token.m.ts.net.dev-test", value: "tok")
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await until("connected+catalog") {
            model.phase == .connected && !model.grantedProjects.isEmpty
        }

        expect(model.grantedProjects.first?.key == PK, "project listed")
        expect(model.runningSessions.contains(SID), "kernel/status marks running")
        // The lazy catalog reads a project's sessions only when the
        // project is OPEN — connected+projects no longer implies
        // sessions are loaded (§3 目录惰性读取).
        await model.setProjectVisible(PK, true)
        await model.openProject(PK)
        await until("opened project sessions") {
            !(model.sessions[PK] ?? []).isEmpty
        }
        let session = model.sessions[PK]!.first!
        await model.view(session: session, projectKey: PK)
        await until("engine+history") {
            model.engines[SID] != nil && !(model.history[SID] ?? []).isEmpty
        }
        let rows = model.rows(for: SID)
        expect(rows.contains { $0.id == "hist:m:1:0" }, "history row id keyed by merge key (messageId+occurrence)")
        expect(rows.contains { $0.id.hasPrefix("live:snap:") },
               "live activeTurn prompt shown before its history row")

        // Mid-flight send + socket drop → 结果未知 record.
        fake.gateNext()
        async let _: Void = model.send(sessionId: SID, text: "fixture first prompt")
        try? await Task.sleep(nanoseconds: 60_000_000)
        fake.drop()
        // The drop itself re-arms the bounded automatic recovery — no
        // manual reconnect needed (product semantics since the 1126
        // recovery round; unreachable is transient, never a parked end
        // state while the budget lasts).
        await until("auto-recovered after drop") {
            model.phase == .connected && !model.sessions.isEmpty
        }
        expect(model.unknownBySession[SID]?.contains {
            $0.kind == .turnStart && $0.text == "fixture first prompt" } == true,
               "pending record persisted on drop")

        // Same text in history only HINTS at landing — the op
        // stays 结果未知 (plan §8.3); nothing is auto-cleared.
        await until("reconnected; op still unknown") {
            model.phase == .connected
                && !model.sessions.isEmpty
        }
        try? await Task.sleep(nanoseconds: 200_000_000)
        expect(model.unknownBySession[SID]?.isEmpty == false,
               "same text in history does NOT clear the pending record")

        // The user resolves it: resend reuses the record or discard drops it.
        let op = model.unknownBySession[SID]!.first { $0.kind == .turnStart }!
        model.discardPending(op: op, sessionId: SID)
        expect(model.unknownBySession[SID]?.isEmpty != false,
               "explicit discard clears the record")

        // Viewed session re-attached on the new connection.
        expect(model.engines[SID] != nil, "viewed session re-attached after reconnect")
    }

    do {
        // Vanished project drops sessions/engines/drafts.
        let store = MemorySecretStore()
        let fake = FakeConnection(route: routes())
        var next: FakeConnection? = fake
        let model = AppModel(
            store: store,
            draftSuite: "ruagent.driver.\(UUID().uuidString)",
            userDefaults: UserDefaults(suiteName: "ruagent.driver.\(UUID().uuidString).defaults")!,
            connectionFactory: { _ in
                defer { next = nil }
                return next ?? FakeConnection(route: routes())
            })
        try! store.save("token.m.ts.net.dev-test", value: "tok")
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await until("connected") { !model.grantedProjects.isEmpty }
        await model.openProject(PK)
        await until("sessions listed") { !(model.sessions[PK] ?? []).isEmpty }
        let session = model.sessions[PK]!.first!
        await model.view(session: session, projectKey: PK)
        await until("attached") { model.engines[SID] != nil }

        fake.route = { method, _ in
            method == "project/list" ? .array([])
                : method == "kernel/status" ? .array([]) : nil
        }
        fake.emit(.catalogChanged(try! JSONDecoder().decode(
            Wire.CatalogChanged.self,
            from: Data(#"{"projectKeys":[],"sessions":[]}"#.utf8))))
        await until("project dropped") { model.grantedProjects.isEmpty }
        expect(model.sessions[PK] == nil && model.engines[SID] == nil,
               "grant revoke drops sessions+engines")
    }

    do {
        // Gap → resync (attach again), catalog/changed → refresh.
        let store = MemorySecretStore()
        let fake = FakeConnection(route: routes())
        var next: FakeConnection? = fake
        let model = AppModel(
            store: store,
            draftSuite: "ruagent.driver.\(UUID().uuidString)",
            userDefaults: UserDefaults(suiteName: "ruagent.driver.\(UUID().uuidString).defaults")!,
            connectionFactory: { _ in
                defer { next = nil }
                return next ?? FakeConnection(route: routes())
            })
        try! store.save("token.m.ts.net.dev-test", value: "tok")
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await until("connected") { !model.grantedProjects.isEmpty }
        await model.openProject(PK)
        await until("sessions listed") { !(model.sessions[PK] ?? []).isEmpty }
        let session = model.sessions[PK]!.first!
        await model.view(session: session, projectKey: PK)
        await until("attached") { model.engines[SID] != nil }

        fake.emit(.sessionEvent(try! event(seq: SNAPSEQ + 90, kind: "turn/finished",
                                           payload: "\"turnId\":\"x\"")))
        await until("resync re-attach") {
            fake.sentMethods().filter { $0 == "session/attach" }.count >= 2
        }
    }
}

await appModelTests()

print("\n\(checks) checks, \(failures) failures")
exit(failures == 0 ? 0 : 1)

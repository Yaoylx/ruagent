import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

/// iphone-loading-design §4 窗口机验收：turn/finished 与在途 newest 交错
/// 恰好追读一次；older 失败不自动重试且错误写入受 token 保护；手动重试
/// 总能到最早。全部经真实生产路径（AppModel + 脚本连接的事件日志），
/// 每个断言都是一次请求一次观察,没有互相等待,没有 sleep 轮询。

@Suite("history window step-3 (§4)")
@MainActor
struct HistoryWindowStep3Tests {

    /// Boot into an attached session with a one-page history.
    private func boot(_ harness: (model: AppModel, store: MemorySecretStore,
                                factory: ConnectionFactory, log: EventLog)) async {
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let session = harness.model.sessions[PK]!.first!
        await harness.model.view(session: session, projectKey: PK)
        await expectPublished("first history page", harness.model.$history) {
            !($0[SID] ?? []).isEmpty
        }
        await expectPublished("snapshot installed", harness.model.$engines) {
            $0[SID] != nil
        }
    }

    private func expectHistorySettled(_ model: AppModel) async {
        await expectPublished("newest history settled", model.$history) { _ in
            model.windows[SID]?.inFlight == nil
        }
    }

    /// turn/finished arriving while a newest page is in flight owes
    /// EXACTLY ONE trailing read: the flight's server-side sample may
    /// predate the turn's persisted rows. The gate proves the request
    /// is parked (the connection logs `parked` in the same synchronous
    /// closure that registers the continuation); the finish is consumed
    /// by the engine before the reply is released — causal order, never
    /// a timing guess.
    @Test func finishDuringInFlightNewestCostsExactlyOneTrailingRead() async throws {
        let harness = makeHarness()
        await boot(harness)
        let seqBase = try #require(harness.model.engines[SID]?.seq)
        let conn = harness.factory.connection(0)
        let baseline = harness.log.count(of: "session/history")

        // Park the NEXT history request: the finished event arrives
        // behind it while the sample is in flight.
        conn.gate("session/history")
        let cursor = harness.log.cursor()
        // Re-view demands a newest page — it parks at the gate.
        harness.model.requestNewestHistory(sessionId: SID)
        guard await harness.log.nextBounded(after: cursor, timeout: 5, matching: {
            $0.method == "session/history" && $0.stage == "parked"
        }) != nil else {
            conn.ungate("session/history")
            conn.drop()
            Issue.record("the newest page never parked at the gate")
            return
        }
        // NOW the finish lands — provably after the in-flight request
        // was dispatched. The engine consuming it is the causal proof
        // the demand exists before the reply is released.
        conn.emit(.sessionEvent(sessionEvent(
            "turn/finished", seq: seqBase + 1,
            payload: "\"turnId\":\"t\",\"outcome\":\"completed\",\"messageIds\":{\"from\":1,\"to\":1}")))
        await expectPublished("finish consumed", harness.model.$engines) {
            $0[SID]?.seq == seqBase + 1
        }
        conn.ungate("session/history")
        await expectHistorySettled(harness.model)
        #expect(harness.log.count(of: "session/history") == baseline + 2,
                "finish during in-flight newest costs exactly one trailing read, got \(harness.log.count(of: "session/history") - baseline)")
    }

    /// Two finishes during ONE flight still cost exactly one trailing
    /// read: the trailing page is the newest truth of everything that
    /// persisted during the flight.
    @Test func twoFinishesDuringOneFlightStillCostOneTrailing() async throws {
        let harness = makeHarness()
        await boot(harness)
        var seq = try #require(harness.model.engines[SID]?.seq)
        let conn = harness.factory.connection(0)
        let baseline = harness.log.count(of: "session/history")

        conn.gate("session/history")
        let cursor = harness.log.cursor()
        harness.model.requestNewestHistory(sessionId: SID)
        guard await harness.log.nextBounded(after: cursor, timeout: 5, matching: {
            $0.method == "session/history" && $0.stage == "parked"
        }) != nil else {
            conn.ungate("session/history")
            conn.drop()
            Issue.record("the newest page never parked")
            return
        }
        for turn in ["t-a", "t-b"] {
            conn.emit(.sessionEvent(sessionEvent(
                "turn/finished", seq: seq + 1,
                payload: "\"turnId\":\"\(turn)\",\"outcome\":\"completed\",\"messageIds\":{\"from\":1,\"to\":1}")))
            seq += 1
        }
        await expectPublished("both finishes consumed", harness.model.$engines) {
            $0[SID]?.seq == seq
        }
        conn.ungate("session/history")
        await expectHistorySettled(harness.model)
        #expect(harness.log.count(of: "session/history") == baseline + 2)
    }

    /// A finish arriving when NO newest page is in flight is satisfied
    /// by the ordinary demand path — exactly one read, no trailing.
    @Test func finishWithoutInFlightCostsOneReadTotal() async throws {
        let harness = makeHarness()
        await boot(harness)
        let conn = harness.factory.connection(0)
        let baseline = harness.log.count(of: "session/history")
        let seq = try #require(harness.model.engines[SID]?.seq)
        conn.emit(.sessionEvent(sessionEvent(
            "turn/finished", seq: seq + 1,
            payload: "\"turnId\":\"t\",\"outcome\":\"completed\",\"messageIds\":{\"from\":1,\"to\":1}")))
        await expectPublished("finish consumed", harness.model.$engines) {
            $0[SID]?.seq == seq + 1
        }
        await expectHistorySettled(harness.model)
        #expect(harness.log.count(of: "session/history") == baseline + 1)
    }

    @Test func snapshotCoveredFinishesDoNotReadHistory() async throws {
        let harness = makeHarness()
        await boot(harness)
        let conn = harness.factory.connection(0)
        let baseline = harness.log.count(of: "session/history")
        let seq = try #require(harness.model.engines[SID]?.seq)
        try #require(seq > 0)
        conn.gate("session/history")
        defer { conn.ungate("session/history") }
        for covered in [seq, seq - 1] {
            conn.emit(.sessionEvent(sessionEvent("turn/finished", seq: covered,
                payload: "\"turnId\":\"t\",\"outcome\":\"completed\"")))
        }
        conn.emit(.sessionEvent(sessionEvent("turn/started", seq: seq + 1,
            payload: "\"turnId\":\"next\",\"text\":\"next\",\"startedAtMs\":1")))
        await expectPublished("next turn consumed", harness.model.$engines) {
            $0[SID]?.seq == seq + 1
        }
        #expect(harness.model.windows[SID]?.inFlight == nil)
        #expect(harness.log.count(of: "session/history") == baseline)
    }

    /// Older-page failure: NO automatic retry follows (the demand is
    /// cleared), the error is displayed as the older end's, and the
    /// manual retry re-reads exactly that end — reaching the earliest
    /// is always possible through the button.
    @Test func olderFailureNeverRetriesAutomaticallyButButtonRecovers() async throws {
        let harness = makeHarness()
        // Two pages: newest covers 101–200, older covers 1–100.
        let failOlder = UnsafeBox(false)
        harness.factory.route = { method, params in
            if method == "session/history" {
                if params?["beforeMessageId"]?.number != nil {
                    if failOlder.value {
                        return nil // routed to errorRoute below
                    }
                    return .object([
                        "rows": .array((1...100).map { id in
                            .object(["kind": .string("user"),
                                     "messageId": .number(Double(id)),
                                     "text": .string("m\(id)")])
                        }),
                        "firstMessageId": .number(1),
                        "lastMessageId": .number(100),
                        "hasMoreBefore": .bool(false),
                        "legacyFormat": .bool(false),
                    ])
                }
                return .object([
                    "rows": .array((101...200).map { id in
                        .object(["kind": .string("user"),
                                 "messageId": .number(Double(id)),
                                 "text": .string("m\(id)")])
                    }),
                    "firstMessageId": .number(101),
                    "lastMessageId": .number(200),
                    "hasMoreBefore": .bool(true),
                    "legacyFormat": .bool(false),
                ])
            }
            return fixtureRoutes()(method, params)
        }
        harness.factory.errorRoute = { method, params in
            if method == "session/history",
               params?["beforeMessageId"]?.number != nil,
               failOlder.value {
                return rpcError(message: "disk gone", dataCode: "SESSION_HISTORY_FAILED")
            }
            return nil
        }
        await boot(harness)
        let baseline = harness.log.count(of: "session/history")
        #expect(harness.model.historyCursors[SID] == 101)
        #expect(harness.model.historyHasMore[SID] == true)

        // The older page fails.
        failOlder.set(true)
        await harness.model.loadOlderHistory(sessionId: SID)
        await expectPublished("older error displayed", harness.model.$sessionErrors) {
            $0[SID]?.kind == .historyReadFailed
        }
        let afterFailure = harness.log.count(of: "session/history")
        #expect(afterFailure == baseline + 1,
                "exactly one failed attempt — no trailing retry in the same breath")
        // The failure belongs to the OLDER end.
        #expect(harness.model.historyFailureEnd(SID) == "older")
        // A newest demand (turn/finished) does not drag the older read
        // back: the older failure stays latched at zero further reads.
        let conn = harness.factory.connection(0)
        let seq = try #require(harness.model.engines[SID]?.seq)
        conn.emit(.sessionEvent(sessionEvent(
            "turn/finished", seq: seq + 1,
            payload: "\"turnId\":\"t\",\"outcome\":\"completed\",\"messageIds\":{\"from\":101,\"to\":200}")))
        await harness.log.awaitCount(of: "session/history", reaching: afterFailure + 1)
        let historyRequests = harness.log.snapshot().filter {
            $0.method == "session/history" && $0.stage == "sent"
        }
        #expect(historyRequests.count == afterFailure + 1,
                "the only extra read was the finish's newest — the failed older page was never retried")

        // The button (manual retry) reads exactly the older end again —
        // now succeeding, reaching the earliest.
        failOlder.set(false)
        await harness.model.retryHistoryRead(sessionId: SID)
        await expectPublished("older page recovered", harness.model.$historyCursors) {
            $0[SID] == 1
        }
        #expect(harness.model.historyHasMore[SID] == false,
                "the retry reached the earliest")
        #expect(harness.model.sessionErrors[SID] == nil,
                "the same-end success cleared the failure")
    }

    /// Token-protected failure write: a page invalidated mid-flight
    /// (window revision bumped) whose request THEN fails must NOT stamp
    /// an error onto the new truth — the failure belongs to a window
    /// that no longer exists.
    @Test func invalidatedInFlightFailureNeverWritesTheError() async throws {
        let harness = makeHarness()
        // The boot needs a pageable history (the stock fixture ends at
        // the oldest already): newest hasMoreBefore=true, older answers
        // anything — the point is only that the request EXISTS.
        harness.factory.route = { method, params in
            if method == "session/history" {
                if params?["beforeMessageId"]?.number != nil {
                    return .object([
                        "rows": .array([]),
                        "firstMessageId": .number(1),
                        "lastMessageId": .number(1),
                        "hasMoreBefore": .bool(false),
                        "legacyFormat": .bool(false),
                    ])
                }
                return .object([
                    "rows": .array([.object([
                        "kind": .string("user"), "messageId": .number(42),
                        "text": .string("only")])]),
                    "firstMessageId": .number(42),
                    "lastMessageId": .number(42),
                    "hasMoreBefore": .bool(true),
                    "legacyFormat": .bool(false),
                ])
            }
            return fixtureRoutes()(method, params)
        }
        await boot(harness)
        let conn = harness.factory.connection(0)

        // Park an older read, invalidate the window (leave — a real
        // subscription break), then release the request into failure.
        conn.gate("session/history")
        var cursor = harness.log.cursor()
        await harness.model.loadOlderHistory(sessionId: SID)
        guard await harness.log.nextBounded(after: cursor, timeout: 5, matching: {
            $0.method == "session/history" && $0.stage == "parked"
        }) != nil else {
            conn.ungate("session/history")
            conn.drop()
            Issue.record("older read never parked")
            return
        }
        // Fail the gated read AND invalidate the window before the
        // failure lands: errorRoute fires at release time.
        conn.errorRoute = { method, _ in
            method == "session/history"
                ? rpcError(message: "late failure", dataCode: "SESSION_HISTORY_FAILED")
                : nil
        }
        await harness.model.leave(sessionId: SID)
        conn.ungate("session/history")
        // Let the failure actually land in the model: the request's
        // `failed` log entry is the causal proof it resolved.
        let failed = await harness.log.nextBounded(after: cursor, timeout: 20, matching: {
            $0.method == "session/history" && $0.stage == "failed"
        })
        #expect(failed != nil, "the released request must resolve as failed")
        #expect(harness.model.sessionErrors[SID]?.kind != .historyReadFailed,
                "the invalidated page's failure must not stamp the new window")
        _ = cursor
    }
}

// MARK: §8.3 regressions — raw window bounds, reconnect ordering,
// shared in-flight cursor, per-end failures, cancel/refire.

private func probePage(_ first: Double, _ last: Double, folded: Bool) -> JSONValue {
    .object([
        "firstMessageId": .number(first),
        "lastMessageId": .number(last),
        "hasMoreBefore": .bool(true),
        "legacyFormat": .bool(false),
        "rows": .array(folded ? [] : [.object([
            "messageId": .number(first), "kind": .string("user"),
            "text": .string("keep me")])]),
    ])
}

@Suite("history window §8.3 regressions")
@MainActor
struct HistoryWindowRegressions {

    private func registerWhileHeld(_ model: AppModel, epoch: Int) {
        let mount = AppModel.TranscriptSurfaceToken()
        let ticket = OlderInputTicket(surface: mount, generation: 1, kind: .touch)
        model.installOlderInputValidator(sessionId: SID, token: mount) { supplied in
            (supplied.generation == ticket.generation, true, true)
        }
        model.registerOlderDemand(sessionId: SID, epoch: epoch, automatic: true, ticket: ticket)
    }

    private func openSession(_ model: AppModel) async throws {
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        await model.openProject(PK)
        await model.view(session: try #require(model.sessions[PK]?.first), projectKey: PK)
        await expectPublished("initial page", model.$historyCursors) { $0[SID] == 401 }
        // Events may only be emitted into an INSTALLED engine — the
        // attach races the first history page, so the engine is its
        // own causal wait, never assumed.
        await expectPublished("engine installed", model.$engines) { $0[SID] != nil }
    }

    /// 已读窗口保留原始边界:newest 重读页 401…500 整页折叠(零展示行)
    /// 仍与已加载窗口(含 301…400)连续 — 窗口不替换、不丢行、游标不动
    /// (§8.3 反例 foldedNewestStillOverlapsLoadedWindow)。
    @Test func foldedNewestStillOverlapsLoadedWindow() async throws {
        let (model, _, factory, _) = makeHarness()
        let base = fixtureRoutes()
        let newestReplies = UnsafeBox(0)
        factory.route = { method, params in
            guard method == "session/history" else { return base(method, params) }
            if params?["beforeMessageId"]?.number == nil {
                newestReplies.set(newestReplies.value + 1)
                return probePage(401, 500, folded: true)
            }
            return probePage(301, 400, folded: false)
        }
        try await openSession(model)
        await model.loadOlderHistory(sessionId: SID)
        await expectPublished("loaded older", model.$historyCursors) { $0[SID] == 301 }
        try #require(model.history[SID]?.first?.messageId == 301)
        let connection = factory.connection(0)
        let seq = try #require(model.engines[SID]?.seq)
        connection.emit(.sessionEvent(sessionEvent("turn/finished", seq: seq + 1,
            payload: "\"turnId\":\"t\",\"outcome\":\"completed\",\"messageIds\":{\"from\":401,\"to\":500}")))
        await expectPublished("finish consumed", model.$engines) { ($0[SID]?.seq ?? 0) > seq }
        await expectPublished("newest accepted", model.$historyStale) { _ in newestReplies.value >= 2 }
        #expect(model.historyCursors[SID] == 301,
                "the raw window bounds survive — no replacement wipe")
        #expect(model.history[SID]?.first?.messageId == 301)
    }

    /// 重连先 newest:旧连接挂起 newest、排一个 older 之后断线重连 —
    /// 替代连接的历史读取只能是 newest(beforeMessageId 缺省),旧游标
    /// 的排队 older 绝不偷跑(含不排 older 的对照)。
    @Test(arguments: [false, true]) func brokenConnectionDiscardsQueuedOlder(queueOlder: Bool) async throws {
        let (model, _, factory, log) = makeHarness()
        let base = fixtureRoutes()
        factory.route = { method, params in
            guard method == "session/history" else { return base(method, params) }
            return params?["beforeMessageId"]?.number == nil
                ? probePage(401, 500, folded: false) : probePage(301, 400, folded: false)
        }
        try await openSession(model)
        let first = factory.connection(0)
        first.gate("session/history")
        let cursor = log.cursor()
        model.requestNewestHistory(sessionId: SID)
        let parked = await log.nextBounded(after: cursor, timeout: 2) {
            $0.method == "session/history" && $0.stage == "parked"
        }
        if queueOlder { await model.loadOlderHistory(sessionId: SID) }
        let before = UnsafeBox([Double?]())
        factory.onMint = { connection in
            connection.gate("session/attach")
            let route = connection.route
            connection.route = { method, params in
                if method == "session/history" {
                    before.set(before.value + [params?["beforeMessageId"]?.number])
                }
                return route(method, params)
            }
        }
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        let replacement = factory.connection(1)
        let attach = await log.nextBounded(after: cursor, timeout: 1) {
            $0.method == "session/attach" && $0.stage == "parked"
                && $0.connectionOrdinal == replacement.ordinal
        }
        replacement.ungate("session/attach")
        await expectPublished("replacement snapshot", model.$engines) { $0[SID] != nil }
        await expectPublished("replacement newest landed", model.$historyStale) {
            _ in before.value.contains(nil)
        }
        first.ungate("session/history")
        try #require(parked != nil && attach != nil)
        #expect(before.value == [nil],
                "the replacement reads ONLY the newest page first — queued old-cursor older never leaks: \(before.value)")
    }

    /// 手动与自动合流同一游标:按钮登记的在途读与随后的手势需求
    /// 是同一个游标 — 落地后绝不续发第二页(before 序列恰为 [401])。
    @Test func buttonAndGestureShareTheSameCursor() async throws {
        let (model, _, factory, log) = makeHarness()
        let base = fixtureRoutes()
        let cursors = UnsafeBox([Double]())
        factory.route = { method, params in
            guard method == "session/history" else { return base(method, params) }
            guard let before = params?["beforeMessageId"]?.number else {
                return probePage(401, 500, folded: false)
            }
            cursors.set(cursors.value + [before])
            return probePage(before - 100, before - 1, folded: false)
        }
        try await openSession(model)
        let connection = factory.connection(0)
        var machine = OlderPrefetch()
        let cursor = log.cursor()
        connection.gate("session/history")
        machine.manualFire(cursor: model.historyCursors[SID],
                           revision: model.historyWindowRevisions[SID] ?? 0)
        await model.loadOlderHistory(sessionId: SID)
        let parked = await log.nextBounded(after: cursor, timeout: 1) {
            $0.method == "session/history" && $0.stage == "parked"
        }
        if case .fire = machine.intentMovement(
            distance: 100, viewportHeight: 300,
            env: .init(hasMore: true, cursor: model.historyCursors[SID],
                       historyFailed: false, visible: true,
                       windowRevision: model.historyWindowRevisions[SID] ?? 0,
                       cursorOutstanding: true)) {
            await model.loadOlderHistory(sessionId: SID)
        }
        connection.ungate("session/history")
        await expectPublished("first older", model.$historyCursors) { ($0[SID] ?? 401) <= 301 }
        try #require(parked != nil)
        #expect(cursors.value == [401],
                "manual+gesture share the one in-flight cursor, got \(cursors.value)")
    }

    /// 两端失败各自保留:older 失败→newest 失败→重试 newest 成功后,
    /// older 的错误端仍在、重试按钮仍指向 older(不互相清除)。
    @Test func twoFailedEndsKeepOlderRetry() async throws {
        let (model, _, factory, log) = makeHarness()
        let base = fixtureRoutes()
        factory.route = { method, params in
            method == "session/history" ? probePage(401, 500, folded: false) : base(method, params)
        }
        try await openSession(model)
        let connection = factory.connection(0)
        connection.errorRoute = { method, _ in
            method == "session/history"
                ? rpcError(message: "fail", dataCode: "SESSION_HISTORY_FAILED") : nil
        }
        await model.loadOlderHistory(sessionId: SID)
        await expectPublished("failed older", model.$sessionErrors) {
            $0[SID]?.kind == .historyReadFailed
        }
        try #require(model.historyFailureEnd(SID) == "older")
        let cursor = log.cursor()
        model.requestNewestHistory(sessionId: SID)
        let failed = await log.nextBounded(after: cursor, timeout: 2) {
            $0.method == "session/history" && $0.stage == "failed"
        }
        await expectPublished("failed newest", model.$sessionErrors) {
            $0[SID]?.kind == .historyReadFailed && model.historyFailureEnd(SID) == "newest"
        }
        try #require(failed != nil)
        connection.errorRoute = { _, _ in nil }
        await model.retryHistoryRead(sessionId: SID)
        let accepted = await log.nextBounded(after: cursor, timeout: 2) {
            $0.method == "session/history" && $0.stage == "replied"
        }
        try #require(accepted != nil)
        #expect(model.historyFailureEnd(SID) == "older",
                "the newest success never excuses the older end's failure")
        #expect(model.historyEndFailed(SID, end: "older"))
        #expect(!model.historyEndFailed(SID, end: "newest"))
    }

    /// 撤销未发需求后同一游标可再发:newest 在途时手势登记的 older
    /// 被遮挡取消 — 揭开再上翻,模型与机器都允许同一游标再发一次
    /// (它从未真正发出)。
    @Test func cancelUnsentCanRefireSameCursorAfterUncover() async throws {
        let (model, _, factory, log) = makeHarness()
        let base = fixtureRoutes()
        factory.route = { method, params in
            guard method == "session/history" else { return base(method, params) }
            if let before = params?["beforeMessageId"]?.number {
                return probePage(before - 100, before - 1, folded: false)
            }
            return probePage(401, 500, folded: false)
        }
        try await openSession(model)
        let connection = factory.connection(0)
        connection.gate("session/history")
        let cursor = log.cursor()
        model.requestNewestHistory(sessionId: SID)
        let parked = await log.nextBounded(after: cursor, timeout: 1) {
            $0.method == "session/history" && $0.stage == "parked"
        }
        let revision = model.historyWindowRevisions[SID] ?? 0
        let env = OlderPrefetch.Environment(hasMore: true, cursor: 401,
            historyFailed: false, visible: true, windowRevision: revision,
            cursorOutstanding: true)
        let uncoveredEnv = OlderPrefetch.Environment(hasMore: true, cursor: 401,
            historyFailed: false, visible: true, windowRevision: revision,
            cursorOutstanding: false)
        var machine = OlderPrefetch()
        try #require(machine.intentMovement(distance: 150, viewportHeight: 300, env: env) == .fire(cursor: 401))
        await model.loadOlderHistory(sessionId: SID)
        // Occlusion cancels the not-yet-dispatched demand — the machine
        // latch releases through the same funnel the production view uses.
        let cancelled = await model.cancelUnsentOlderDemand(sessionId: SID)
        #expect(cancelled, "an unsent demand existed and died with the occlusion")
        if cancelled { machine.demandCancelled() }
        connection.ungate("session/history")
        let answered = await log.nextBounded(after: cursor, timeout: 1) {
            $0.method == "session/history" && $0.stage == "replied"
        }
        try #require(parked != nil && answered != nil && model.historyCursors[SID] == 401)
        #expect(machine.intentMovement(distance: 130, viewportHeight: 300, env: uncoveredEnv) == .fire(cursor: 401),
                "the never-sent cursor is free to fire exactly once after uncovering")
        // …and the model accepts the re-registered demand for real.
        let before = log.count(of: "session/history")
        await model.loadOlderHistory(sessionId: SID)
        await expectPublished("refired older", model.$historyCursors) { $0[SID] == 301 }
        #expect(log.count(of: "session/history") > before)
    }

    /// 离开后不再投入:leave + 撤销未发之后,迟到的 loadOlder 调用
    /// 不再发出任何读(该会话的阅读面已经不存在)。
    @Test func olderAfterLeavingNeverDispatches() async throws {
        let (model, _, factory, log) = makeHarness()
        let conn = { factory.connection(0) }
        let base = fixtureRoutes()
        factory.route = { method, params in
            if method == "session/history", case var .object(page)? = base(method, params) {
                page["hasMoreBefore"] = .bool(true)
                return .object(page)
            }
            return base(method, params)
        }
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        await model.openProject(PK)
        await model.view(session: try #require(model.sessions[PK]?.first), projectKey: PK)
        await expectPublished("initial history", model.$historyHasMore) { $0[SID] == true }
        await model.leave(sessionId: SID)
        await model.cancelUnsentOlderDemand(sessionId: SID)
        let count = log.count(of: "session/history")
        await model.loadOlderHistory(sessionId: SID)
        let sent = await log.awaitCount(of: "session/history", reaching: count + 1, timeout: 1)
        #expect(!sent)
        _ = conn
    }

    /// 实时可见 epoch 保护(§8.3 动作5):在 epoch E 下决定的需求,
    /// 若注册前可见世代已前进(遮挡又揭开),注册即拒;epoch 相符时
    /// 正常登记并派发。
    @Test func staleVisibilityEpochDropsTheDemand() async throws {
        let (model, _, factory, log) = makeHarness()
        let base = fixtureRoutes()
        factory.route = { method, params in
            guard method == "session/history" else { return base(method, params) }
            if let before = params?["beforeMessageId"]?.number {
                return probePage(before - 100, before - 1, folded: false)
            }
            return probePage(401, 500, folded: false)
        }
        try await openSession(model)
        let epoch = model.transcriptVisibilityEpochs[SID] ?? 0
        // The surface reports itself visible, then hidden, then visible
        // again: the epoch advanced twice. A demand stamped with the
        // OLD epoch is dead on arrival.
        #expect(model.syncTranscriptVisibility(sessionId: SID, visible: true) == false)
        let liveEpoch = model.transcriptVisibilityEpochs[SID] ?? 0
        model.syncTranscriptVisibility(sessionId: SID, visible: false)
        model.syncTranscriptVisibility(sessionId: SID, visible: true)
        let count = log.count(of: "session/history")
        registerWhileHeld(model, epoch: liveEpoch)
        let sent = await log.awaitCount(of: "session/history", reaching: count + 1, timeout: 1)
        #expect(!sent, "a demand decided before the occlusion never dispatches after it")
        // The CURRENT epoch registers and dispatches normally.
        registerWhileHeld(model, epoch: model.transcriptVisibilityEpochs[SID] ?? 0)
        await expectPublished("the fresh demand dispatched", model.$historyCursors) {
            ($0[SID] ?? 401) < 401
        }
    }

    /// 遮挡同步取消未发需求(模型层,不依赖视图异步):newest 在途时
    /// older 需求排队;可见性转 false 的那一刻需求死;派发端放开后
    /// 也不会出现。游标在途真值(olderReadOutstanding)与之一致。
    @Test func hidingCancelsUnsentDemandSynchronously() async throws {
        let (model, _, factory, log) = makeHarness()
        let base = fixtureRoutes()
        factory.route = { method, params in
            guard method == "session/history" else { return base(method, params) }
            if let before = params?["beforeMessageId"]?.number {
                return probePage(before - 100, before - 1, folded: false)
            }
            return probePage(401, 500, folded: false)
        }
        try await openSession(model)
        let conn = factory.connection(0)
        conn.gate("session/history")
        // A newest read parks in flight; the older demand queues.
        model.requestNewestHistory(sessionId: SID)
        let cursor = log.cursor()
        guard await log.nextBounded(after: cursor, timeout: 3, matching: {
            $0.method == "session/history" && $0.stage == "parked"
        }) != nil else {
            conn.ungate("session/history")
            conn.drop()
            Issue.record("the newest read never parked")
            return
        }
        registerWhileHeld(model, epoch: model.transcriptVisibilityEpochs[SID] ?? 0)
        #expect(model.olderReadOutstanding(sessionId: SID, cursor: 401),
                "the queued demand is the machine-visible outstanding truth")
        // The view's production sequence reports visible on appearance
        // first — the hide afterwards is a real transition.
        model.syncTranscriptVisibility(sessionId: SID, visible: true)
        // Hiding cancels it synchronously — the outstanding truth flips
        // in the same synchronous sequence.
        model.syncTranscriptVisibility(sessionId: SID, visible: false)
        #expect(!model.olderReadOutstanding(sessionId: SID, cursor: 401),
                "the cancelled demand is no longer outstanding")
        conn.ungate("session/history")
        // The newest reply landing is the causal settle proof — the
        // log's own replied event, not a row-count guess (the probe
        // pages project a single folded row each).
        guard await log.nextBounded(after: cursor, timeout: 3, matching: {
            $0.method == "session/history" && $0.stage == "replied"
        }) != nil else {
            conn.drop()
            Issue.record("the newest read never settled")
            return
        }
        let count = log.count(of: "session/history")
        model.syncTranscriptVisibility(sessionId: SID, visible: true)
        let sent = await log.awaitCount(of: "session/history", reaching: count + 1, timeout: 1)
        #expect(!sent, "the cancelled demand never dispatches after the newest settles")
        conn.ungate("session/history")
    }

    /// 两端失败各自的重试(§8.3 动作6 显式端):横幅当前显示 newest
    /// 端时,顶部按钮的重试仍然只重试 older 端 — 不是 banner 当前端。
    @Test func olderRetryButtonRetriesTheOlderEndExplicitly() async throws {
        let (model, _, factory, log) = makeHarness()
        let base = fixtureRoutes()
        factory.route = { method, params in
            method == "session/history" ? probePage(401, 500, folded: false) : base(method, params)
        }
        try await openSession(model)
        let conn = factory.connection(0)
        conn.errorRoute = { method, _ in
            method == "session/history"
                ? rpcError(message: "fail", dataCode: "SESSION_HISTORY_FAILED") : nil
        }
        // older fails first, then newest fails — the banner retitles to newest.
        await model.loadOlderHistory(sessionId: SID)
        await expectPublished("older failed", model.$sessionErrors) {
            $0[SID]?.kind == .historyReadFailed
        }
        model.requestNewestHistory(sessionId: SID)
        await expectPublished("newest failed", model.$sessionErrors) { _ in
            model.historyFailureEnd(SID) == "newest"
        }
        conn.errorRoute = { _, _ in nil }
        // The older-end button retries ITS OWN end even while the
        // banner displays the newest failure. §8.3 r4: the latch
        // retires exactly when the retry read is SENT — registration
        // alone never unlocks the failed cursor.
        let cursor = log.cursor()
        await model.retryHistoryRead(sessionId: SID, end: "older")
        try #require(await log.nextBounded(after: cursor, timeout: 2) {
            $0.method == "session/history" && $0.stage == "sent"
        } != nil)
        #expect(!model.historyEndFailed(SID, end: "older"),
                "the explicit older retry's send clears the older end")
        #expect(model.historyEndFailed(SID, end: "newest"),
                "…while the newest end keeps its own failure")
    }

    /// 撤销在途回包不回填已撤权项目(审计回归迁移):entry 读挂起期间
    /// 撤权,回包落地后项目会话仍为空、路由事实不恢复。
    @Test func revokedEntryReplyDoesNotReinstall() async throws {
        let (model, _, factory, log) = makeHarness()
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        let conn = factory.connection(0)
        let cursor = log.cursor()
        conn.gate("session/window")
        let reading = Task { await model.openProject(PK) }
        let parked = await log.nextBounded(after: cursor, timeout: 5) {
            $0.method == "session/window" && $0.stage == "parked"
        }
        guard parked != nil else {
            conn.drop(); await reading.value
            Issue.record("entry not parked"); return
        }
        let original = conn.route
        conn.route = { method, params in
            method == "project/list" ? .array([]) : original(method, params)
        }
        await model.refreshCatalog()
        #expect(!model.grantVerified.contains(PK))
        conn.ungate("session/window")
        await reading.value
        #expect(model.sessions[PK] == nil,
                "after revoke returned \(model.sessions[PK]?.count ?? 0) rows")
        #expect(model.debugProjectOf[SID] == nil)
    }

    /// 重叠的重复点击不为在途 older 失败再发一次(审计回归迁移)。
    @Test func overlappingOlderDoesNotRetryFailure() async throws {
        let (model, _, factory, log) = makeHarness()
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        await model.openProject(PK)
        let conn = factory.connection(0)
        let original = conn.route
        conn.route = { method, params in
            if method == "session/history", case var .object(value)? = original(method, params) {
                value["hasMoreBefore"] = .bool(true)
                return .object(value)
            }
            return original(method, params)
        }
        await model.view(session: try #require(model.sessions[PK]?.first), projectKey: PK)
        await expectPublished("newest", model.$historyHasMore) { $0[SID] == true }
        let before = log.count(of: "session/history")
        let cursor = log.cursor()
        conn.gate("session/history")
        conn.errorRoute = { method, params in
            if method == "session/history", params?["beforeMessageId"]?.number != nil {
                return rpcError(message: "read failed", dataCode: "SESSION_HISTORY_FAILED")
            }
            return nil
        }
        await model.loadOlderHistory(sessionId: SID)
        let parked = await log.nextBounded(after: cursor, timeout: 5) {
            $0.method == "session/history" && $0.stage == "parked"
        }
        guard parked != nil else { conn.drop(); Issue.record("older not parked"); return }
        await model.loadOlderHistory(sessionId: SID)
        conn.ungate("session/history")
        await expectPublished("older failed", model.$sessionErrors) {
            $0[SID]?.kind == .historyReadFailed
        }
        let repeated = await log.awaitCount(of: "session/history", reaching: before + 2, timeout: 1)
        #expect(!repeated,
                "reads after overlap: \(log.count(of: "session/history") - before)")
    }

    /// undo 作废旧尾读:newest 在途期间 finish 标记尾读,undo 先到 —
    /// 新窗口的权威 newest 落地后不再拖出旧尾读(审计回归迁移)。
    @Test func undoDropsTrailingDemandOfInvalidatedNewest() async throws {
        let (model, _, factory, log) = makeHarness()
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await model.refreshCatalog()
        await model.openProject(PK)
        await model.view(session: try #require(model.sessions[PK]?.first), projectKey: PK)
        await expectPublished("history arrived", model.$history) { !($0[SID] ?? []).isEmpty }
        await expectPublished("engine installed", model.$engines) { $0[SID] != nil }
        let conn = factory.connection(0)
        let seq = try #require(model.engines[SID]?.seq)
        let cursor = log.cursor()
        conn.gate("session/history")
        model.requestNewestHistory(sessionId: SID)
        guard await log.nextBounded(after: cursor, timeout: 5, matching: {
            $0.stage == "parked" && $0.method == "session/history"
        }) != nil else { conn.drop(); Issue.record("newest not parked"); return }
        conn.emit(.sessionEvent(sessionEvent("turn/finished", seq: seq + 1,
            payload: "\"turnId\":\"t\",\"outcome\":\"completed\"")))
        await expectPublished("finish consumed", model.$engines) { $0[SID]?.seq == seq + 1 }
        let afterFinish = log.cursor()
        conn.emit(.sessionEvent(sessionEvent("turn/undone", seq: seq + 2,
            payload: "\"messageIds\":{\"from\":1,\"to\":1}")))
        guard await log.nextBounded(after: afterFinish, timeout: 5, matching: {
            $0.stage == "parked" && $0.method == "session/history"
        }) != nil else { conn.drop(); Issue.record("replacement not parked"); return }
        let before = log.count(of: "session/history")
        conn.ungate("session/history")
        let redundant = await log.awaitCount(of: "session/history", reaching: before + 1, timeout: 1)
        #expect(!redundant,
                "fresh post-undo read caused another newest: \(before) -> \(log.count(of: "session/history"))")
    }
}

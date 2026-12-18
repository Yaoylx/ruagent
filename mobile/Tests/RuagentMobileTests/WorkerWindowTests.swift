import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

struct WorkerWindowTrace: Equatable {
    var method: String
    var rows: Int?
    var ids: [String]
}

/// Rig mirroring SessionWindowRig for the workers panel pass: a scripted
/// dataset drives `worker/window` and `worker/rows` from the same rows,
/// every request is traced with its exact ids/rows parameter, and the
/// authoritative order is the server's `(createdAtMs desc, taskId desc)`.
/// Every assertion settles through published state or the awaited read
/// itself — trace counts are observed only after the causal finish of
/// the traffic they cover, never after a timing guess.
@MainActor final class WorkerWindowRig {
    static let pageSize = 30
    let harness = makeHarness()
    var model: AppModel { harness.model }
    let dataset: UnsafeBox<[JSONValue]>
    let calls = UnsafeBox<[WorkerWindowTrace]>([])
    let template: JSONValue

    /// Full-detail replies for `worker/get`, keyed by task id — the
    /// panel routes never use them; only fullscreen detail reads do.
    let workerGetOverrides = UnsafeBox<[String: JSONValue]>([:])

    init(count: Int, sameMillisecond: Bool = false) throws {
        template = try #require(try fixtureJSON("worker-rows.json").array?.first)
        dataset = UnsafeBox(Self.makeRows(count, sameMillisecond: sameMillisecond))
        let data = dataset, trace = calls, base = fixtureRoutes()
        let getOverrides = workerGetOverrides
        let traceLock = NSLock()
        harness.factory.route = { method, params in
            let ids = params?["taskIds"]?.array?.compactMap(\.string) ?? []
            let requested = params?["rows"]?.number.map(Int.init)
            if method == "worker/window" || method == "worker/rows" {
                traceLock.lock()
                trace.set(trace.value + [WorkerWindowTrace(method: method,
                                                           rows: requested,
                                                           ids: ids)])
                traceLock.unlock()
            }
            switch method {
            case "worker/window":
                let limit = min(requested ?? 0, data.value.count)
                return .object([
                    "ids": .array(data.value.compactMap { $0["taskId"] }),
                    "rows": .array(Array(data.value.prefix(limit)))
                ])
            case "worker/rows":
                return .array(ids.compactMap { id in data.value.first { $0["taskId"]?.string == id } })
            case "worker/get":
                if let taskId = params?["taskId"]?.string,
                   let body = getOverrides.value[taskId] {
                    return body
                }
                return base(method, params)
            default:
                return base(method, params)
            }
        }
    }

    /// Rows pre-ordered exactly the way the server scan emits them:
    /// createdAtMs desc, taskId desc. Sequential ids are zero-padded so the
    /// lexical desc order matches the numeric one; the same-millisecond
    /// variant shares one createdAtMs across all rows, leaving taskId desc
    /// as the only differentiator.
    static func makeRows(_ count: Int, sameMillisecond: Bool = false) -> [JSONValue] {
        guard case let .object(template) = try? fixtureJSON("worker-rows.json").array?.first
        else { return [] }
        let profiles = ["worker-pi", "worker-claude", "worker-codex"]
        let statuses = ["completed", "running", "pending", "failed"]
        return (0..<count).map { index in
            var row = template
            let sequence = count - index
            row["taskId"] = .string(String(format: "task-%06d", sequence))
            row["profile"] = .string(profiles[index % profiles.count])
            row["status"] = .string(statuses[index % statuses.count])
            row["createdAtMs"] = .number(sameMillisecond
                ? 1_764_000_001_000
                : Double(1_764_000_001_000 + sequence * 1000))
            row["updatedAtMs"] = .number(Double(1_764_000_001_000 + sequence * 1000 + 7))
            row["promptPreview"] = .string("prompt of task \(sequence)")
            if statuses[index % statuses.count] == "completed" {
                row["result"] = .string("result summary of task \(sequence)")
            } else if statuses[index % statuses.count] == "failed" {
                row["result"] = .string("failure beginning of task \(sequence)")
            } else {
                row.removeValue(forKey: "result")
            }
            return .object(row)
        }
    }

    static func expectedRow(_ json: JSONValue) throws -> Wire.WorkerRow {
        try JSONDecoder().decode(Wire.WorkerRow.self,
                                 from: JSONEncoder().encode(json))
    }

    var ids: [String] { dataset.value.compactMap { $0["taskId"]?.string } }
    var windowCalls: [WorkerWindowTrace] { calls.value.filter { $0.method == "worker/window" } }
    var rowCalls: [WorkerWindowTrace] { calls.value.filter { $0.method == "worker/rows" } }

    /// Connect and view the fixture session so the engine exists and worker
    /// events ingest; the panel surface is claimed explicitly by each test
    /// because visibility is what makes lifecycle reads happen at all.
    func connect() async throws {
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        try #require(await awaitPublished("verified", model.$grantVerified) { $0.contains(PK) })
        await model.openProject(PK)
        try #require(await awaitPublished("sessions listed", model.$sessions) {
            !($0[PK] ?? []).isEmpty
        })
        let session = try #require(model.sessions[PK]?.first)
        await model.view(session: session, projectKey: PK)
        try #require(await awaitPublished("attached", model.$engines) { $0[SID] != nil })
    }

    /// Panel entry through the production funnel: claim the surface, then
    /// the one window read — awaited, so its completion (including the
    /// authoritative install) is causal before any later assertion.
    func enter(owner: String = "panel-owner") async {
        model.claimWorkerPanelSurface(sessionId: SID, owner: owner)
        await model.loadWorkersPanel(sessionId: SID)
    }

    func nextEventSeq() -> UInt64 {
        (model.engines[SID]?.seq ?? 0) + 1
    }

    /// Emit one lifecycle event; returns the seq used so the test can await
    /// the engine consuming exactly it before any conclusion.
    @discardableResult
    func emitLifecycle(_ kind: String, taskId: String, extraPayload: String = "") -> UInt64 {
        let seq = nextEventSeq()
        let payload = extraPayload.isEmpty
            ? "\"taskId\":\"\(taskId)\""
            : "\"taskId\":\"\(taskId)\",\(extraPayload)"
        harness.factory.connection(0).emit(.sessionEvent(
            sessionEvent(kind, seq: seq, payload: payload)))
        return seq
    }

    func awaitEventConsumed(_ seq: UInt64) async throws {
        try #require(await awaitPublished("event \(seq) consumed", model.$engines) {
            ($0[SID]?.seq ?? 0) >= seq
        })
    }

    /// Complete equality of every loaded row against the authoritative dataset.
    func expectLoadedRows(upTo loaded: Int, sourceLocation: SourceLocation = #_sourceLocation) throws {
        for index in 0..<min(loaded, dataset.value.count) {
            let row = dataset.value[index]
            let id = try #require(row["taskId"]?.string)
            let actual = try #require(model.workerRow(sessionId: SID, taskId: id),
                                      "missing body for row \(index) id \(id)",
                                      sourceLocation: sourceLocation)
            let expected = try Self.expectedRow(row)
            #expect(actual == expected,
                    "row \(index) mismatch",
                    sourceLocation: sourceLocation)
        }
    }
}

@Suite struct WorkerWindowTests {

@MainActor
@Test func manualWorkerWindowThroughLastRow() async throws {
    for count in [0, 1, 30, 121] {
        let rig = try WorkerWindowRig(count: count)
        try await rig.connect()
        await rig.enter()

        let ids = rig.ids
        #expect(rig.model.workerWindowOrder(sessionId: SID) == ids, "count \(count): order mismatch")

        // Exactly one initial window, first rows in the same round trip,
        // zero whole-table reads and zero supplementary row reads.
        #expect(rig.windowCalls.count == 1, "count \(count): expected one window")
        #expect(rig.windowCalls.first?.rows == WorkerWindowRig.pageSize)
        #expect(rig.rowCalls.isEmpty, "count \(count): premature worker/rows")
        #expect(rig.harness.log.count(of: "worker/list") == 0,
                "count \(count): worker/list must never be read")

        let initiallyLoaded = min(WorkerWindowRig.pageSize, count)
        try rig.expectLoadedRows(upTo: initiallyLoaded)

        // Disjoint expected slices beyond the initially loaded window.
        var expectedSlices: [[String]] = []
        var cursor = initiallyLoaded
        while cursor < count {
            let end = min(cursor + WorkerWindowRig.pageSize, count)
            expectedSlices.append(Array(ids[cursor..<end]))
            cursor = end
        }

        var loadedBoundary = initiallyLoaded
        for (pageIndex, slice) in expectedSlices.enumerated() {
            let missingId = ids[min(loadedBoundary, count - 1)]
            #expect(rig.model.workerRow(sessionId: SID, taskId: missingId) == nil,
                    "count \(count): row \(loadedBoundary) loaded before its batch")
            let rowsBefore = rig.rowCalls.count
            await rig.model.loadMoreWorkerRows(sessionId: SID)
            #expect(rig.rowCalls.count == rowsBefore + 1,
                    "count \(count): batch \(pageIndex) expected exactly one worker/rows")
            let call = try #require(rig.rowCalls.last)
            #expect(call.ids == slice,
                    "count \(count): batch \(pageIndex) ids not the disjoint expected slice")
            loadedBoundary += slice.count
            try rig.expectLoadedRows(upTo: loadedBoundary)
        }

        if count > 0 {
            #expect(rig.model.workerWindowComplete[SID] == true,
                    "count \(count): pass not complete after last row")
        }

        // Terminal actions: extra paging costs zero calls. loadMore is
        // awaited, so its completion — including a suppressed read — is
        // causal before the count.
        let totalBefore = rig.rowCalls.count
        await rig.model.loadMoreWorkerRows(sessionId: SID)
        await rig.model.loadMoreWorkerRows(sessionId: SID)
        #expect(rig.rowCalls.count == totalBefore,
                "count \(count): additional row calls after terminal paging")
        try rig.expectLoadedRows(upTo: count)

        let batchSizes = ([initiallyLoaded] + rig.rowCalls.map(\.ids.count))
            .map(String.init)
            .joined(separator: ",")
        print("worker-window count=\(count) windowCalls=\(rig.windowCalls.count) rowCalls=\(rig.rowCalls.count) batches=\(batchSizes) firstID=\(ids.first ?? "-") lastID=\(ids.last ?? "-") workerList=\(rig.harness.log.count(of: "worker/list"))")
    }
}

@MainActor
@Test func sameMillisecondOrderingIsServerOrderVerbatim() async throws {
    // Concurrent tasks of one message share a createdAtMs millisecond:
    // the server's taskId-desc tiebreak is the whole ordering, and the
    // pass must reproduce it verbatim — never re-sorted by status or
    // update time.
    let rig = try WorkerWindowRig(count: 12, sameMillisecond: true)
    try await rig.connect()
    await rig.enter()

    let ids = rig.ids
    #expect(ids.count == 12)
    // The fixture itself must exercise the tiebreak: same millisecond
    // everywhere, mixed statuses inside it.
    let millis = rig.dataset.value.compactMap { $0["createdAtMs"]?.number }
    #expect(Set(millis).count == 1, "fixture must share one createdAtMs")
    #expect(ids == ids.sorted(by: >), "fixture must already be taskId-desc ordered")
    let statuses = rig.dataset.value.prefix(4).compactMap { $0["status"]?.string }
    #expect(Set(statuses).count > 1, "fixture must mix statuses inside the tiebreak")
    #expect(rig.model.workerWindowOrder(sessionId: SID) == ids,
            "panel ordering must be the server ordering verbatim")
    #expect(rig.windowCalls.count == 1)
    #expect(rig.rowCalls.isEmpty)
}

@MainActor
@Test func longPromptAndResultPreviewsSurviveVerbatim() async throws {
    let rig = try WorkerWindowRig(count: 3)
    let longPrompt = String(repeating: "长提示前缀 ", count: 220) + "PROMPT-END-MARKER"
    let longResult = String(repeating: "result-segment ", count: 180) + "RESULT-END-MARKER"
    let longFailure = String(repeating: "error-segment ", count: 170) + "ERROR-END-MARKER"
    var rows = rig.dataset.value
    guard case var .object(first) = rows[0],
          case var .object(second) = rows[1],
          case var .object(third) = rows[2] else { throw KernelError.invalidResponse }
    first["promptPreview"] = .string(longPrompt)
    first["status"] = .string("completed")
    first["result"] = .string(longResult)
    rows[0] = .object(first)
    second["status"] = .string("failed")
    second["result"] = .string(longFailure)
    rows[1] = .object(second)
    third["status"] = .string("running")
    third.removeValue(forKey: "result")
    rows[2] = .object(third)
    rig.dataset.set(rows)

    try await rig.connect()
    await rig.enter()

    let firstId = try #require(rows[0]["taskId"]?.string)
    let secondId = try #require(rows[1]["taskId"]?.string)
    let thirdId = try #require(rows[2]["taskId"]?.string)
    let installedFirst = try #require(rig.model.workerRow(sessionId: SID, taskId: firstId))
    #expect(installedFirst.promptPreview == longPrompt)
    #expect(installedFirst.result == longResult)
    #expect(installedFirst.promptPreview.count > 1000, "the preview must not be truncated")
    let installedSecond = try #require(rig.model.workerRow(sessionId: SID, taskId: secondId))
    #expect(installedSecond.result == longFailure)
    #expect(installedSecond.status == "failed")
    let installedThird = try #require(rig.model.workerRow(sessionId: SID, taskId: thirdId))
    #expect(installedThird.result == nil, "a running task has no result preview")
}

@MainActor
@Test func queuedInsertsHeadAndReadsExactlyThatId() async throws {
    let rig = try WorkerWindowRig(count: 5)
    try await rig.connect()
    await rig.enter()
    #expect(rig.windowCalls.count == 1)
    #expect(rig.rowCalls.isEmpty)

    // The new task exists server-side from the moment it is queued.
    var rows = rig.dataset.value
    guard case var .object(newRow) = rig.template else { throw KernelError.invalidResponse }
    newRow["taskId"] = .string("task-new-queued")
    newRow["profile"] = .string("worker-pi")
    newRow["status"] = .string("pending")
    newRow["createdAtMs"] = .number(1_764_000_500_000)
    newRow["updatedAtMs"] = .number(1_764_000_500_000)
    newRow["promptPreview"] = .string("brand new delegation")
    newRow.removeValue(forKey: "result")
    rows.insert(.object(newRow), at: 0)
    rig.dataset.set(rows)

    let seq = rig.emitLifecycle("worker/queued", taskId: "task-new-queued")
    // Settle: the point read's install is the causal end of the whole
    // lifecycle chain — the trace assertions after it are exact.
    try #require(await awaitPublished("queued row installed", rig.model.workerWindowRowsPublisher) { _ in
        rig.model.workerRow(sessionId: SID, taskId: "task-new-queued") != nil
    })
    try await rig.awaitEventConsumed(seq)

    #expect(rig.rowCalls.count == 1)
    #expect(rig.rowCalls.last?.ids == ["task-new-queued"],
            "queued must point-read exactly the new id")
    #expect(rig.windowCalls.count == 1, "queued must not re-read the window")
    #expect(rig.model.workerWindowOrder(sessionId: SID).first == "task-new-queued",
            "the new task belongs at the head")
    let installed = try #require(rig.model.workerRow(sessionId: SID, taskId: "task-new-queued"))
    #expect(installed.status == "pending")
    // Nothing else moved: the original order is intact after the head.
    #expect(Array(rig.model.workerWindowOrder(sessionId: SID).dropFirst()) == rig.ids.dropFirst().map { $0 })
}

@MainActor
@Test func queuedBeforeFirstWindowSurvivesAtHead() async throws {
    // The task is queued while the ENTRY window is still on the wire and
    // the server scan already predates it: the window's ids list cannot
    // contain the task, yet the otherwise authoritative ordering must not
    // swallow the locally observed newer addition.
    let rig = try WorkerWindowRig(count: 5)
    try await rig.connect()
    // The reply gate parks AFTER the route ran: the window's scan is
    // computed before the task is ever queued, so its ids list provably
    // cannot contain it — the exact in-flight-entry shape.
    let conn = rig.harness.factory.connection(0)
    conn.gate("reply/worker/window/30")
    defer { conn.ungate() }

    rig.model.claimWorkerPanelSurface(sessionId: SID, owner: "panel-owner")
    let entry = Task { await rig.model.loadWorkersPanel(sessionId: SID) }
    let cursor = rig.harness.log.cursor()
    _ = try #require(await rig.harness.log.nextBounded(after: cursor, timeout: 2) {
        $0.method == "reply/worker/window/30" && $0.stage == "parked"
    }, "the entry window reply never parked")

    // Queued strictly after the window's dispatch — the scan that produced
    // the parked reply cannot know this task (the rig dataset does not add
    // it, modeling exactly that scan order).
    guard case var .object(newRow) = rig.template else { throw KernelError.invalidResponse }
    newRow["taskId"] = .string("task-late-queued")
    newRow["status"] = .string("pending")
    newRow["createdAtMs"] = .number(1_764_000_600_000)
    newRow["updatedAtMs"] = .number(1_764_000_600_000)
    newRow["promptPreview"] = .string("queued mid-flight")
    newRow.removeValue(forKey: "result")
    // Server truth for the point read: the task DOES exist by the time
    // its targeted read arrives (causal ordering on the wire).
    rig.dataset.set([.object(newRow)] + rig.dataset.value)

    let seq = rig.emitLifecycle("worker/queued", taskId: "task-late-queued")
    try await rig.awaitEventConsumed(seq)
    conn.ungate()
    await entry.value

    // Settle through the point read's install.
    try #require(await awaitPublished("late queued installed", rig.model.workerWindowRowsPublisher) { _ in
        rig.model.workerRow(sessionId: SID, taskId: "task-late-queued") != nil
    })
    #expect(rig.model.workerWindowOrder(sessionId: SID).first == "task-late-queued",
            "a task newer than the window's scan must survive at the head")
    #expect(rig.rowCalls.count == 1)
    #expect(rig.rowCalls.last?.ids == ["task-late-queued"])
    // The window installed the scan's rows behind the head.
    #expect(rig.model.workerRow(sessionId: SID, taskId: rig.ids[1]) != nil)
}

@MainActor
@Test func startedAndTerminalUpdateInPlaceWithoutMoving() async throws {
    let rig = try WorkerWindowRig(count: 4)
    try await rig.connect()
    await rig.enter()
    let ids = rig.ids
    let target = try #require(ids.last)

    // Flip the server-side row of the last task through its lifecycle.
    var rows = rig.dataset.value
    let targetIndex = rows.count - 1
    guard case var .object(row) = rows[targetIndex] else { throw KernelError.invalidResponse }
    row["status"] = .string("running")
    row.removeValue(forKey: "result")
    rows[targetIndex] = .object(row)
    rig.dataset.set(rows)

    let orderBefore = rig.model.workerWindowOrder(sessionId: SID)
    rig.emitLifecycle("worker/started", taskId: target)
    try #require(await awaitPublished("started row installed", rig.model.workerWindowRowsPublisher) { _ in
        rig.model.workerRow(sessionId: SID, taskId: target)?.status == "running"
    })
    #expect(rig.rowCalls.count == 1)
    #expect(rig.rowCalls.last?.ids == [target], "started must re-read exactly this id")
    #expect(rig.windowCalls.count == 1, "lifecycle must not re-read the window")
    #expect(rig.model.workerWindowOrder(sessionId: SID) == orderBefore,
            "a started task stays in place — nothing moves")

    // Terminal: result preview installs in place, same position.
    guard case var .object(finishedRow) = rows[targetIndex] else { throw KernelError.invalidResponse }
    finishedRow["status"] = .string("completed")
    finishedRow["result"] = .string("terminal result preview")
    rows[targetIndex] = .object(finishedRow)
    rig.dataset.set(rows)
    rig.emitLifecycle("worker/finished", taskId: target,
                      extraPayload: "\"result\":{\"summary\":\"terminal result preview\"}")
    try #require(await awaitPublished("finished row installed", rig.model.workerWindowRowsPublisher) { _ in
        rig.model.workerRow(sessionId: SID, taskId: target)?.status == "completed"
    })
    #expect(rig.rowCalls.count == 2)
    #expect(rig.rowCalls.last?.ids == [target])
    #expect(rig.model.workerWindowOrder(sessionId: SID) == orderBefore)
    let terminalRow = try #require(rig.model.workerRow(sessionId: SID, taskId: target))
    #expect(terminalRow.status == "completed")
    #expect(terminalRow.result == "terminal result preview")
    #expect(rig.windowCalls.count == 1)
}

@MainActor
@Test func terminalBehindInFlightReadGetsExactlyOneTrailingRefresh() async throws {
    let rig = try WorkerWindowRig(count: 4)
    try await rig.connect()
    await rig.enter()
    let ids = rig.ids
    let target = try #require(ids[1])

    let conn = rig.harness.factory.connection(0)
    // The reply gate parks AFTER the route ran: the sample that returns
    // is the pre-finish one even though the finish event has landed —
    // the exact late-reply shape the trailing refresh exists for.
    conn.gate("reply/worker/rows")
    defer { conn.ungate() }

    rig.emitLifecycle("worker/started", taskId: target)
    let cursor = rig.harness.log.cursor()
    _ = try #require(await rig.harness.log.nextBounded(after: cursor, timeout: 2) {
        $0.method == "reply/worker/rows" && $0.stage == "parked"
    }, "the lifecycle point read never parked at the reply gate")

    // The finish lands while the started read's reply is parked.
    var rows = rig.dataset.value
    guard case var .object(row) = rows[1] else { throw KernelError.invalidResponse }
    row["status"] = .string("completed")
    row["result"] = .string("finished while reading")
    rows[1] = .object(row)
    rig.dataset.set(rows)
    let seq = rig.emitLifecycle("worker/finished", taskId: target,
                                extraPayload: "\"result\":{\"summary\":\"finished while reading\"}")
    try await rig.awaitEventConsumed(seq)

    conn.ungate()
    // Settle: the trailing refresh's install is the end of the chain.
    try #require(await awaitPublished("trailing refresh landed", rig.model.workerWindowRowsPublisher) { _ in
        rig.model.workerRow(sessionId: SID, taskId: target)?.status == "completed"
    })
    #expect(rig.rowCalls.count == 2, "exactly the read plus one trailing refresh")
    #expect(rig.rowCalls.allSatisfy { $0.ids == [target] })
    let final = try #require(rig.model.workerRow(sessionId: SID, taskId: target))
    #expect(final.status == "completed")
    #expect(final.result == "finished while reading")
}

@MainActor
@Test func inFlightPageCoverageAbsorbsLifecycleWithoutDuplication() async throws {
    // A lifecycle event landing while the PAGE covering this id is in
    // flight does not dispatch a parallel point read: the page's own
    // completion owes the one trailing refresh — reads of the same id
    // merge instead of duplicating.
    let rig = try WorkerWindowRig(count: 35)
    try await rig.connect()
    await rig.enter()
    let target = try #require(rig.ids[31])

    let conn = rig.harness.factory.connection(0)
    conn.gate("reply/worker/rows")
    defer { conn.ungate() }

    let page = Task { await rig.model.loadMoreWorkerRows(sessionId: SID) }
    let cursor = rig.harness.log.cursor()
    _ = try #require(await rig.harness.log.nextBounded(after: cursor, timeout: 2) {
        $0.method == "reply/worker/rows" && $0.stage == "parked"
    }, "the page reply never parked")

    // Lifecycle of a row inside the covering page batch.
    var rows = rig.dataset.value
    let targetIndex = try #require(rows.firstIndex { $0["taskId"]?.string == target })
    guard case var .object(row) = rows[targetIndex] else { throw KernelError.invalidResponse }
    row["status"] = .string("running")
    rows[targetIndex] = .object(row)
    rig.dataset.set(rows)
    let seq = rig.emitLifecycle("worker/started", taskId: target)
    try await rig.awaitEventConsumed(seq)

    conn.ungate()
    await page.value
    // The trailing point read converges the post-event truth.
    try #require(await awaitPublished("trailing refresh landed", rig.model.workerWindowRowsPublisher) { _ in
        rig.model.workerRow(sessionId: SID, taskId: target)?.status == "running"
    })
    // Exactly two reads total: the page batch plus the one trailing point
    // read of this id — never a parallel duplicate during the flight.
    let pointReads = rig.rowCalls.filter { $0.ids == [target] }
    let batches = rig.rowCalls.filter { $0.ids.count > 1 }
    #expect(rig.rowCalls.count == 2)
    #expect(pointReads.count == 1, "exactly one trailing point read")
    #expect(batches.count == 1, "exactly one covering batch")
    #expect(batches.first?.ids.contains(target) == true)
}

@MainActor
@Test func undoReconcilesMembershipOnceAndPointReadsVisibleAndOpen() async throws {
    let rig = try WorkerWindowRig(count: 35)
    try await rig.connect()
    await rig.enter()
    // Load one batch so visible/open targets exist below the prefix.
    await rig.model.loadMoreWorkerRows(sessionId: SID)
    #expect(rig.rowCalls.count == 1)
    let ids = rig.ids
    let evicted = ids[3]
    let visibleA = ids[0]
    let visibleB = ids[31]
    rig.model.setVisibleWorkerRows(sessionId: SID, owner: "panel-owner", ids: [visibleA, visibleB])
    // An open fullscreen target outside the visible set joins the same reconcile.
    let openTarget = ids[10]
    rig.model.workerFullscreenOpened(sessionId: SID, taskId: openTarget)
    defer { rig.model.workerFullscreenClosed(sessionId: SID, taskId: openTarget) }

    // The undo removes exactly one member server-side.
    rig.dataset.set(rig.dataset.value.filter { $0["taskId"]?.string != evicted })

    let windowsBefore = rig.windowCalls.count
    let rowsBefore = rig.rowCalls.count
    rig.harness.factory.connection(0).emit(.sessionEvent(
        sessionEvent("turn/undone", seq: rig.nextEventSeq(),
                     payload: "\"messageIds\":{\"from\":1,\"to\":2}")))
    // Settle: the eviction inside the reconcile's zero-row window is the
    // causal proof the window finished (its install evicts the member).
    try #require(await awaitPublished("eviction applied", rig.model.workerWindowOrdersPublisher) { _ in
        !rig.model.workerWindowOrder(sessionId: SID).contains(evicted)
    })

    let reconcileWindow = rig.windowCalls.last
    #expect(rig.windowCalls.count == windowsBefore + 1,
            "exactly one membership reconcile per coalesced undo")
    #expect(reconcileWindow?.rows == 0, "undo reconcile is the zero-row membership check")

    // The reconcile's targeted re-read covers exactly the visible rows
    // and the open task, deduped, in one batch. It is dispatched after
    // the same window reply inside one task chain: the settle above
    // proves the dispatch decision, and the sent-count continuation
    // proves the wire bill.
    try #require(await rig.harness.log.awaitCount(of: "worker/rows", reaching: rowsBefore + 1))
    let reconcileReads = Array(rig.rowCalls.dropFirst(rowsBefore))
    #expect(reconcileReads.count == 1, "visible and open ids coalesce into one batch")
    let expectedTargets = [visibleA, visibleB, openTarget].sorted()
    #expect(reconcileReads.first?.ids.sorted() == expectedTargets,
            "reconcile must point-read exactly the visible rows and open tasks")
    #expect(reconcileReads.first?.ids.contains(evicted) == false,
            "the evicted member is never re-read")

    // Membership truth: the undone task is gone from the pass and its row
    // is evicted — never resurrected.
    #expect(rig.model.workerRow(sessionId: SID, taskId: evicted) == nil,
            "the evicted row must not survive the reconcile")
    #expect(!rig.model.workerWindowOrder(sessionId: SID).contains(evicted))
}

@MainActor
@Test func lateLifecycleReadCannotResurrectUndoneTask() async throws {
    let rig = try WorkerWindowRig(count: 4)
    try await rig.connect()
    await rig.enter()
    let ids = rig.ids
    let target = try #require(ids[1])

    let conn = rig.harness.factory.connection(0)
    // The reply gate parks after the route ran: the read's answer carries
    // the task row even though the undo evicts it server-side meanwhile —
    // the exact resurrection hazard.
    conn.gate("reply/worker/rows")
    defer { conn.ungate() }

    // A lifecycle point read parks its reply on the wire.
    rig.emitLifecycle("worker/started", taskId: target)
    let cursor = rig.harness.log.cursor()
    _ = try #require(await rig.harness.log.nextBounded(after: cursor, timeout: 2) {
        $0.method == "reply/worker/rows" && $0.stage == "parked"
    }, "the point read reply never parked")
    // The read task handle is the completion witness: its finish runs the
    // completion funnel synchronously, so awaiting it proves every
    // decision the late reply caused.
    let readTask = try #require(rig.model.workerRowReadTask(sessionId: SID, taskId: target))

    // The undo evicts the task server-side and fires the reconcile.
    rig.dataset.set(rig.dataset.value.filter { $0["taskId"]?.string != target })
    rig.harness.factory.connection(0).emit(.sessionEvent(
        sessionEvent("turn/undone", seq: rig.nextEventSeq(),
                     payload: "\"messageIds\":{\"from\":1,\"to\":2}")))
    try #require(await awaitPublished("eviction applied", rig.model.workerWindowOrdersPublisher) { _ in
        !rig.model.workerWindowOrder(sessionId: SID).contains(target)
    })

    // Now release the stale reply: the completion funnel discards it, and
    // awaiting the read task itself proves the decision happened.
    conn.ungate()
    _ = try? await readTask.value
    #expect(rig.model.workerRow(sessionId: SID, taskId: target) == nil,
            "a late pre-undo reply must not resurrect the undone task")
    #expect(!rig.model.workerWindowOrder(sessionId: SID).contains(target))
}

@MainActor
@Test func reinstallSnapshotReconcilesMembershipOnce() async throws {
    let rig = try WorkerWindowRig(count: 35)
    try await rig.connect()
    await rig.enter()
    await rig.model.loadMoreWorkerRows(sessionId: SID)
    #expect(rig.rowCalls.count == 1)
    let ids = rig.ids
    let evicted = ids[5]
    let visibleA = ids[0]
    rig.model.setVisibleWorkerRows(sessionId: SID, owner: "panel-owner", ids: [visibleA])

    // The replacement snapshot's truth drops one member server-side.
    rig.dataset.set(rig.dataset.value.filter { $0["taskId"]?.string != evicted })

    let windowsBefore = rig.windowCalls.count
    // A lagged subscription is the snapshot-replacement input: the driver
    // re-attaches, and the reinstall owes exactly one membership reconcile.
    rig.harness.factory.connection(0).emit(.lagged(laggedNote(SID, missed: 2)))
    try #require(await awaitPublished("eviction applied", rig.model.workerWindowOrdersPublisher) { _ in
        !rig.model.workerWindowOrder(sessionId: SID).contains(evicted)
    })

    let reconcileWindows = Array(rig.windowCalls.dropFirst(windowsBefore))
    #expect(reconcileWindows.count == 1,
            "exactly one zero-row reconcile for the replacement snapshot")
    #expect(reconcileWindows.first?.rows == 0)
    #expect(rig.model.workerRow(sessionId: SID, taskId: evicted) == nil)

    // The re-read targets exactly the visible members (the open-tasks set
    // is empty here).
    try #require(await rig.harness.log.awaitCount(of: "worker/rows", reaching: 2))
    let reconcileReads = Array(rig.rowCalls.dropFirst(1))
    #expect(reconcileReads.count == 1)
    #expect(reconcileReads.first?.ids == [visibleA])
}

@MainActor
@Test func hiddenPanelStaysQuietAndReentryReadsOneWindow() async throws {
    let rig = try WorkerWindowRig(count: 5)
    try await rig.connect()
    await rig.enter()
    #expect(rig.windowCalls.count == 1)
    #expect(rig.rowCalls.isEmpty)

    // Close the surface: lifecycle events of the hidden panel are free —
    // no point reads, no reconciles.
    rig.model.endWorkerPanelSurface(sessionId: SID, owner: "panel-owner")
    var rows = rig.dataset.value
    guard case var .object(newRow) = rig.template else { throw KernelError.invalidResponse }
    newRow["taskId"] = .string("task-hidden-queued")
    newRow["status"] = .string("pending")
    newRow["createdAtMs"] = .number(1_764_000_900_000)
    newRow["updatedAtMs"] = .number(1_764_000_900_000)
    newRow["promptPreview"] = .string("queued while hidden")
    newRow.removeValue(forKey: "result")
    rows.insert(.object(newRow), at: 0)
    rig.dataset.set(rows)
    let queuedSeq = rig.emitLifecycle("worker/queued", taskId: "task-hidden-queued")
    let undoSeq = rig.nextEventSeq() + 1
    rig.harness.factory.connection(0).emit(.sessionEvent(
        sessionEvent("turn/undone", seq: undoSeq,
                     payload: "\"messageIds\":{\"from\":1,\"to\":2}")))
    // Both events ingested — proven by the engine consuming the later seq.
    try await rig.awaitEventConsumed(max(queuedSeq, undoSeq))
    #expect(rig.rowCalls.isEmpty, "a hidden panel must not point-read")
    #expect(rig.windowCalls.count == 1, "a hidden panel must not reconcile")

    // Re-entry is a new pass: exactly one fresh window carries the truth.
    rig.model.claimWorkerPanelSurface(sessionId: SID, owner: "panel-owner")
    await rig.model.loadWorkersPanel(sessionId: SID)
    #expect(rig.windowCalls.count == 2)
    #expect(rig.windowCalls.last?.rows == 30)
    #expect(rig.model.workerWindowOrder(sessionId: SID).first == "task-hidden-queued")
    let installed = try #require(rig.model.workerRow(sessionId: SID, taskId: "task-hidden-queued"))
    #expect(installed.status == "pending")
}

@MainActor
@Test func revocationClearsThePassAndRegrantNeverResurrects() async throws {
    let rig = try WorkerWindowRig(count: 5)
    try await rig.connect()
    await rig.enter()
    try rig.expectLoadedRows(upTo: 5)
    #expect(rig.windowCalls.count == 1)
    let originalIds = rig.ids

    // Revoke: the determinate failure clears every server-scoped fact —
    // driven through a failing project/list read, whose rpc fault path is
    // the production DEVICE_REVOKED funnel.
    rig.harness.factory.errorRoute = { method, _ in
        method == "project/list"
            ? rpcError(message: "revoked", dataCode: "DEVICE_REVOKED")
            : nil
    }
    await rig.model.refreshCatalog()
    #expect(rig.model.workerWindowOrder(sessionId: SID).isEmpty,
            "revocation must drop the whole pass")
    #expect(rig.model.workerWindowRows[SID] == nil,
            "revocation must drop every cached row")
    #expect(rig.model.workerPanelVisible(sessionId: SID) == false,
            "the surface ownership dies with the grant")

    // Re-grant: a fresh connection, fresh reads — and the pass rebuilds
    // only from the server's CURRENT truth (one row was removed meanwhile).
    // Revocation destroyed the device token: the re-grant stores it again,
    // exactly like a fresh pairing.
    rig.harness.factory.errorRoute = nil
    try! rig.harness.store.save("token.m.ts.net.dev-test", value: "tok")
    rig.dataset.set(rig.dataset.value.filter { $0["taskId"]?.string != originalIds[1] })
    await rig.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
    try #require(await awaitPublished("regranted", rig.model.$grantVerified) { $0.contains(PK) })
    await rig.model.openProject(PK)
    let session = try #require(rig.model.sessions[PK]?.first)
    await rig.model.view(session: session, projectKey: PK)
    rig.model.claimWorkerPanelSurface(sessionId: SID, owner: "panel-owner")
    await rig.model.loadWorkersPanel(sessionId: SID)

    let rebuiltOrder = rig.model.workerWindowOrder(sessionId: SID)
    #expect(!rebuiltOrder.contains(originalIds[1]),
            "the revoked-era row must not resurrect after re-grant")
    #expect(rig.model.workerRow(sessionId: SID, taskId: originalIds[1]) == nil)
    #expect(rebuiltOrder.count == originalIds.count - 1)
    #expect(rig.harness.factory.mintedCount == 2, "re-grant mints exactly one new connection")
}

@MainActor
@Test func windowFailureShowsOriginalErrorAndExplicitRetryRecovers() async throws {
    let rig = try WorkerWindowRig(count: 5)
    let failWindow = UnsafeBox(false)
    let windowErrorCount = UnsafeBox(0)
    rig.harness.factory.errorRoute = { method, _ in
        if method == "worker/window", failWindow.value {
            failWindow.set(false)
            windowErrorCount.set(windowErrorCount.value + 1)
            return rpcError(message: "window original failure", dataCode: "TEST_WINDOW")
        }
        return nil
    }
    try await rig.connect()
    await rig.enter()
    #expect(rig.windowCalls.count == 1)

    // A pull-refresh failure keeps the painted rows and shows the
    // server's original message; nothing re-reads implicitly.
    failWindow.set(true)
    await rig.model.loadWorkersPanel(sessionId: SID, force: true)
    #expect(windowErrorCount.value == 1)
    #expect(rig.model.panelErrors[SID]?["workers"] == "Workers 读取失败：window original failure")
    try rig.expectLoadedRows(upTo: 5)
    #expect(rig.windowCalls.count == 1, "a failed window must not retry itself")

    // The explicit retry reads exactly one window and clears the error.
    await rig.model.retryWorkersPanelRead(sessionId: SID)
    #expect(rig.windowCalls.count == 2)
    #expect(windowErrorCount.value == 1)
    #expect(rig.model.panelErrors[SID]?["workers"] == nil)
    #expect(rig.model.workerWindowOrder(sessionId: SID) == rig.ids)
}

@MainActor
@Test func pageFailureRetriesExactlyTheOutstandingSlice() async throws {
    let rig = try WorkerWindowRig(count: 31)
    let failRows = UnsafeBox(false)
    let rowsErrorCount = UnsafeBox(0)
    rig.harness.factory.errorRoute = { method, _ in
        if method == "worker/rows", failRows.value {
            failRows.set(false)
            rowsErrorCount.set(rowsErrorCount.value + 1)
            return rpcError(message: "batch original failure", dataCode: "TEST_PAGE")
        }
        return nil
    }
    try await rig.connect()
    await rig.enter()
    #expect(rig.windowCalls.count == 1)

    let expectedSlice = Array(rig.ids[30..<31])
    failRows.set(true)
    await rig.model.loadMoreWorkerRows(sessionId: SID)
    #expect(rowsErrorCount.value == 1)
    #expect(rig.rowCalls.isEmpty, "the errored batch never reaches the route")
    #expect(rig.model.panelErrors[SID]?["workers"] == "Workers 分页读取失败：batch original failure")
    #expect(rig.model.workerRow(sessionId: SID, taskId: rig.ids[30]) == nil)

    // The explicit retry reads exactly the failed slice — not the window.
    await rig.model.retryWorkersPanelRead(sessionId: SID)
    #expect(rig.rowCalls.count == 1)
    #expect(rig.rowCalls.last?.ids == expectedSlice)
    #expect(rig.windowCalls.count == 1, "the retry must target the page, not the window")
    #expect(rig.model.panelErrors[SID]?["workers"] == nil)
    try rig.expectLoadedRows(upTo: 31)
    #expect(rig.model.workerWindowComplete[SID] == true)
}

@MainActor
@Test func rowFailureIsStickyAndRowRetryReadsExactlyThatId() async throws {
    let rig = try WorkerWindowRig(count: 4)
    let failOnce = UnsafeBox(true)
    let rowsErrorCount = UnsafeBox(0)
    rig.harness.factory.errorRoute = { method, params in
        if method == "worker/rows",
           failOnce.value,
           params?["taskIds"]?.array?.compactMap(\.string).count == 1 {
            failOnce.set(false)
            rowsErrorCount.set(rowsErrorCount.value + 1)
            return rpcError(message: "row read original failure", dataCode: "TEST_ROW")
        }
        return nil
    }
    try await rig.connect()
    await rig.enter()
    let target = try #require(rig.ids[1])

    // Fail the lifecycle point read of one task.
    rig.emitLifecycle("worker/started", taskId: target)
    try #require(await awaitPublished("row failure recorded", rig.model.$panelErrors) { _ in
        rig.model.workerRowError(sessionId: SID, taskId: target) != nil
    })
    #expect(rowsErrorCount.value == 1)
    #expect(rig.model.workerRowError(sessionId: SID, taskId: target)
        == "任务读取失败：row read original failure")

    // A second lifecycle event of the same task is stamped but the failed
    // row is frozen: nothing retries it implicitly, not even a new event.
    let seq = rig.emitLifecycle("worker/finished", taskId: target,
                                extraPayload: "\"result\":{\"summary\":\"x\"}")
    try await rig.awaitEventConsumed(seq)
    #expect(rowsErrorCount.value == 1, "failure must never retry implicitly")
    #expect(rig.model.workerRowError(sessionId: SID, taskId: target) != nil,
            "the failure stays sticky across later events")

    // The explicit row retry reads exactly this id and clears the failure.
    // The post-event server truth converges through the retry.
    var rows = rig.dataset.value
    guard case var .object(row) = rows[1] else { throw KernelError.invalidResponse }
    row["status"] = .string("completed")
    row["result"] = .string("terminal truth")
    rows[1] = .object(row)
    rig.dataset.set(rows)
    await rig.model.retryWorkerRow(sessionId: SID, taskId: target)
    #expect(rowsErrorCount.value == 1)
    #expect(rig.rowCalls.last?.ids == [target])
    #expect(rig.model.workerRowError(sessionId: SID, taskId: target) == nil)
    #expect(rig.model.workerRow(sessionId: SID, taskId: target)?.status == "completed")
}

@MainActor
@Test func fullscreenWorkerGetIsUnchangedByThePanel() async throws {
    let rig = try WorkerWindowRig(count: 4)
    try await rig.connect()
    await rig.enter()
    let target = try #require(rig.ids[0])
    let getsBefore = rig.harness.log.count(of: "worker/get")
    let rowsBefore = rig.rowCalls.count
    let windowsBefore = rig.windowCalls.count

    // The detail reply carries content far beyond any preview length —
    // the fullscreen surface must install it verbatim, tail included.
    let fullPrompt = String(repeating: "p", count: 1200) + "PROMPT-TAIL-MARKER"
    let fullResult = String(repeating: "r", count: 1200) + "RESULT-TAIL-MARKER"
    let detailJSON = """
    {"summary":{"taskId":"TASKID","profile":"worker-pi","status":"completed",
    "createdAtMs":1764000001000,"updatedAtMs":1764000002000,
    "prompt":"PROMPTHERE",
    "result":{"taskId":"TASKID","status":"completed","summary":"RESULTHERE",
    "sessionId":"backend-1","changedFiles":[],"tests":[],"remainingIssues":[]}},
    "sessionId":"backend-1"}
    """
        .replacingOccurrences(of: "TASKID", with: target)
        .replacingOccurrences(of: "PROMPTHERE", with: fullPrompt)
        .replacingOccurrences(of: "RESULTHERE", with: fullResult)
    rig.workerGetOverrides.set([target: try JSONDecoder().decode(
        JSONValue.self, from: Data(detailJSON.utf8))])

    // Opening the fullscreen detail issues exactly worker/get for the
    // task — the panel never re-reads anything for it.
    rig.model.workerFullscreenOpened(sessionId: SID, taskId: target)
    try #require(await rig.harness.log.awaitCount(of: "worker/get", reaching: getsBefore + 1))
    try #require(await awaitPublished("detail installed", rig.model.$workerDetails) { _ in
        rig.model.workerDetails[SID]?[target]?.data != nil
    }, "the fullscreen detail never installed")
    let installed = try #require(rig.model.workerDetails[SID]?[target]?.data?.detail.summary)
    #expect(installed.prompt == fullPrompt, "the full prompt — tail included — must land")
    #expect(installed.result?.summary == fullResult, "the full result — tail included — must land")
    #expect(rig.rowCalls.count == rowsBefore, "fullscreen must not trigger panel rows")
    #expect(rig.windowCalls.count == windowsBefore, "fullscreen must not trigger the window")
    rig.model.workerFullscreenClosed(sessionId: SID, taskId: target)

    // The panel's own rows never went through worker/get either.
    #expect(rig.harness.log.count(of: "worker/list") == 0)
}

@MainActor
@Test func sparseEvictionDoesNotSkipOrRepeatFollowingRows() async throws {
    let rig = try WorkerWindowRig(count: 61)
    try await rig.connect()
    await rig.enter()
    let originalIds = rig.ids
    let absentId = originalIds[30]
    let expectedRequest = Array(originalIds[30..<60])
    rig.dataset.set(rig.dataset.value.filter { $0["taskId"]?.string != absentId })

    await rig.model.loadMoreWorkerRows(sessionId: SID)
    #expect(rig.rowCalls.count == 1)
    #expect(rig.rowCalls.first?.ids == expectedRequest)
    #expect(rig.model.workerRow(sessionId: SID, taskId: absentId) == nil)
    var expectedOrder = originalIds
    expectedOrder.removeAll { $0 == absentId }
    #expect(rig.model.workerWindowOrder(sessionId: SID) == expectedOrder)

    for id in expectedRequest.dropFirst() {
        let actual = try #require(rig.model.workerRow(sessionId: SID, taskId: id),
                                  "later row missing after sparse eviction")
        let row = try #require(rig.dataset.value.first { $0["taskId"]?.string == id })
        let expected = try WorkerWindowRig.expectedRow(row)
        #expect(actual == expected)
    }

    await rig.model.loadMoreWorkerRows(sessionId: SID)
    #expect(rig.rowCalls.count == 2)
    #expect(rig.rowCalls.last?.ids == [originalIds[60]],
            "eviction must not skip or repeat the following server row")
    #expect(rig.model.workerRow(sessionId: SID, taskId: originalIds[60]) != nil)
}

@MainActor
@Test func pullRefreshIsOneWindowWithNoRowStorm() async throws {
    let rig = try WorkerWindowRig(count: 35)
    try await rig.connect()
    await rig.enter()
    await rig.model.loadMoreWorkerRows(sessionId: SID)
    #expect(rig.rowCalls.count == 1)
    #expect(rig.windowCalls.count == 1)

    // Pull-to-refresh is a new pass: exactly one window(rows:30), zero
    // supplementary row reads — the rows it carries are the first page.
    await rig.model.loadWorkersPanel(sessionId: SID, force: true)
    #expect(rig.windowCalls.count == 2)
    #expect(rig.windowCalls.last?.rows == 30)
    #expect(rig.rowCalls.count == 1, "pull-to-refresh must not storm row reads")
    try rig.expectLoadedRows(upTo: 30)
}

@MainActor
@Test func resumeAndWorkerRunEnterByTheirOwnCreationOrder() async throws {
    // resume uses a NEW task id and worker/run tasks enter by creation
    // time — the pass orders both strictly by (createdAtMs desc, taskId
    // desc). This fixture puts a run task between two delegations of the
    // same millisecond band and a resume id at the head.
    let rig = try WorkerWindowRig(count: 6)
    try await rig.connect()
    var rows = rig.dataset.value
    guard case var .object(resumed) = rig.template,
          case var .object(run) = rig.template else { throw KernelError.invalidResponse }
    resumed["taskId"] = .string("task-resume-000002")
    resumed["status"] = .string("running")
    resumed["createdAtMs"] = .number(1_764_000_999_000)
    resumed["updatedAtMs"] = .number(1_764_000_999_000)
    resumed["promptPreview"] = .string("resumed delegation")
    resumed.removeValue(forKey: "result")
    run["taskId"] = .string("task-run-000001")
    run["status"] = .string("pending")
    run["createdAtMs"] = .number(1_764_000_998_000)
    run["updatedAtMs"] = .number(1_764_000_998_000)
    run["promptPreview"] = .string("worker run invocation")
    run.removeValue(forKey: "result")
    rows.insert(.object(resumed), at: 0)
    rows.insert(.object(run), at: 1)
    rig.dataset.set(rows)
    await rig.enter()

    #expect(rig.model.workerWindowOrder(sessionId: SID) == rig.ids,
            "the pass must take the server order verbatim — resume head, run second")
    #expect(rig.model.workerWindowOrder(sessionId: SID).prefix(2).map { $0 }
        == ["task-resume-000002", "task-run-000001"])
    try rig.expectLoadedRows(upTo: 8)
    let resumedRow = try #require(rig.model.workerRow(sessionId: SID, taskId: "task-resume-000002"))
    #expect(resumedRow.promptPreview == "resumed delegation")
    let runRow = try #require(rig.model.workerRow(sessionId: SID, taskId: "task-run-000001"))
    #expect(runRow.status == "pending")
}

@MainActor
@Test func failedTerminalInstallsErrorPreviewInPlace() async throws {
    let rig = try WorkerWindowRig(count: 4)
    try await rig.connect()
    await rig.enter()
    let ids = rig.ids
    let target = try #require(ids[2])
    var rows = rig.dataset.value
    guard case var .object(row) = rows[2] else { throw KernelError.invalidResponse }
    row["status"] = .string("failed")
    row["result"] = .string("failure beginning verbatim")
    rows[2] = .object(row)
    rig.dataset.set(rows)

    let orderBefore = rig.model.workerWindowOrder(sessionId: SID)
    rig.emitLifecycle("worker/failed", taskId: target,
                      extraPayload: "\"error\":\"failure beginning verbatim\"")
    try #require(await awaitPublished("failed row installed", rig.model.workerWindowRowsPublisher) { _ in
        rig.model.workerRow(sessionId: SID, taskId: target)?.status == "failed"
    })
    #expect(rig.rowCalls.count == 1)
    #expect(rig.rowCalls.last?.ids == [target])
    #expect(rig.windowCalls.count == 1)
    #expect(rig.model.workerWindowOrder(sessionId: SID) == orderBefore,
            "a failed task stays in place — nothing moves")
    let installed = try #require(rig.model.workerRow(sessionId: SID, taskId: target))
    #expect(installed.status == "failed")
    #expect(installed.result == "failure beginning verbatim",
            "the row's error content is the failure beginning verbatim")
}

@MainActor
@Test func unknownNonQueuedLifecycleReconcilesOnceAndLandsInServerPosition() async throws {
    // A started event of a task the pass cannot know (its queued event
    // predates the client, or was missed before the pass existed) is
    // membership uncertainty — never a blind head insertion: exactly one
    // coalesced zero-row reconcile places the task at its SERVER position
    // and one targeted read supplies the body.
    let rig = try WorkerWindowRig(count: 5)
    try await rig.connect()
    await rig.enter()
    #expect(rig.windowCalls.count == 1)
    let originalOrder = rig.ids

    // The task exists server-side BETWEEN two members — its queued event
    // never reached this pass.
    var rows = rig.dataset.value
    guard case var .object(newRow) = rig.template else { throw KernelError.invalidResponse }
    newRow["taskId"] = .string("task-mid-unknown")
    newRow["status"] = .string("running")
    newRow["createdAtMs"] = .number(Double(rows[2]["createdAtMs"]?.number ?? 0) - 500)
    newRow["updatedAtMs"] = .number(Double(rows[2]["createdAtMs"]?.number ?? 0) - 500)
    newRow["promptPreview"] = .string("unknown member discovered")
    newRow.removeValue(forKey: "result")
    rows.insert(.object(newRow), at: 2)
    rig.dataset.set(rows)

    let seq = rig.emitLifecycle("worker/started", taskId: "task-mid-unknown")
    try await rig.awaitEventConsumed(seq)
    // Settle: the discovered row's install is the end of the chain.
    try #require(await awaitPublished("unknown member installed", rig.model.workerWindowRowsPublisher) { _ in
        rig.model.workerRow(sessionId: SID, taskId: "task-mid-unknown") != nil
    })

    #expect(rig.windowCalls.count == 2, "exactly one membership reconcile")
    #expect(rig.windowCalls.last?.rows == 0, "the reconcile is the zero-row membership check")
    #expect(rig.rowCalls.count == 1, "exactly one targeted read of the discovery")
    #expect(rig.rowCalls.last?.ids == ["task-mid-unknown"])
    // Server position — never the head, never the tail: index 2 of the
    // enlarged ordering, with everything else unmoved.
    let order = rig.model.workerWindowOrder(sessionId: SID)
    #expect(order.count == originalOrder.count + 1)
    #expect(order[2] == "task-mid-unknown",
            "a discovered member takes its server position, not the head")
    var expected = originalOrder
    expected.insert("task-mid-unknown", at: 2)
    #expect(order == expected)
}

@MainActor
@Test func coldWindowTerminalAndStartedEventsGetOneTrailingBatch() async throws {
    // Cold first window in flight: the server flips one member to
    // completed and another to running, pushing worker/finished and
    // worker/started BEFORE the entry reply lands. The scan that produced
    // the parked reply predates both events, so the installed rows are
    // stale — the events must survive as trailing point reads, batched.
    let rig = try WorkerWindowRig(count: 5)
    try await rig.connect()
    let conn = rig.harness.factory.connection(0)
    conn.gate("reply/worker/window/30")
    defer { conn.ungate() }

    rig.model.claimWorkerPanelSurface(sessionId: SID, owner: "panel-owner")
    let entry = Task { await rig.model.loadWorkersPanel(sessionId: SID) }
    let cursor = rig.harness.log.cursor()
    _ = try #require(await rig.harness.log.nextBounded(after: cursor, timeout: 2) {
        $0.method == "reply/worker/window/30" && $0.stage == "parked"
    }, "the entry window reply never parked")

    let ids = rig.ids
    let finishedTarget = try #require(ids[1])
    let startedTarget = try #require(ids[3])
    var rows = rig.dataset.value
    guard case var .object(finishedRow) = rows[1],
          case var .object(startedRow) = rows[3] else { throw KernelError.invalidResponse }
    finishedRow["status"] = .string("completed")
    finishedRow["result"] = .string("finished during cold window")
    rows[1] = .object(finishedRow)
    startedRow["status"] = .string("running")
    startedRow.removeValue(forKey: "result")
    rows[3] = .object(startedRow)
    rig.dataset.set(rows)

    let seqA = rig.emitLifecycle("worker/finished", taskId: finishedTarget,
                                 extraPayload: "\"result\":{\"summary\":\"finished during cold window\"}")
    // Distinct later seq: emission computes engine.seq+1 BEFORE ingestion,
    // so two rapid emits must be chained explicitly or the second is a
    // duplicate redelivery the engine rightly drops.
    let seqB = seqA + 1
    rig.harness.factory.connection(0).emit(.sessionEvent(
        sessionEvent("worker/started", seq: seqB,
                     payload: "\"taskId\":\"\(startedTarget)\"")))
    try await rig.awaitEventConsumed(seqB)
    #expect(rig.rowCalls.isEmpty, "no read may fire before the pass exists")

    conn.ungate()
    await entry.value
    // Settle: the trailing batch's install is the end of the chain.
    try #require(await awaitPublished("trailing batch installed", rig.model.workerWindowRowsPublisher) { _ in
        rig.model.workerRow(sessionId: SID, taskId: finishedTarget)?.status == "completed"
            && rig.model.workerRow(sessionId: SID, taskId: startedTarget)?.status == "running"
    })
    #expect(rig.windowCalls.count == 1, "the cold window itself never re-reads")
    #expect(rig.rowCalls.count == 1, "both trailing obligations merge into one batch")
    let expectedTargets = [finishedTarget, startedTarget].sorted()
    #expect(rig.rowCalls.last?.ids == expectedTargets,
            "the trailing batch covers exactly the two event tasks")
    #expect(rig.model.workerRow(sessionId: SID, taskId: finishedTarget)?.result
        == "finished during cold window")
}

@MainActor
@Test func coldWindowUnknownNonQueuedGetsReconciledAndRead() async throws {
    // A worker/started of a task the cold window's scan cannot contain:
    // the scan predates the event, so absence is no verdict — exactly one
    // coalesced window(0) membership check places the task at its server
    // position and one targeted read supplies the body.
    let rig = try WorkerWindowRig(count: 5)
    try await rig.connect()
    let conn = rig.harness.factory.connection(0)
    conn.gate("reply/worker/window/30")
    defer { conn.ungate() }

    rig.model.claimWorkerPanelSurface(sessionId: SID, owner: "panel-owner")
    let entry = Task { await rig.model.loadWorkersPanel(sessionId: SID) }
    let cursor = rig.harness.log.cursor()
    _ = try #require(await rig.harness.log.nextBounded(after: cursor, timeout: 2) {
        $0.method == "reply/worker/window/30" && $0.stage == "parked"
    }, "the entry window reply never parked")

    // The task joins the server dataset AFTER the scan was taken.
    var rows = rig.dataset.value
    guard case var .object(newRow) = rig.template else { throw KernelError.invalidResponse }
    newRow["taskId"] = .string("task-cold-unknown")
    newRow["status"] = .string("running")
    newRow["createdAtMs"] = .number(Double(rows[2]["createdAtMs"]?.number ?? 0) - 500)
    newRow["updatedAtMs"] = .number(Double(rows[2]["createdAtMs"]?.number ?? 0) - 500)
    newRow["promptPreview"] = .string("unknown during cold window")
    newRow.removeValue(forKey: "result")
    rows.insert(.object(newRow), at: 2)
    rig.dataset.set(rows)

    let seq = rig.emitLifecycle("worker/started", taskId: "task-cold-unknown")
    try await rig.awaitEventConsumed(seq)
    #expect(rig.windowCalls.count == 1, "no window(0) may fire before the pass exists")

    conn.ungate()
    await entry.value
    try #require(await awaitPublished("unknown discovered and read", rig.model.workerWindowRowsPublisher) { _ in
        rig.model.workerRow(sessionId: SID, taskId: "task-cold-unknown") != nil
    })
    #expect(rig.windowCalls.count == 2, "entry plus exactly one membership check")
    #expect(rig.windowCalls.last?.rows == 0, "the membership check is the zero-row window")
    #expect(rig.rowCalls.count == 1)
    #expect(rig.rowCalls.last?.ids == ["task-cold-unknown"])
    let order = rig.model.workerWindowOrder(sessionId: SID)
    #expect(order.count == 6)
    #expect(order[2] == "task-cold-unknown",
            "the discovered member lands at its server position, never the head")
}

@MainActor
@Test func coldWindowUndoNeverResurrectsRemovedTask() async throws {
    // turn/undone lands while the cold entry window is in flight: the
    // reconcile demand must survive the missing ordering, and the old
    // window's reply must never re-install the removed task.
    let rig = try WorkerWindowRig(count: 5)
    try await rig.connect()
    let conn = rig.harness.factory.connection(0)
    conn.gate("reply/worker/window/30")
    defer { conn.ungate() }

    rig.model.claimWorkerPanelSurface(sessionId: SID, owner: "panel-owner")
    let entry = Task { await rig.model.loadWorkersPanel(sessionId: SID) }
    let cursor = rig.harness.log.cursor()
    _ = try #require(await rig.harness.log.nextBounded(after: cursor, timeout: 2) {
        $0.method == "reply/worker/window/30" && $0.stage == "parked"
    }, "the entry window reply never parked")

    let ids = rig.ids
    let removed = try #require(ids[1])
    rig.dataset.set(rig.dataset.value.filter { $0["taskId"]?.string != removed })
    let undoSeq = rig.nextEventSeq()
    rig.harness.factory.connection(0).emit(.sessionEvent(
        sessionEvent("turn/undone", seq: undoSeq,
                     payload: "\"messageIds\":{\"from\":1,\"to\":2}")))
    try await rig.awaitEventConsumed(undoSeq)
    #expect(rig.windowCalls.count == 1, "no reconcile may fire before the pass exists")

    conn.ungate()
    await entry.value
    // Settle: the reconcile's zero-row window evicts the stale member.
    try #require(await awaitPublished("eviction applied", rig.model.workerWindowOrdersPublisher) { _ in
        !rig.model.workerWindowOrder(sessionId: SID).contains(removed)
    })
    #expect(rig.windowCalls.count == 2, "entry plus exactly one coalesced membership check")
    #expect(rig.windowCalls.last?.rows == 0)
    #expect(rig.model.workerRow(sessionId: SID, taskId: removed) == nil,
            "the cold window must not resurrect the undone task")
    #expect(!rig.model.workerWindowOrder(sessionId: SID).contains(removed))
    #expect(rig.model.workerWindowOrder(sessionId: SID).count == ids.count - 1)
}

@MainActor
@Test func coldWindowSnapshotReplacementReconcilesMembership() async throws {
    // A replacement snapshot (lagged subscription) lands while the cold
    // entry window is in flight: same membership danger as the undo —
    // the demand is durable across the missing ordering.
    let rig = try WorkerWindowRig(count: 5)
    try await rig.connect()
    let conn = rig.harness.factory.connection(0)
    conn.gate("reply/worker/window/30")
    defer { conn.ungate() }

    rig.model.claimWorkerPanelSurface(sessionId: SID, owner: "panel-owner")
    let entry = Task { await rig.model.loadWorkersPanel(sessionId: SID) }
    let cursor = rig.harness.log.cursor()
    _ = try #require(await rig.harness.log.nextBounded(after: cursor, timeout: 2) {
        $0.method == "reply/worker/window/30" && $0.stage == "parked"
    }, "the entry window reply never parked")

    let ids = rig.ids
    let removed = try #require(ids[2])
    // Noise events push the live engine BEYOND the snapshot sequence, so
    // the later regression back to exactly SNAPSEQ can only be the fresh
    // snapshot install — never the pre-lag engine.
    for noise in 1...2 {
        let noiseSeq = SNAPSEQ + UInt64(noise)
        conn.emit(.sessionEvent(sessionEvent(
            "message/completed", seq: noiseSeq,
            payload: "\"messageId\":\"noise:\(noise)\",\"turnId\":\"run:noise\",\"kind\":\"answer\",\"text\":\"noise\",\"sourceMessageId\":\(900 + noise)")))
        try #require(await awaitPublished("noise \(noise) consumed", rig.model.$engines) {
            ($0[SID]?.seq ?? 0) >= noiseSeq
        })
    }
    rig.dataset.set(rig.dataset.value.filter { $0["taskId"]?.string != removed })
    conn.emit(.lagged(laggedNote(SID, missed: 2)))
    // The resync driver re-attaches and the replacement snapshot
    // installs: the engine seq REGRESSING to exactly the snapshot
    // sequence is the causal proof the install completed — merely
    // observing the attach request leave proves nothing.
    _ = try #require(await rig.harness.log.nextBounded(after: cursor, timeout: 5) {
        $0.method == "session/attach" && $0.stage == "sent"
    }, "the resync never re-attached")
    try #require(await awaitPublished("snapshot reinstalled", rig.model.$engines) {
        ($0[SID]?.seq ?? 0) == SNAPSEQ
    }, "the replacement snapshot never installed before the window released")

    conn.ungate()
    await entry.value
    try #require(await awaitPublished("eviction applied", rig.model.workerWindowOrdersPublisher) { _ in
        !rig.model.workerWindowOrder(sessionId: SID).contains(removed)
    })
    #expect(rig.windowCalls.count == 2, "entry plus exactly one membership check")
    #expect(rig.windowCalls.last?.rows == 0)
    #expect(rig.model.workerRow(sessionId: SID, taskId: removed) == nil)
}

@MainActor
@Test func fullscreenCoverageSuspendsReadsAndReexposureCatchesUp() async throws {
    // The worker fullscreen covers the mounted panel: lifecycle events
    // and an undo bill NO reads while covered, the obligations are
    // recorded, and re-exposure replays them — the list position itself
    // never moved.
    let rig = try WorkerWindowRig(count: 5)
    try await rig.connect()
    await rig.enter()
    let ids = rig.ids
    let target = try #require(ids[1])
    let orderBefore = rig.model.workerWindowOrder(sessionId: SID)
    #expect(rig.windowCalls.count == 1)
    #expect(rig.rowCalls.isEmpty)

    // Fullscreen opens: the panel stays mounted but is covered.
    rig.model.setWorkerPanelExposed(sessionId: SID, owner: "panel-owner", exposed: false)
    var rows = rig.dataset.value
    guard case var .object(row) = rows[1] else { throw KernelError.invalidResponse }
    row["status"] = .string("completed")
    row["result"] = .string("finished while covered")
    rows[1] = .object(row)
    rig.dataset.set(rows)
    let seqA = rig.emitLifecycle("worker/finished", taskId: target,
                                 extraPayload: "\"result\":{\"summary\":\"finished while covered\"}")
    let undoSeq = max(seqA + 1, rig.nextEventSeq())
    rig.harness.factory.connection(0).emit(.sessionEvent(
        sessionEvent("turn/undone", seq: undoSeq,
                     payload: "\"messageIds\":{\"from\":1,\"to\":2}")))
    try await rig.awaitEventConsumed(undoSeq)
    #expect(rig.rowCalls.isEmpty, "a covered panel must not point-read")
    #expect(rig.windowCalls.count == 1, "a covered panel must not reconcile")
    #expect(rig.model.workerWindowOrder(sessionId: SID) == orderBefore,
            "the ordering is untouched while covered — the position is preserved")

    // Fullscreen closes: exactly the recorded backlog replays — one
    // coalesced membership check and one batched point read of the target.
    rig.model.setWorkerPanelExposed(sessionId: SID, owner: "panel-owner", exposed: true)
    try #require(await awaitPublished("covered finish caught up", rig.model.workerWindowRowsPublisher) { _ in
        rig.model.workerRow(sessionId: SID, taskId: target)?.status == "completed"
    })
    #expect(rig.rowCalls.count == 1, "exactly one catch-up point read")
    #expect(rig.rowCalls.last?.ids == [target])
    #expect(rig.windowCalls.count == 2, "exactly one coalesced membership check")
    #expect(rig.windowCalls.last?.rows == 0)
    #expect(rig.model.workerRow(sessionId: SID, taskId: target)?.result == "finished while covered")
    #expect(rig.model.workerWindowOrder(sessionId: SID) == orderBefore,
            "the list position survived the whole cover cycle")
}

@MainActor
@Test func initiallyCoveredColdOpenReadsNothingUntilReexposed() async throws {
    // The panel mounts already covered (fullscreen open over it, or the
    // app backgrounded on first appearance): the entry read is suppressed
    // entirely, and re-exposure starts exactly one fresh pass.
    let rig = try WorkerWindowRig(count: 4)
    try await rig.connect()
    rig.model.claimWorkerPanelSurface(sessionId: SID, owner: "panel-owner")
    // The exposure report lands with the claim, exactly like the view's
    // onAppear — the covered first appearance is known before any load.
    rig.model.setWorkerPanelExposed(sessionId: SID, owner: "panel-owner", exposed: false)
    await rig.model.loadWorkersPanel(sessionId: SID)
    #expect(rig.windowCalls.isEmpty, "a covered cold open must not read the window")

    // Lifecycle while still covered: nothing, not even the entry.
    var rows = rig.dataset.value
    guard case var .object(row) = rows[0] else { throw KernelError.invalidResponse }
    row["status"] = .string("completed")
    row["result"] = .string("done while backgrounded")
    rows[0] = .object(row)
    rig.dataset.set(rows)
    let target = try #require(rig.ids[0])
    let seq = rig.emitLifecycle("worker/finished", taskId: target,
                                extraPayload: "\"result\":{\"summary\":\"done while backgrounded\"}")
    try await rig.awaitEventConsumed(seq)
    #expect(rig.windowCalls.isEmpty)
    #expect(rig.rowCalls.isEmpty)

    // Foreground return: exactly one entry window — it carries the
    // current server truth, so no trailing or reconcile is even needed.
    rig.model.setWorkerPanelExposed(sessionId: SID, owner: "panel-owner", exposed: true)
    try #require(await awaitPublished("entry window installed", rig.model.workerWindowRowsPublisher) { _ in
        rig.model.workerRow(sessionId: SID, taskId: target)?.status == "completed"
    })
    #expect(rig.windowCalls.count == 1, "re-exposure of a pass-less panel is one entry window")
    #expect(rig.windowCalls.first?.rows == 30)
    #expect(rig.model.workerWindowOrder(sessionId: SID) == rig.ids)
}

@MainActor
@Test func occludedQueuedHeadInsertsButReadsOnlyOnReexposure() async throws {
    // A task queued while covered joins the pass bookkeeping immediately
    // (the list position is never lost) but its row read waits for
    // re-exposure.
    let rig = try WorkerWindowRig(count: 4)
    try await rig.connect()
    await rig.enter()
    rig.model.setWorkerPanelExposed(sessionId: SID, owner: "panel-owner", exposed: false)

    var rows = rig.dataset.value
    guard case var .object(newRow) = rig.template else { throw KernelError.invalidResponse }
    newRow["taskId"] = .string("task-queued-covered")
    newRow["status"] = .string("pending")
    newRow["createdAtMs"] = .number(1_764_000_700_000)
    newRow["updatedAtMs"] = .number(1_764_000_700_000)
    newRow["promptPreview"] = .string("queued while covered")
    newRow.removeValue(forKey: "result")
    rows.insert(.object(newRow), at: 0)
    rig.dataset.set(rows)
    let seq = rig.emitLifecycle("worker/queued", taskId: "task-queued-covered")
    try await rig.awaitEventConsumed(seq)
    #expect(rig.rowCalls.isEmpty, "the covered queued task must not be read")
    #expect(rig.model.workerWindowOrder(sessionId: SID).first == "task-queued-covered",
            "the head insertion itself is bookkeeping, not a read")

    rig.model.setWorkerPanelExposed(sessionId: SID, owner: "panel-owner", exposed: true)
    try #require(await awaitPublished("queued row caught up", rig.model.workerWindowRowsPublisher) { _ in
        rig.model.workerRow(sessionId: SID, taskId: "task-queued-covered") != nil
    })
    #expect(rig.rowCalls.count == 1)
    #expect(rig.rowCalls.last?.ids == ["task-queued-covered"])
    #expect(rig.windowCalls.count == 1, "no reconcile needed for a plain queued catch-up")
}

@MainActor
@Test func occlusionDefersTrailingRefreshUntilReexposure() async throws {
    // A trailing-refresh obligation arises while the panel is still
    // exposed, but the read it owes completes only after coverage began:
    // the obligation is recorded, not read, and replays on re-exposure.
    let rig = try WorkerWindowRig(count: 4)
    try await rig.connect()
    await rig.enter()
    let target = try #require(rig.ids[1])

    let conn = rig.harness.factory.connection(0)
    conn.gate("reply/worker/rows")
    defer { conn.ungate() }

    // The started point read parks at the reply gate.
    let seqA = rig.emitLifecycle("worker/started", taskId: target)
    let cursor = rig.harness.log.cursor()
    _ = try #require(await rig.harness.log.nextBounded(after: cursor, timeout: 2) {
        $0.method == "reply/worker/rows" && $0.stage == "parked"
    }, "the point read reply never parked")

    // The finish lands while still exposed — the trailing obligation
    // exists provably before coverage starts.
    var rows = rig.dataset.value
    guard case var .object(row) = rows[1] else { throw KernelError.invalidResponse }
    row["status"] = .string("completed")
    row["result"] = .string("finished behind coverage")
    rows[1] = .object(row)
    rig.dataset.set(rows)
    rig.harness.factory.connection(0).emit(.sessionEvent(
        sessionEvent("worker/finished", seq: seqA + 1,
                     payload: "\"taskId\":\"\(target)\",\"result\":{\"summary\":\"finished behind coverage\"}")))
    try await rig.awaitEventConsumed(seqA + 1)

    // NOW the panel is covered; only then the stale reply completes.
    // The read task handle is the completion witness: its finish runs
    // the trailing decision synchronously, so awaiting it proves the
    // decision happened before the count assertion.
    let readTask = try #require(rig.model.workerRowReadTask(sessionId: SID, taskId: target))
    rig.model.setWorkerPanelExposed(sessionId: SID, owner: "panel-owner", exposed: false)
    conn.ungate()
    _ = try? await readTask.value
    #expect(rig.rowCalls.count == 1, "no trailing read may fire while covered")

    rig.model.setWorkerPanelExposed(sessionId: SID, owner: "panel-owner", exposed: true)
    try #require(await awaitPublished("trailing refresh caught up", rig.model.workerWindowRowsPublisher) { _ in
        rig.model.workerRow(sessionId: SID, taskId: target)?.status == "completed"
    })
    #expect(rig.rowCalls.count == 2, "exactly the original read plus the replayed trailing")
    #expect(rig.rowCalls.last?.ids == [target])
    #expect(rig.model.workerRow(sessionId: SID, taskId: target)?.result == "finished behind coverage")
}

@MainActor
@Test func windowInstallBatchesRowPublication() async throws {
    // The leading 30 rows of one window write the published dictionary
    // ONCE, not per row: subscription emission counting proves the batch.
    let rig = try WorkerWindowRig(count: 35)
    try await rig.connect()
    let emissions = UnsafeBox(0)
    let cancellable = rig.model.workerWindowRowsPublisher.sink { _ in
        emissions.set(emissions.value + 1)
    }
    defer { cancellable.cancel() }
    // The subscription itself replays the current value exactly once.
    #expect(emissions.value == 1)
    await rig.enter()
    #expect(rig.model.workerWindowOrder(sessionId: SID).count == 35)
    try rig.expectLoadedRows(upTo: 30)
    #expect(emissions.value == 2,
            "one window install is one published write, got \(emissions.value)")
}

@MainActor
@Test func reentryDuringInFlightWindowReadsFreshPass() async throws {
    // Hide mid-entry: the voided window must never block the re-entry —
    // the re-entered panel dispatches its OWN fresh pass instead of
    // joining a completion the generation already invalidated.
    let rig = try WorkerWindowRig(count: 5)
    try await rig.connect()
    let conn = rig.harness.factory.connection(0)
    conn.gate("reply/worker/window/30")
    defer { conn.ungate() }

    rig.model.claimWorkerPanelSurface(sessionId: SID, owner: "panel-owner")
    let firstEntry = Task { await rig.model.loadWorkersPanel(sessionId: SID) }
    let cursor = rig.harness.log.cursor()
    _ = try #require(await rig.harness.log.nextBounded(after: cursor, timeout: 2) {
        $0.method == "reply/worker/window/30" && $0.stage == "parked"
    }, "the first entry window reply never parked")

    // Hide while the window is parked, then re-enter before releasing it:
    // the re-entry must dispatch its own window immediately.
    rig.model.endWorkerPanelSurface(sessionId: SID, owner: "panel-owner")
    rig.model.claimWorkerPanelSurface(sessionId: SID, owner: "panel-owner")
    let reentry = Task { await rig.model.loadWorkersPanel(sessionId: SID) }
    let secondCursor = rig.harness.log.cursor()
    _ = try #require(await rig.harness.log.nextBounded(after: secondCursor, timeout: 2) {
        $0.method == "reply/worker/window/30" && $0.stage == "parked"
    }, "the re-entry never dispatched its own fresh window")

    conn.ungate()
    await firstEntry.value
    await reentry.value
    #expect(rig.windowCalls.count == 2, "entry plus re-entry are two windows")
    #expect(rig.model.workerWindowOrder(sessionId: SID) == rig.ids)
    try rig.expectLoadedRows(upTo: 5)
}

@MainActor
@Test func pullRefreshFencesInFlightPageBatch() async throws {
    let rig = try WorkerWindowRig(count: 61)
    try await rig.connect()
    await rig.enter()
    let ids = rig.ids

    let conn = rig.harness.factory.connection(0)
    conn.gate("worker/rows")
    var gated = true
    defer { if gated { conn.ungate("worker/rows") } }

    // Park the first pagination batch.
    let cursor = rig.harness.log.cursor()
    let page = Task { await rig.model.loadMoreWorkerRows(sessionId: SID) }
    _ = try #require(await rig.harness.log.nextBounded(after: cursor, timeout: 2) {
        $0.method == "worker/rows" && $0.stage == "parked"
    }, "the page batch never parked")

    // Pull-to-refresh supersedes the batch's pagination pass: the new
    // window installs, and the parked batch must write nothing when it
    // finally lands.
    await rig.model.loadWorkersPanel(sessionId: SID, force: true)
    #expect(rig.windowCalls.count == 2)
    try rig.expectLoadedRows(upTo: 30)

    conn.ungate("worker/rows")
    gated = false
    await page.value
    #expect(rig.rowCalls.count == 1, "the parked batch reached the route exactly once")
    #expect(rig.model.workerRow(sessionId: SID, taskId: ids[30]) == nil,
            "a batch fenced by the newer pass must not install")
    #expect(rig.model.workerRow(sessionId: SID, taskId: ids[45]) == nil)

    // The pass still pages correctly afterwards: the next manual batch
    // bills exactly rows 30..<60 again.
    await rig.model.loadMoreWorkerRows(sessionId: SID)
    #expect(rig.rowCalls.count == 2)
    #expect(rig.rowCalls.last?.ids == Array(ids[30..<60]))
    try rig.expectLoadedRows(upTo: 60)
}


// MARK: - Codex review round 3: seven blocker regressions

@MainActor
@Test func fiftyOneLifecycleUpdatesChunkIntoTwoBatches() async throws {
    // 51 distinct lifecycle updates during the cold window: the trailing
    // refresh must chunk into 50 + 1 — the 51st update is never silently
    // truncated away.
    let rig = try WorkerWindowRig(count: 51)
    try await rig.connect()
    let conn = rig.harness.factory.connection(0)
    conn.gate("reply/worker/window/30")
    defer { conn.ungate() }

    rig.model.claimWorkerPanelSurface(sessionId: SID, owner: "panel-owner")
    let entry = Task { await rig.model.loadWorkersPanel(sessionId: SID) }
    let cursor = rig.harness.log.cursor()
    _ = try #require(await rig.harness.log.nextBounded(after: cursor, timeout: 2) {
        $0.method == "reply/worker/window/30" && $0.stage == "parked"
    }, "the entry window reply never parked")

    let ids = rig.ids
    var rows = rig.dataset.value
    for index in rows.indices {
        guard case var .object(row) = rows[index] else { continue }
        row["status"] = .string("completed")
        row["result"] = .string("storm result \(index)")
        rows[index] = .object(row)
    }
    rig.dataset.set(rows)
    var seq = SNAPSEQ
    for taskId in ids {
        seq += 1
        conn.emit(.sessionEvent(sessionEvent(
            "worker/finished", seq: seq,
            payload: "\"taskId\":\"\(taskId)\"")))
    }
    try #require(await awaitPublished("storm consumed", rig.model.$engines) {
        ($0[SID]?.seq ?? 0) >= seq
    })

    conn.ungate()
    await entry.value
    // The causal settle: the trailing batches finish only when the LAST
    // chunk's task — task-000051, never inside the first 50-id batch —
    // installs its fresh body. Trace counts before this point are
    // meaningless because the batch tasks themselves are asynchronous.
    try #require(await awaitPublished("last-chunk task landed", rig.model.workerWindowRowsPublisher) { _ in
        rig.model.workerRow(sessionId: SID, taskId: "task-000051")?.result == "storm result 0"
    }, "the final chunk's task never landed its fresh result")
    try #require(await awaitPublished("first-chunk task landed", rig.model.workerWindowRowsPublisher) { _ in
        rig.model.workerRow(sessionId: SID, taskId: "task-000001")?.result == "storm result 50"
    }, "the 50-id batch never landed its fresh results")
    let trailingCalls = rig.rowCalls.filter { $0.method == "worker/rows" }
    #expect(trailingCalls.count == 2,
            "51 targets must chunk into exactly two batches, got \(trailingCalls.count)")
    #expect(trailingCalls.map(\.ids.count).sorted() == [1, 50],
            "the chunks are one 50-id batch plus one final single")
    let covered = Set(trailingCalls.flatMap(\.ids))
    #expect(covered == Set(ids), "every single one of the 51 ids is billed")
    // Every one of the 51 rows carries its OWN fresh result — settling
    // on one batch member must never stand in for the whole storm.
    for index in rows.indices {
        let id = try #require(rows[index]["taskId"]?.string)
        #expect(rig.model.workerRow(sessionId: SID, taskId: id)?.result
            == "storm result \(index)", "row \(index) never updated")
    }
}

@MainActor
@Test func occludedReexposureReplayChunksBeyondFifty() async throws {
    // The same storm fully occluded: obligations accumulate, and the
    // re-exposure replay chunks them into 50 + 1 as well.
    let rig = try WorkerWindowRig(count: 51)
    try await rig.connect()
    await rig.enter()
    let ids = rig.ids
    let readsAtEntry = rig.rowCalls.count

    rig.model.setWorkerPanelExposed(sessionId: SID, owner: "panel-owner", exposed: false)
    var rows = rig.dataset.value
    for index in rows.indices {
        guard case var .object(row) = rows[index] else { continue }
        row["status"] = .string("completed")
        row["result"] = .string("covered result \(index)")
        rows[index] = .object(row)
    }
    rig.dataset.set(rows)
    let conn = rig.harness.factory.connection(0)
    var seq = rig.model.engines[SID]?.seq ?? SNAPSEQ
    for taskId in ids {
        seq += 1
        conn.emit(.sessionEvent(sessionEvent(
            "worker/finished", seq: seq,
            payload: "\"taskId\":\"\(taskId)\"")))
    }
    try #require(await awaitPublished("covered storm consumed", rig.model.$engines) {
        ($0[SID]?.seq ?? 0) >= seq
    })
    #expect(rig.rowCalls.count == readsAtEntry, "nothing reads while covered")

    rig.model.setWorkerPanelExposed(sessionId: SID, owner: "panel-owner", exposed: true)
    try #require(await awaitPublished("replayed last-chunk task landed", rig.model.workerWindowRowsPublisher) { _ in
        rig.model.workerRow(sessionId: SID, taskId: "task-000051")?.result == "covered result 0"
    }, "the occluded replay never billed the final chunk's task")
    try #require(await awaitPublished("replayed first-chunk task landed", rig.model.workerWindowRowsPublisher) { _ in
        rig.model.workerRow(sessionId: SID, taskId: "task-000001")?.result == "covered result 50"
    }, "the occluded replay's 50-id batch never landed")
    let replay = Array(rig.rowCalls.dropFirst(readsAtEntry))
    #expect(replay.count == 2, "the replay must chunk into exactly two batches")
    #expect(replay.map(\.ids.count).sorted() == [1, 50],
            "the chunks are one 50-id batch plus one final single")
    #expect(Set(replay.flatMap(\.ids)) == Set(ids))
    for index in rows.indices {
        let id = try #require(rows[index]["taskId"]?.string)
        #expect(rig.model.workerRow(sessionId: SID, taskId: id)?.result
            == "covered result \(index)", "row \(index) never updated")
    }
}

@MainActor
@Test func coveredColdOpenStillOwesEntryWindowAfterQueued() async throws {
    // Server starts with 4 tasks. The panel opens COVERED; a queued event
    // head-inserts one optimistic task and creates a local ordering stub.
    // Re-exposure must still send the real entry window — the pre-existing
    // four tasks are never silently lost.
    let rig = try WorkerWindowRig(count: 4)
    try await rig.connect()
    let conn = rig.harness.factory.connection(0)
    let ids = rig.ids

    rig.model.claimWorkerPanelSurface(sessionId: SID, owner: "panel-owner")
    rig.model.setWorkerPanelExposed(sessionId: SID, owner: "panel-owner", exposed: false)

    // The new task joins the SERVER dataset first — the eventual window
    // scan positions it at the true head.
    guard case var .object(object) = rig.dataset.value[0] else { throw KernelError.invalidResponse }
    object["taskId"] = .string("task-999999")
    object["createdAtMs"] = .number(1_765_000_000_000)
    object["updatedAtMs"] = .number(1_765_000_000_001)
    rig.dataset.set([.object(object)] + rig.dataset.value)

    let seq = rig.emitLifecycle("worker/queued", taskId: "task-999999")
    try await rig.awaitEventConsumed(seq)
    #expect(rig.windowCalls.isEmpty, "a covered panel reads nothing")
    #expect(rig.rowCalls.isEmpty)

    rig.model.setWorkerPanelExposed(sessionId: SID, owner: "panel-owner", exposed: true)
    try #require(await awaitPublished("entry window completed", rig.model.workerWindowOrdersPublisher) { _ in
        rig.model.workerWindowOrder(sessionId: SID).count == 5
    }, "the entry window never ran on re-exposure")
    #expect(rig.windowCalls.count == 1, "exactly one entry window after re-exposure")
    #expect(rig.windowCalls.first?.rows == 30)
    let order = rig.model.workerWindowOrder(sessionId: SID)
    #expect(order.first == "task-999999", "the queued task heads the authoritative window")
    for original in ids {
        #expect(order.contains(original), "pre-existing task \(original) must survive")
        #expect(rig.model.workerRow(sessionId: SID, taskId: original) != nil,
                "pre-existing task \(original) needs its body")
    }
}

@MainActor
@Test func reconcileSurvivesOcclusionRaces() async throws {
    // Race A: the refresh window is in flight when the undo arrives; the
    // reconcile must NOT be swallowed by an occlusion overlapping the
    // joined window — the removed task never resurrects.
    let rig = try WorkerWindowRig(count: 5)
    try await rig.connect()
    await rig.enter()
    let conn = rig.harness.factory.connection(0)
    let ids = rig.ids
    let removed = try #require(ids[2])
    let survivor = try #require(ids[1])

    conn.gate("reply/worker/window/30")
    let refresh = Task { await rig.model.loadWorkersPanel(sessionId: SID, force: true) }
    let cursor = rig.harness.log.cursor()
    _ = try #require(await rig.harness.log.nextBounded(after: cursor, timeout: 2) {
        $0.method == "reply/worker/window/30" && $0.stage == "parked"
    }, "the refresh reply never parked")

    // The undo lands while the refresh is in flight, and its ingestion —
    // the reconcile demand itself — is causally proven BEFORE coverage
    // begins. Only then does occlusion overlap the in-flight window.
    rig.dataset.set(rig.dataset.value.filter { $0["taskId"]?.string != removed })
    let undoSeqA = (rig.model.engines[SID]?.seq ?? SNAPSEQ) + 1
    conn.emit(.sessionEvent(sessionEvent(
        "turn/undone", seq: undoSeqA,
        payload: "\"messageIds\":{\"from\":1,\"to\":2}")))
    try await rig.awaitEventConsumed(undoSeqA)
    rig.model.setWorkerPanelExposed(sessionId: SID, owner: "panel-owner", exposed: false)
    conn.ungate()
    await refresh.value
    rig.model.setWorkerPanelExposed(sessionId: SID, owner: "panel-owner", exposed: true)

    try #require(await awaitPublished("removal reconciled", rig.model.workerWindowOrdersPublisher) { _ in
        !rig.model.workerWindowOrder(sessionId: SID).contains(removed)
    }, "the undo was swallowed by the occlusion race — the task resurrected")
    #expect(rig.windowCalls.contains { $0.rows == 0 },
            "the membership check must eventually run")
    #expect(rig.model.workerRow(sessionId: SID, taskId: removed) == nil)

    // Race B: the reconcile's zero-row window itself is in flight when
    // coverage begins — no worker/rows may fire while covered, and the
    // re-exposure replay picks the obligation up. Two surviving rows are
    // registered visible so the reconcile genuinely owes point reads.
    let visibleSurvivors = Set([try #require(ids[0]), try #require(ids[3])])
    rig.model.setVisibleWorkerRows(sessionId: SID, owner: "panel-owner", ids: visibleSurvivors)
    let readsBefore = rig.rowCalls.count
    conn.gate("reply/worker/window/0")
    defer { conn.ungate() }
    rig.dataset.set(rig.dataset.value.filter { $0["taskId"]?.string != survivor })
    let undoSeq = (rig.model.engines[SID]?.seq ?? SNAPSEQ) + 1
    conn.emit(.sessionEvent(sessionEvent(
        "turn/undone", seq: undoSeq,
        payload: "\"messageIds\":{\"from\":1,\"to\":2}")))
    try await rig.awaitEventConsumed(undoSeq)
    _ = try #require(await rig.harness.log.nextBounded(after: cursor, timeout: 2) {
        $0.method == "reply/worker/window/0" && $0.stage == "parked"
    }, "the reconcile zero-row window never parked")
    // The service loop itself is the settle witness: capturing it before
    // the release and joining it after proves the ENTIRE round — window
    // completion, target computation and the divert-or-read decision —
    // ran to its end. A missing coverage guard fires the reads inside
    // this same round, so the count assertion below can never pass
    // spuriously.
    let reconcileTask = try #require(rig.model.workerWindowReconcileTask(sessionId: SID),
                                     "the reconcile service never started")
    rig.model.setWorkerPanelExposed(sessionId: SID, owner: "panel-owner", exposed: false)
    conn.ungate()
    await reconcileTask.value
    #expect(!rig.model.workerWindowOrder(sessionId: SID).contains(survivor),
            "the covered reconcile never completed its membership eviction")
    #expect(rig.rowCalls.count == readsBefore,
            "no worker/rows may fire while the panel is covered")
    for member in visibleSurvivors {
        #expect(!rig.model.workerWindowReadCovers(sessionId: SID, taskId: member),
                "\(member) must not be covered by any in-flight read while occluded")
    }

    rig.model.setWorkerPanelExposed(sessionId: SID, owner: "panel-owner", exposed: true)
    try #require(await awaitPublished("replay fired", rig.model.workerWindowRowsPublisher) { _ in
        rig.rowCalls.count > readsBefore
    }, "the re-exposure replay never billed the survivors")
    #expect(rig.rowCalls.count == readsBefore + 1,
            "exactly one batched replay read, got \(rig.rowCalls.count - readsBefore)")
    #expect(Set(rig.rowCalls.last?.ids ?? []) == visibleSurvivors,
            "the replay reads exactly the still-member visible rows")
    #expect(rig.rowCalls.last?.ids.contains(survivor) == false,
            "the evicted member is never re-read")
}

@MainActor
@Test func reentryEvictsStaleTailRowsBeyondWindowPrefix() async throws {
    // 32 rows: the entry window carries 30, one load-more reads rows
    // 31-32. The surface closes, row 31 completes, and the re-entry
    // window rows:30 cannot carry it — the stale tail must return to
    // placeholder state and re-read fresh on demand.
    let rig = try WorkerWindowRig(count: 32)
    try await rig.connect()
    await rig.enter()
    let ids = rig.ids
    #expect(rig.model.workerRow(sessionId: SID, taskId: ids[30]) == nil,
            "row 31 is beyond the entry window")
    await rig.model.loadMoreWorkerRows(sessionId: SID)
    #expect(rig.model.workerRow(sessionId: SID, taskId: ids[30]) != nil)
    #expect(rig.model.workerRow(sessionId: SID, taskId: ids[31]) != nil)

    rig.model.endWorkerPanelSurface(sessionId: SID, owner: "panel-owner")

    // Row 31 completes while the panel is gone entirely.
    let conn = rig.harness.factory.connection(0)
    var rows = rig.dataset.value
    guard case var .object(row31) = rows[30] else { throw KernelError.invalidResponse }
    row31["status"] = .string("completed")
    row31["result"] = .string("row31 fresh completion")
    rows[30] = .object(row31)
    rig.dataset.set(rows)
    let seq = rig.emitLifecycle("worker/finished", taskId: ids[30],
                                extraPayload: "\"resultPreview\":\"row31 fresh completion\"")
    try await rig.awaitEventConsumed(seq)

    // Re-entry: the authoritative window carries only the first 30 rows.
    await rig.enter()
    #expect(rig.model.workerRow(sessionId: SID, taskId: ids[30]) == nil,
            "the stale tail row must not survive the new pass's window")
    #expect(rig.model.workerRow(sessionId: SID, taskId: ids[31]) == nil)
    #expect(rig.model.workerWindowOrder(sessionId: SID).count == 32,
            "membership is intact — only the cached bodies reset")

    // Loading again re-reads the tail against the CURRENT server truth.
    await rig.model.loadMoreWorkerRows(sessionId: SID)
    let reloaded = try #require(rig.model.workerRow(sessionId: SID, taskId: ids[30]),
                                "row 31 never re-read after the new pass")
    #expect(reloaded.status == "completed")
    #expect(reloaded.result == "row31 fresh completion")
}

@MainActor
@Test func sameMillisecondQueuedCorrectsPositionAfterPointRead() async throws {
    // Server ordering ties on createdAtMs break by taskId DESC: when the
    // same-millisecond task-000001 arrives optimistic at the head above
    // task-000002, the targeted read's real timestamp must correct the
    // position — window-confirmed rows never move.
    let rig = try WorkerWindowRig(count: 1, sameMillisecond: true)
    try await rig.connect()
    // Rebuild the dataset: task-000002 only, at millisecond T.
    guard case var .object(base) = rig.dataset.value[0] else { throw KernelError.invalidResponse }
    base["taskId"] = .string("task-000002")
    base["createdAtMs"] = .number(1_764_000_001_000)
    base["updatedAtMs"] = .number(1_764_000_001_007)
    rig.dataset.set([.object(base)])
    await rig.enter()
    #expect(rig.model.workerWindowOrder(sessionId: SID) == ["task-000002"])

    // Same-millisecond birth of the lexically SMALLER id: the server
    // orders it AFTER task-000002, but the optimistic insert lands at
    // the head first. The point-read reply is parked, so the transient
    // head assertion is provably pre-correction — never racy.
    let conn = rig.harness.factory.connection(0)
    conn.gate("reply/worker/rows")
    defer { conn.ungate() }
    guard case var .object(newborn) = rig.dataset.value[0] else { throw KernelError.invalidResponse }
    newborn["taskId"] = .string("task-000001")
    newborn["status"] = .string("running")
    newborn.removeValue(forKey: "result")
    rig.dataset.set([.object(newborn), .object(base)])
    let cursor = rig.harness.log.cursor()
    let seq = rig.emitLifecycle("worker/queued", taskId: "task-000001")
    try await rig.awaitEventConsumed(seq)
    _ = try #require(await rig.harness.log.nextBounded(after: cursor, timeout: 2) {
        $0.method == "reply/worker/rows" && $0.stage == "parked"
    }, "the point read reply never parked")
    #expect(rig.model.workerWindowOrder(sessionId: SID).first == "task-000001",
            "the optimistic head insertion is immediate")

    // The lifecycle point read installs the real createdAtMs; the
    // correction sinks the optimistic row behind its same-millisecond,
    // larger-id sibling — exactly the server's scan order.
    conn.ungate()
    try #require(await awaitPublished("position corrected", rig.model.workerWindowOrdersPublisher) { _ in
        rig.model.workerWindowOrder(sessionId: SID) == ["task-000002", "task-000001"]
    }, "the same-millisecond tie never resolved to (createdAtMs desc, taskId desc)")
}

@MainActor
@Test func pullRefreshPastZeroRowWindowActuallySendsFullWindow() async throws {
    // A reconcile zero-row window in flight must not absorb a pull
    // refresh: after joining it, the refresh issues its own rows:30
    // window — the pull is never silently satisfied by a membership
    // check that carries no rows.
    let rig = try WorkerWindowRig(count: 4)
    try await rig.connect()
    await rig.enter()
    let conn = rig.harness.factory.connection(0)
    let ids = rig.ids
    let removed = try #require(ids[1])
    #expect(rig.windowCalls.count == 1)

    conn.gate("reply/worker/window/0")
    rig.dataset.set(rig.dataset.value.filter { $0["taskId"]?.string != removed })
    let undoSeq = (rig.model.engines[SID]?.seq ?? SNAPSEQ) + 1
    conn.emit(.sessionEvent(sessionEvent(
        "turn/undone", seq: undoSeq,
        payload: "\"messageIds\":{\"from\":1,\"to\":2}")))
    // The reconcile dispatches its zero-row check; the reply parks.
    let cursor = rig.harness.log.cursor()
    _ = try #require(await rig.harness.log.nextBounded(after: cursor, timeout: 3) {
        $0.method == "reply/worker/window/0" && $0.stage == "parked"
    }, "the reconcile zero-row window never reached the wire")

    let pull = Task { await rig.model.loadWorkersPanel(sessionId: SID, force: true) }
    conn.ungate()
    await pull.value
    let windows = rig.windowCalls
    #expect(windows.count == 3, "entry + zero-row check + the pull's own window")
    #expect(windows.last?.rows == 30,
            "the pull must issue a content-bearing window, not settle for rows:0")
    #expect(!rig.model.workerWindowOrder(sessionId: SID).contains(removed))
}

@MainActor
@Test func windowErrorsNeverImplicitlyRetried() async throws {
    // A: a business error of the cold entry window shows and stays:
    // occlusion plus re-exposure never auto-retries — only the explicit
    // retry reads again.
    let rig = try WorkerWindowRig(count: 32)
    let failWindow = UnsafeBox(true)
    let failRows = UnsafeBox(false)
    rig.harness.factory.errorRoute = { method, _ in
        if failWindow.value && method == "worker/window" {
            return rpcError(message: "window original failure", dataCode: "TEST_WINDOW")
        }
        if failRows.value && method == "worker/rows" {
            return rpcError(message: "rows original failure", dataCode: "TEST_ROWS")
        }
        return nil
    }
    try await rig.connect()
    let conn = rig.harness.factory.connection(0)

    rig.model.claimWorkerPanelSurface(sessionId: SID, owner: "panel-owner")
    await rig.model.loadWorkersPanel(sessionId: SID)
    #expect(rig.model.panelErrors[SID]?["workers"]
        == "Workers 读取失败：window original failure", "the original error shows")
    // Failed requests never produce a route trace — the EventLog counts
    // every dispatch at send time, success or failure.
    #expect(rig.harness.log.count(of: "worker/window") == 1)

    rig.model.setWorkerPanelExposed(sessionId: SID, owner: "panel-owner", exposed: false)
    rig.model.setWorkerPanelExposed(sessionId: SID, owner: "panel-owner", exposed: true)
    // A noise roundtrip proves every enqueue of the re-exposure has been
    // processed: the absence of a second window is then a fact, not a
    // timing guess.
    let noiseSeq = (rig.model.engines[SID]?.seq ?? SNAPSEQ) + 1
    conn.emit(.sessionEvent(sessionEvent(
        "message/completed", seq: noiseSeq,
        payload: "\"messageId\":\"noise:auto\",\"turnId\":\"run:noise\",\"kind\":\"answer\",\"text\":\"n\",\"sourceMessageId\":901")))
    try #require(await awaitPublished("noise consumed", rig.model.$engines) {
        ($0[SID]?.seq ?? 0) >= noiseSeq
    })
    #expect(rig.harness.log.count(of: "worker/window") == 1,
            "re-exposure must never implicitly retry the failed window")
    #expect(rig.model.panelErrors[SID]?["workers"] != nil, "the error still shows")

    failWindow.set(false)
    await rig.model.retryWorkersPanelRead(sessionId: SID)
    #expect(rig.harness.log.count(of: "worker/window") == 2,
            "only the explicit retry reads again")
    #expect(rig.model.panelErrors[SID]?["workers"] == nil)
    #expect(rig.model.workerWindowOrder(sessionId: SID).count == 32)

    // B: a pagination failure survives a same-membership zero-row
    // window — the reconcile success must not erase the original error
    // and its retry.
    let ids = rig.ids
    failRows.set(true)
    await rig.model.loadMoreWorkerRows(sessionId: SID)
    #expect(rig.model.panelErrors[SID]?["workers"]
        == "Workers 分页读取失败：rows original failure", "the pagination error shows")

    // The undo targets a task the server never had — membership is
    // unchanged, so the zero-row window confirms exactly the same set.
    conn.emit(.sessionEvent(sessionEvent(
        "turn/undone", seq: (rig.model.engines[SID]?.seq ?? SNAPSEQ) + 1,
        payload: "\"messageIds\":{\"from\":1,\"to\":2}")))
    try #require(await awaitPublished("reconcile zero-row completed", rig.model.$panelLoading) {
        !($0[SID]?.contains("workers") ?? false) && rig.windowCalls.contains { $0.rows == 0 }
    }, "the reconcile zero-row window never completed")
    #expect(rig.model.panelErrors[SID]?["workers"]
        == "Workers 分页读取失败：rows original failure",
            "the unresolved pagination error must survive the membership check")

    failRows.set(false)
    await rig.model.retryWorkersPanelRead(sessionId: SID)
    #expect(rig.model.panelErrors[SID]?["workers"] == nil,
            "the explicit retry resolves the original error")
    #expect(rig.model.workerWindowOrder(sessionId: SID).count == 32)
    _ = ids
}


// MARK: - Codex review round 4: four minimal-fix regressions

@MainActor
@Test func coveredReentryStillOwesFreshEntryWindow() async throws {
    // The pass dies with the surface: closing the panel and re-mounting
    // it COVERED must not borrow the dead pass's accepted-window mark —
    // the re-exposure owes a full entry window, which also reflects the
    // server-side deletion that happened while nobody was looking.
    let rig = try WorkerWindowRig(count: 4)
    try await rig.connect()
    await rig.enter()
    let ids = rig.ids
    let removed = try #require(ids[2])
    #expect(rig.windowCalls.count == 1)

    // Close the panel entirely; the server deletes one task meanwhile.
    rig.model.endWorkerPanelSurface(sessionId: SID, owner: "panel-owner")
    rig.dataset.set(rig.dataset.value.filter { $0["taskId"]?.string != removed })

    // Re-mount already covered: no read may fire.
    rig.model.claimWorkerPanelSurface(sessionId: SID, owner: "panel-owner")
    rig.model.setWorkerPanelExposed(sessionId: SID, owner: "panel-owner", exposed: false)
    await rig.model.loadWorkersPanel(sessionId: SID)
    #expect(rig.windowCalls.count == 1, "a covered cold open reads nothing")

    // Re-exposure is the first genuine exposure of the NEW pass: exactly
    // one fresh entry window, and the deletion is already in it.
    rig.model.setWorkerPanelExposed(sessionId: SID, owner: "panel-owner", exposed: true)
    try #require(await awaitPublished("fresh entry window installed", rig.model.workerWindowOrdersPublisher) { _ in
        rig.model.workerWindowOrder(sessionId: SID).count == 3
    }, "the re-exposure never fired the fresh entry window")
    #expect(rig.windowCalls.count == 2, "exactly one new entry window")
    #expect(rig.windowCalls.last?.rows == 30)
    #expect(!rig.model.workerWindowOrder(sessionId: SID).contains(removed),
            "the server-side deletion is reflected")
    #expect(rig.model.workerRow(sessionId: SID, taskId: removed) == nil)
}

@MainActor
@Test func coveredColdOpenQueuedCoversPendingWithoutDuplicateRead() async throws {
    // The queued task's occluded read obligation is exactly what the
    // entry window's own scan already bills: when the window carries the
    // task and no event postdates the dispatch, the replay must not
    // duplicate the point read.
    let rig = try WorkerWindowRig(count: 4)
    try await rig.connect()
    let conn = rig.harness.factory.connection(0)

    rig.model.claimWorkerPanelSurface(sessionId: SID, owner: "panel-owner")
    rig.model.setWorkerPanelExposed(sessionId: SID, owner: "panel-owner", exposed: false)

    guard case var .object(object) = rig.dataset.value[0] else { throw KernelError.invalidResponse }
    object["taskId"] = .string("task-999999")
    object["createdAtMs"] = .number(1_765_000_000_000)
    object["updatedAtMs"] = .number(1_765_000_000_001)
    rig.dataset.set([.object(object)] + rig.dataset.value)

    let seq = rig.emitLifecycle("worker/queued", taskId: "task-999999")
    try await rig.awaitEventConsumed(seq)
    #expect(rig.windowCalls.isEmpty)
    #expect(rig.rowCalls.isEmpty)

    rig.model.setWorkerPanelExposed(sessionId: SID, owner: "panel-owner", exposed: true)
    try #require(await awaitPublished("entry window installed", rig.model.workerWindowOrdersPublisher) { _ in
        rig.model.workerWindowOrder(sessionId: SID).count == 5
    }, "the entry window never ran")
    #expect(rig.windowCalls.count == 1)
    #expect(rig.windowCalls.first?.rows == 30)
    // A noise roundtrip proves every replay enqueue of the re-exposure
    // has been processed: the absence of any point read is then a fact.
    let noiseSeq = (rig.model.engines[SID]?.seq ?? SNAPSEQ) + 1
    conn.emit(.sessionEvent(sessionEvent(
        "message/completed", seq: noiseSeq,
        payload: "\"messageId\":\"noise:dup\",\"turnId\":\"run:noise\",\"kind\":\"answer\",\"text\":\"n\",\"sourceMessageId\":902")))
    try #require(await awaitPublished("noise consumed", rig.model.$engines) {
        ($0[SID]?.seq ?? 0) >= noiseSeq
    })
    #expect(rig.rowCalls.isEmpty,
            "the window-carried task must not be point-read again")
    #expect(rig.model.workerRow(sessionId: SID, taskId: "task-999999") != nil,
            "the body arrived with the window itself")
}

@MainActor
@Test func pullCancelledByPanelCloseDuringZeroRowWindow() async throws {
    // The pull joins the in-flight zero-row membership check; closing
    // the panel during the wait voids the demand — releasing the reply
    // must never fire a window(rows:30) for a dead surface.
    let rig = try WorkerWindowRig(count: 4)
    try await rig.connect()
    await rig.enter()
    let conn = rig.harness.factory.connection(0)
    let ids = rig.ids
    let removed = try #require(ids[1])
    #expect(rig.windowCalls.count == 1)

    conn.gate("reply/worker/window/0")
    defer { conn.ungate() }
    rig.dataset.set(rig.dataset.value.filter { $0["taskId"]?.string != removed })
    let undoSeq = (rig.model.engines[SID]?.seq ?? SNAPSEQ) + 1
    conn.emit(.sessionEvent(sessionEvent(
        "turn/undone", seq: undoSeq,
        payload: "\"messageIds\":{\"from\":1,\"to\":2}")))
    let cursor = rig.harness.log.cursor()
    _ = try #require(await rig.harness.log.nextBounded(after: cursor, timeout: 3) {
        $0.method == "reply/worker/window/0" && $0.stage == "parked"
    }, "the reconcile zero-row window never reached the wire")

    // The pull joins the parked zero-row read. Before the panel may
    // die, the join itself must be causal: the noise roundtrip is one
    // main-actor turnaround, so the pull task — enqueued first — has
    // begun and is provably suspended inside the in-flight wait.
    let pull = Task { await rig.model.loadWorkersPanel(sessionId: SID, force: true) }
    let joinSeq = (rig.model.engines[SID]?.seq ?? SNAPSEQ) + 1
    conn.emit(.sessionEvent(sessionEvent(
        "message/completed", seq: joinSeq,
        payload: "\"messageId\":\"noise:join\",\"turnId\":\"run:noise\",\"kind\":\"answer\",\"text\":\"n\",\"sourceMessageId\":904")))
    try #require(await awaitPublished("join proven", rig.model.$engines) {
        ($0[SID]?.seq ?? 0) >= joinSeq
    })
    rig.model.endWorkerPanelSurface(sessionId: SID, owner: "panel-owner")
    conn.ungate()
    await pull.value

    // A noise roundtrip proves every enqueue of the wake has been
    // processed: the absence of a second content window is then a fact.
    let noiseSeq = (rig.model.engines[SID]?.seq ?? SNAPSEQ) + 1
    conn.emit(.sessionEvent(sessionEvent(
        "message/completed", seq: noiseSeq,
        payload: "\"messageId\":\"noise:dead\",\"turnId\":\"run:noise\",\"kind\":\"answer\",\"text\":\"n\",\"sourceMessageId\":903")))
    try #require(await awaitPublished("noise consumed", rig.model.$engines) {
        ($0[SID]?.seq ?? 0) >= noiseSeq
    })
    // Cancelled requests never reach the route trace, so the regression
    // witness is the content-bearing window count itself: the entry
    // exactly once, the dead pull never — a resurrected pull would
    // appear here as a second rows:30 window.
    #expect(rig.windowCalls.filter { $0.rows == 30 }.count == 1,
            "exactly one content-bearing window ever — the dead pull must not fire")
}

@MainActor
@Test func sameMillisecondOptimisticSinksAcrossPlaceholderAfterPaging() async throws {
    // 31 rows: the same-millisecond task-000002 sits at the unread 31st
    // position — a placeholder barrier. The optimistic task-000001 sinks
    // past the loaded rows and stops at the barrier; only when paging
    // loads the barrier row does the correction finish, matching the
    // server's (createdAtMs desc, taskId desc) exactly.
    let rig = try WorkerWindowRig(count: 31)
    try await rig.connect()
    // Rebuild the dataset: 30 filler rows newer than T, then the
    // same-millisecond task-000002 at the 31st (unread) position.
    let tieMs = 1_764_000_001_000.0
    var rebuilt: [JSONValue] = []
    for (index, element) in rig.dataset.value.enumerated() {
        guard case var .object(row) = element else { throw KernelError.invalidResponse }
        if index == 30 {
            row["taskId"] = .string("task-000002")
            row["createdAtMs"] = .number(tieMs)
            row["updatedAtMs"] = .number(tieMs + 7)
        } else {
            row["taskId"] = .string(String(format: "task-%06d", 100 - index))
            row["createdAtMs"] = .number(tieMs + Double(31 - index) * 1000)
            row["updatedAtMs"] = .number(tieMs + Double(31 - index) * 1000 + 7)
        }
        rebuilt.append(.object(row))
    }
    let conn = rig.harness.factory.connection(0)
    conn.gate("reply/worker/rows")
    defer { conn.ungate() }
    rig.dataset.set(rebuilt)
    await rig.enter()
    #expect(rig.model.workerRow(sessionId: SID, taskId: "task-000002") == nil,
            "row 31 is beyond the entry window — a placeholder")

    // Same-millisecond birth of the lexically SMALLER id: optimistic at
    // the head, then the point read installs its real timestamp. The
    // reply is parked, so the transient head-insert state is asserted
    // while the correction provably cannot have run yet — never racy.
    guard case var .object(newborn) = rig.dataset.value[0] else { throw KernelError.invalidResponse }
    newborn["taskId"] = .string("task-000001")
    newborn["createdAtMs"] = .number(tieMs)
    newborn["updatedAtMs"] = .number(tieMs + 3)
    newborn["status"] = .string("running")
    newborn.removeValue(forKey: "result")
    rig.dataset.set([.object(newborn)] + rig.dataset.value)
    let cursor = rig.harness.log.cursor()
    let seq = rig.emitLifecycle("worker/queued", taskId: "task-000001")
    try await rig.awaitEventConsumed(seq)
    _ = try #require(await rig.harness.log.nextBounded(after: cursor, timeout: 2) {
        $0.method == "reply/worker/rows" && $0.stage == "parked"
    }, "the point read reply never parked")
    #expect(rig.model.workerWindowOrder(sessionId: SID).first == "task-000001",
            "the optimistic head insertion is immediate and transient")

    // The correction sinks the optimistic row past every loaded filler
    // and stops at the unread placeholder — never across the unknown.
    conn.ungate()
    try #require(await awaitPublished("sunk to the barrier", rig.model.workerWindowOrdersPublisher) { _ in
        let order = rig.model.workerWindowOrder(sessionId: SID)
        return order.firstIndex(of: "task-000001") == 30
            && order.firstIndex(of: "task-000002") == 31
    }, "the optimistic row never sank to the placeholder barrier")

    // Paging loads the 31st row: the barrier dissolves and the final
    // swap lands the exact server order.
    await rig.model.loadMoreWorkerRows(sessionId: SID)
    try #require(await awaitPublished("final order corrected", rig.model.workerWindowOrdersPublisher) { _ in
        let order = rig.model.workerWindowOrder(sessionId: SID)
        return order.firstIndex(of: "task-000002") == 30
            && order.firstIndex(of: "task-000001") == 31
    }, "the same-millisecond tie never resolved across the dissolved barrier")
    let order = rig.model.workerWindowOrder(sessionId: SID)
    #expect(order.count == 32)
    #expect(order.suffix(2) == ["task-000002", "task-000001"])
}


@MainActor
@Test func sameMillisecondConcurrentQueuedConvergesToServerOrder() async throws {
    // Five same-millisecond tasks queue in a scrambled order while the
    // panel is covered. One batched re-exposure read lands their bodies
    // together, and the order-independent correction must converge to
    // the server's exact (createdAtMs desc, taskId desc) regardless of
    // insertion order or batch composition.
    let rig = try WorkerWindowRig(count: 1, sameMillisecond: true)
    try await rig.connect()
    guard case var .object(base) = rig.dataset.value[0] else { throw KernelError.invalidResponse }
    base["taskId"] = .string("task-000001")
    base["createdAtMs"] = .number(1_000_000)
    base["updatedAtMs"] = .number(1_000_007)
    rig.dataset.set([.object(base)])
    await rig.enter()
    #expect(rig.model.workerWindowOrder(sessionId: SID) == ["task-000001"])

    rig.model.setWorkerPanelExposed(sessionId: SID, owner: "panel-owner", exposed: false)
    let tieMs = 1_764_000_001_000.0
    let conn = rig.harness.factory.connection(0)
    // Scrambled arrival order — the optimistic inserts land newest-first
    // reversed, and the correction owes the deterministic reordering.
    var serverRows = rig.dataset.value
    var seq = rig.model.engines[SID]?.seq ?? SNAPSEQ
    for suffix in [6, 2, 3, 4, 5] {
        let taskId = String(format: "task-%06d", suffix)
        guard case var .object(row) = rig.dataset.value[0] else { throw KernelError.invalidResponse }
        row["taskId"] = .string(taskId)
        row["createdAtMs"] = .number(tieMs)
        row["updatedAtMs"] = .number(tieMs + Double(suffix))
        row["status"] = .string("running")
        row.removeValue(forKey: "result")
        serverRows.insert(.object(row), at: 0)
        rig.dataset.set(serverRows)
        seq += 1
        conn.emit(.sessionEvent(sessionEvent(
            "worker/queued", seq: seq,
            payload: "\"taskId\":\"\(taskId)\"")))
    }
    try #require(await awaitPublished("all queued consumed", rig.model.$engines) {
        ($0[SID]?.seq ?? 0) >= seq
    })
    #expect(rig.rowCalls.isEmpty, "a covered panel reads nothing")

    rig.model.setWorkerPanelExposed(sessionId: SID, owner: "panel-owner", exposed: true)
    try #require(await awaitPublished("server order converged", rig.model.workerWindowOrdersPublisher) { _ in
        rig.model.workerWindowOrder(sessionId: SID)
            == ["task-000006", "task-000005", "task-000004",
                "task-000003", "task-000002", "task-000001"]
    }, "the same-millisecond arrivals never converged to the server order")
    // Exactly one batched replay read covered all five new tasks — the
    // convergence is correction, never a re-scan.
    #expect(rig.rowCalls.count == 1)
    #expect(Set(rig.rowCalls.first?.ids ?? []) == Set(
        ["task-000006", "task-000005", "task-000004", "task-000003", "task-000002"]))
    #expect(rig.windowCalls.count == 1, "no membership check was owed")
}

}

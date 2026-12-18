import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

/// Delegation-card summary projection: visibility-diff demand bookkeeping
/// through the REAL AppModel entry points. No sleeps, no polling, no manual
/// continuations — every assertion follows a synchronous call or a
/// causally-complete published state.
@Suite("worker card summaries")
@MainActor
struct WorkerCardSummariesTests {

    // MARK: reusable boot/mount helpers

    private func boot(_ harness: (model: AppModel, store: MemorySecretStore,
                                factory: ConnectionFactory, log: EventLog)) async throws {
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let session = try #require(harness.model.sessions[PK]?.first)
        await harness.model.view(session: session, projectKey: PK)
        await expectPublished("attached", harness.model.$engines) { $0[SID] != nil }
    }

    private func mountController(_ harness: (model: AppModel, store: MemorySecretStore,
                                             factory: ConnectionFactory, log: EventLog)) -> ChatScrollController {
        let controller = ChatScrollController()
        controller.model = harness.model
        controller.sessionId = SID
        controller.installInputValidator()
        return controller
    }

    // MARK: the test

    @Test func firstVisibilityEntryRegistersExactlyOneDemand() async throws {
        let harness = makeHarness()

        // Real fixture row selection.
        let rows = try fixture([Wire.WorkerRow].self, "worker-rows.json")
        let row = try #require(rows.first { $0.taskId == "task-fixture-a" })

        // Pre-encode the single-row response outside the nonthrowing route.
        let rowPayload = try JSONValue(encoding: [row])

        // Route: serve exactly one worker/rows request for [row.taskId];
        // everything else delegates to the fixture defaults.
        let defaults = fixtureRoutes()
        harness.factory.route = { method, params in
            if method == "worker/rows",
               let params,
               let decoded = try? params.decode(Wire.WorkerRowsParams.self),
               decoded.taskIds == [row.taskId] {
                return rowPayload
            }
            return defaults(method, params)
        }

        // Real grant + view + engine through the shared boot path.
        try await boot(harness)

        // Real controller, real validator, real visibility surface.
        let controller = mountController(harness)
        _ = controller

        // Cold report before any demand: zero rows, zero list traffic.
        _ = harness.model.syncTranscriptVisibility(sessionId: SID, visible: false)
        #expect(harness.log.count(of: "worker/rows") == 0)
        #expect(harness.log.count(of: "worker/list") == 0)

        // First real visibility entry: exactly one demand.
        _ = harness.model.syncTranscriptVisibility(sessionId: SID, visible: true)
        harness.model.workerCardsApplyVisibility(
            sessionId: SID,
            token: controller.validatorToken,
            pairs: [("row-a", row.taskId)])

        let summary = harness.model.workerCards.summary(sessionId: SID, taskId: row.taskId)
        let loaded = await awaitPublished("summary loaded", summary.$phase) {
            $0 == .loaded
        }
        #expect(loaded)

        // Repeat the same visibility entry — the unbroken subscription
        // must not cost another RPC.
        _ = harness.model.syncTranscriptVisibility(sessionId: SID, visible: true)
        harness.model.workerCardsApplyVisibility(
            sessionId: SID,
            token: controller.validatorToken,
            pairs: [("row-a", row.taskId)])

        #expect(harness.log.count(of: "worker/rows") == 1)

        // Projected fields come from the REAL fixture, not a synthetic row.
        #expect(summary.profile == row.profile)
        #expect(summary.status == row.status)
        #expect(summary.createdAtMs == row.createdAtMs)
    }
}

extension WorkerCardSummariesTests {

    @Test func withdrawalOnlyAfterLastRowOfTaskLeaves() async throws {
        let harness = makeHarness()
        let rows = try fixture([Wire.WorkerRow].self, "worker-rows.json")
        let row = try #require(rows.first { $0.taskId == "task-fixture-a" })
        let rowPayload = try JSONValue(encoding: [row])

        let defaults = fixtureRoutes()
        harness.factory.route = { method, params in
            if method == "worker/rows",
               let params,
               let decoded = try? params.decode(Wire.WorkerRowsParams.self),
               decoded.taskIds == [row.taskId] {
                return rowPayload
            }
            return defaults(method, params)
        }

        try await boot(harness)
        let controller = mountController(harness)
        controller.liveVisible = true
        controller.workerTaskByRowKey["row-a-first"] = row.taskId
        controller.workerTaskByRowKey["row-a-last"] = row.taskId

        _ = harness.model.syncTranscriptVisibility(sessionId: SID, visible: true)

        let geometry = ChatScrollController.Geometry(
            offset: 0,
            viewportHeight: 120,
            documentHeight: 120,
            maxOffset: 0
        )
        controller.workerVisibilityApply(
            geometry: geometry,
            frames: [
                "row-a-first": ChatScrollController.RowMeasurement(minY: 0, maxY: 60),
                "row-a-last": ChatScrollController.RowMeasurement(minY: 60, maxY: 120)
            ]
        )

        let summary = harness.model.workerCards.summary(sessionId: SID, taskId: row.taskId)
        #expect(await awaitPublished("initial row load", summary.$phase) { $0 == .loaded })
        #expect(harness.log.count(of: "worker/rows") == 1)

        // Removing one of two rows leaves visible demand intact. The lifecycle
        // pass therefore must not withdraw or refetch the still-mounted task.
        controller.workerVisibilityApply(
            geometry: geometry,
            frames: [
                "row-a-last": ChatScrollController.RowMeasurement(minY: 60, maxY: 120)
            ]
        )
        #expect(harness.log.count(of: "worker/rows") == 1)
        #expect(summary.phase == .loaded)

        // Removing the final row ends occupancy. The lifecycle pass may mark
        // the summary stale, but withdrawal alone must not issue row traffic.
        controller.workerVisibilityApply(geometry: geometry, frames: [:])
        harness.model.workerCardsLifecycle(sessionId: SID, taskId: row.taskId)
        #expect(harness.log.count(of: "worker/rows") == 1)

        // Reentry installs fresh visible demand and fetches the row again.
        controller.workerVisibilityApply(
            geometry: geometry,
            frames: [
                "row-a-first": ChatScrollController.RowMeasurement(minY: 0, maxY: 60)
            ]
        )
        #expect(await awaitPublished("row reload after reentry", summary.$phase) { $0 == .loaded })
        #expect(harness.log.count(of: "worker/rows") == 2)
        #expect(summary.profile == row.profile)
        #expect(summary.status == row.status)
        #expect(summary.createdAtMs == row.createdAtMs)
    }

    @Test func sameBatchReentryRejectsOldAnswer() async throws {
        let harness = makeHarness()
        let rows = try fixture([Wire.WorkerRow].self, "worker-rows.json")
        let rowA = try #require(rows.first { $0.taskId == "task-fixture-a" })
        let rowB = try #require(rows.first { $0.taskId == "task-fixture-b" })
        let payloadA = try JSONValue(encoding: [rowA])
        let payloadB = try JSONValue(encoding: [rowB])
        let completions = UnsafeBox<[[String]]>([])
        let defaults = fixtureRoutes()
        harness.factory.route = { method, params in
            guard method == "worker/rows" else { return defaults(method, params) }
            guard let decoded = try? params?.decode(Wire.WorkerRowsParams.self),
                  decoded.sessionId == SID else { return nil }
            let taskIds = decoded.taskIds
            if taskIds == [rowA.taskId] {
                completions.set(completions.value + [taskIds])
                return payloadA
            }
            if Set(taskIds) == [rowA.taskId, rowB.taskId], taskIds.count == 2 {
                completions.set(completions.value + [taskIds])
                return payloadB
            }
            return nil
        }

        try await boot(harness)
        let controller = mountController(harness)
        controller.liveVisible = true
        let ownerA1 = NSObject()
        let ownerA2 = NSObject()
        let ownerB = NSObject()
        controller.workerVisibilityRegister(key: "batch-a1", taskId: rowA.taskId, owner: ownerA1)
        controller.workerVisibilityRegister(key: "batch-a2", taskId: rowA.taskId, owner: ownerA2)
        controller.workerVisibilityRegister(key: "batch-b", taskId: rowB.taskId, owner: ownerB)
        _ = harness.model.syncTranscriptVisibility(sessionId: SID, visible: true)

        let geometry = ChatScrollController.Geometry(
            offset: 0, viewportHeight: 180, documentHeight: 360, maxOffset: 180)
        let frameA1 = ChatScrollController.RowMeasurement(minY: 0, maxY: 60)
        let frameA2 = ChatScrollController.RowMeasurement(minY: 60, maxY: 120)
        let frameB = ChatScrollController.RowMeasurement(minY: 120, maxY: 180)
        let allFrames: [String: ChatScrollController.RowMeasurement] = [
            "batch-a1": frameA1,
            "batch-a2": frameA2,
            "batch-b": frameB,
        ]
        let framesA2B: [String: ChatScrollController.RowMeasurement] = [
            "batch-a2": frameA2,
            "batch-b": frameB,
        ]
        let framesB: [String: ChatScrollController.RowMeasurement] = [
            "batch-b": frameB,
        ]
        let state = harness.model.workerCards.state(for: SID)
        let summaryA = harness.model.workerCards.summary(sessionId: SID, taskId: rowA.taskId)
        let summaryB = harness.model.workerCards.summary(sessionId: SID, taskId: rowB.taskId)
        let connection = harness.factory.connection(0)

        connection.gate("worker/rows")
        defer { connection.ungate("worker/rows") }

        controller.workerVisibilityApply(geometry: geometry, frames: allFrames)
        let parked = await harness.log.nextBounded(after: 0, timeout: 3) {
            $0.method == "worker/rows" && $0.stage == "parked"
        }
        _ = try #require(parked)
        let oldTicket = try #require(state.flightTicketByTaskId[rowA.taskId])

        controller.workerVisibilityApply(geometry: geometry, frames: framesA2B)
        try #require(state.flightTicketByTaskId[rowA.taskId] == oldTicket)
        try #require(state.occupancy["batch-a2"] == rowA.taskId)
        try #require(state.occupancy["batch-b"] == rowB.taskId)

        controller.workerVisibilityApply(geometry: geometry, frames: framesB)
        try #require(state.occupancy["batch-a1"] == nil)
        try #require(state.occupancy["batch-a2"] == nil)
        try #require(state.occupancy["batch-b"] == rowB.taskId)

        let seq = try #require(harness.model.engines[SID]?.seq) + 1
        connection.emit(.sessionEvent(sessionEvent("worker/queued", seq: seq,
            payload: "\"taskId\":\"\(rowA.taskId)\"")))
        try #require(await awaitPublished("accepted worker queued", harness.model.$engines) {
            $0[SID]?.seq == seq && $0[SID]?.workers[rowA.taskId]?.phase == .queued
        })

        connection.ungateFutureOnly("worker/rows")
        controller.workerVisibilityApply(geometry: geometry, frames: allFrames)
        try #require(await awaitPublished("fresh A landed", summaryA.$phase) { $0 == .loaded })
        try #require(summaryA.profile == rowA.profile)
        try #require(summaryA.createdAtMs == rowA.createdAtMs)

        connection.ungate("worker/rows")
        try #require(await awaitPublished("old batch delivered B", summaryB.$phase) { $0 == .loaded })
        try #require(summaryB.profile == rowB.profile)
        try #require(summaryB.createdAtMs == rowB.createdAtMs)
        try #require(summaryA.phase == .loaded)
        try #require(summaryA.profile == rowA.profile)
        try #require(summaryA.createdAtMs == rowA.createdAtMs)

        try #require(completions.value.count == 2)
        let firstCompletion = try #require(completions.value.first)
        let lastCompletion = try #require(completions.value.last)
        try #require(firstCompletion == [rowA.taskId])
        try #require(Set(lastCompletion) == [rowA.taskId, rowB.taskId])
        try #require(lastCompletion.count == 2)

        controller.workerVisibilityApply(
            geometry: .init(offset: 180, viewportHeight: 180, documentHeight: 360, maxOffset: 180),
            frames: framesB)
        controller.workerVisibilityApply(geometry: geometry, frames: allFrames)
        try #require(state.occupancy["batch-a1"] == rowA.taskId)
        try #require(state.occupancy["batch-a2"] == rowA.taskId)
        try #require(state.occupancy["batch-b"] == rowB.taskId)
        try #require(summaryA.phase == .loaded)
        try #require(summaryB.phase == .loaded)
        try #require(state.pending.isEmpty)
        try #require(state.inFlight.isEmpty)
        try #require(state.refreshAfterFlight.isEmpty)
        try #require(completions.value.count == 2)
    }

    @Test func stationarySnapshotRechecksMissing() async throws {
        let rows = try fixture([Wire.WorkerRow].self, "worker-rows.json")
        let row = try #require(rows.first { $0.taskId == "task-fixture-a" })
        let fresh = try JSONValue(encoding: [row]), defaults = fixtureRoutes()
        var snapshot = try fixture(Wire.Snapshot.self, "session-attach-snapshot.json")
        snapshot.seq = 19
        let later = try JSONValue(encoding: snapshot), replace = UnsafeBox(false)
        let harness = makeHarness()
        harness.factory.route = { method, params in
            if method == "session/attach", replace.value { return later }
            if method != "worker/rows" { return defaults(method, params) }
            guard let req = try? params?.decode(Wire.WorkerRowsParams.self), req.taskIds == [row.taskId], req.sessionId == SID else { return nil }
            return replace.value ? fresh : .array([])
        }
        try await boot(harness)
        let model = harness.model, log = harness.log
        let state = model.workerCards.state(for: SID)
        let controller = mountController(harness)
        controller.liveVisible = true
        _ = model.syncTranscriptVisibility(sessionId: SID, visible: true)
        let io = FrameIO(), owner = NSObject()
        defer { withExtendedLifetime(owner) {} }
        io.controller = controller
        controller.io = io
        io.geometry = .init(offset: 0, viewportHeight: 120, documentHeight: 120, maxOffset: 0)
        io.frames = ["a": .init(minY: 0, maxY: 60)]
        controller.workerVisibilityRegister(key: "a", taskId: row.taskId, owner: owner)
        let summary = model.workerCards.summary(sessionId: SID, taskId: row.taskId)
        io.tick()
        try #require(await awaitPublished("initial absence", summary.$phase) { $0 == .missing })
        controller.workerVisibilityApply(geometry: io.geometry, frames: [:])
        #expect(state.occupancy.isEmpty)
        controller.workerVisibilityApply(geometry: io.geometry, frames: io.frames)
        #expect(state.occupancy.count == 1)
        #expect(state.occupancy["a"] == row.taskId)
        #expect(summary.phase == .missing && state.pending.isEmpty && state.inFlight.isEmpty)
        #expect(log.count(of: "worker/rows") == 1)
        io.tick(12)
        #expect(!io.sampling)
        #expect(log.count(of: "worker/rows") == 1)
        replace.set(true)
        harness.factory.connection(0).emit(.lagged(laggedNote(SID, missed: 2)))
        try #require(await awaitPublished("replacement seq", harness.model.$engines) { $0[SID]?.seq == 19 })
        await nextTurn()
        try #require(io.sampling)
        io.tick()
        try #require(await awaitPublished("fresh fields", summary.$phase) { $0 == .loaded })
        io.tick(12)
        #expect(summary.profile == row.profile && summary.createdAtMs == row.createdAtMs && summary.status == row.status)
        #expect(log.count(of: "worker/rows") == 2 && log.count(of: "session/attach") == 2 && !io.sampling)
    }

    @Test func orderedMeasuredAABAndFiftyOne() async throws {
        // First measure an A/A/B visual ordering through the real geometry
        // entry point. Duplicate visibility of task A must collapse to one
        // demand while preserving the measured top-to-bottom task ordering.
        let harness = makeHarness()
        let rows = try fixture([Wire.WorkerRow].self, "worker-rows.json")
        let rowA = try #require(rows.first { $0.taskId == "task-fixture-a" })
        let rowB = try #require(rows.first { $0.taskId == "task-fixture-b" })

        let lock = NSLock()
        let requested = UnsafeBox<[[String]]>([])
        let defaults = fixtureRoutes()
        harness.factory.route = { method, params in
            if method == "worker/rows",
               let params,
               let decoded = try? params.decode(Wire.WorkerRowsParams.self) {
                lock.lock()
                requested.set(requested.value + [decoded.taskIds])
                lock.unlock()
                let selected = rows.filter { decoded.taskIds.contains($0.taskId) }
                guard let encoded = try? JSONValue(encoding: selected) else {
                    return nil
                }
                return encoded
            }
            return defaults(method, params)
        }

        try await boot(harness)
        let controller = mountController(harness)
        controller.liveVisible = true
        controller.workerTaskByRowKey["aab-row-1"] = rowA.taskId
        controller.workerTaskByRowKey["aab-row-2"] = rowA.taskId
        controller.workerTaskByRowKey["aab-row-3"] = rowB.taskId

        _ = harness.model.syncTranscriptVisibility(sessionId: SID, visible: true)
        let aabGeometry = ChatScrollController.Geometry(
            offset: 0,
            viewportHeight: 180,
            documentHeight: 180,
            maxOffset: 0
        )
        controller.workerVisibilityApply(
            geometry: aabGeometry,
            frames: [
                "aab-row-1": ChatScrollController.RowMeasurement(minY: 0, maxY: 60),
                "aab-row-2": ChatScrollController.RowMeasurement(minY: 60, maxY: 120),
                "aab-row-3": ChatScrollController.RowMeasurement(minY: 120, maxY: 180)
            ]
        )

        let summaryA = harness.model.workerCards.summary(sessionId: SID, taskId: rowA.taskId)
        let summaryB = harness.model.workerCards.summary(sessionId: SID, taskId: rowB.taskId)
        #expect(await awaitPublished("AAB first task loaded", summaryA.$phase) { $0 == .loaded })
        #expect(await awaitPublished("AAB second task loaded", summaryB.$phase) { $0 == .loaded })

        lock.lock()
        let aabRequests = requested.value
        lock.unlock()
        #expect(aabRequests == [[rowA.taskId, rowB.taskId]])
        #expect(summaryA.profile == rowA.profile)
        #expect(summaryA.status == rowA.status)
        #expect(summaryB.profile == rowB.profile)
        #expect(summaryB.status == rowB.status)

        // Withdraw the complete AAB layout before finishing this harness.
        controller.workerVisibilityApply(geometry: aabGeometry, frames: [:])
        harness.model.workerCardsLifecycle(sessionId: SID, taskId: rowA.taskId)
        harness.model.workerCardsLifecycle(sessionId: SID, taskId: rowB.taskId)
        #expect(harness.log.count(of: "worker/rows") == 1)

        // Use a fresh harness and exactly fifty-one previously unseen IDs so
        // demand necessarily arrives in chunks of fifty and one. Every ID is
        // absent from the real fixture, making .missing the legitimate
        // completed projection for both chunks.
        let chunkHarness = makeHarness()
        let chunkIDs = (0..<51).map { String(format: "task-synthetic-%02d", $0) }
        let chunkLock = NSLock()
        let chunkRequests = UnsafeBox<[[String]]>([])
        let chunkDefaults = fixtureRoutes()
        chunkHarness.factory.route = { method, params in
            if method == "worker/rows",
               let params,
               let decoded = try? params.decode(Wire.WorkerRowsParams.self) {
                chunkLock.lock()
                chunkRequests.set(chunkRequests.value + [decoded.taskIds])
                chunkLock.unlock()
                let selected = rows.filter { decoded.taskIds.contains($0.taskId) }
                guard let encoded = try? JSONValue(encoding: selected) else {
                    return nil
                }
                return encoded
            }
            return chunkDefaults(method, params)
        }

        try await boot(chunkHarness)
        let chunkController = mountController(chunkHarness)
        chunkController.liveVisible = true

        var frames: [String: ChatScrollController.RowMeasurement] = [:]
        for (index, taskId) in chunkIDs.enumerated() {
            let key = String(format: "synthetic-row-%02d", index)
            chunkController.workerTaskByRowKey[key] = taskId
            let top = Double(index * 20)
            frames[key] = ChatScrollController.RowMeasurement(minY: top, maxY: top + 20)
        }

        _ = chunkHarness.model.syncTranscriptVisibility(sessionId: SID, visible: true)
        chunkController.workerVisibilityApply(
            geometry: ChatScrollController.Geometry(
                offset: 0,
                viewportHeight: 1020,
                documentHeight: 1020,
                maxOffset: 0
            ),
            frames: frames
        )

        let firstChunkMember = chunkHarness.model.workerCards.summary(
            sessionId: SID,
            taskId: chunkIDs[0]
        )
        let secondChunkMember = chunkHarness.model.workerCards.summary(
            sessionId: SID,
            taskId: chunkIDs[50]
        )
        #expect(await awaitPublished("fifty-member chunk completed", firstChunkMember.$phase) {
            $0 == .missing
        })
        #expect(await awaitPublished("one-member chunk completed", secondChunkMember.$phase) {
            $0 == .missing
        })

        chunkLock.lock()
        let capturedChunks = chunkRequests.value
        chunkLock.unlock()
        #expect(capturedChunks.count == 2)
        #expect(capturedChunks.contains { $0 == Array(chunkIDs.prefix(50)) })
        #expect(capturedChunks.contains { $0 == [chunkIDs[50]] })
    }

    /// A business error in the worker/rows response marks the summary
    /// `.failed` — never `.missing`, which is terminal truth about a legal
    /// absence — and the published failure text is the original RPC message
    /// plus the bracketed task id. Failure is terminal: repeating the same
    /// visibility measurement is not a hidden retry. Only the explicit retry
    /// button action reissues demand, recovering to `.loaded`. A later
    /// errored re-read of the loaded row preserves the installed fields
    /// underneath the failure; a retry answered by a legal empty page is
    /// terminal absence and clears every field, and one retry recovers.
    @Test func businessErrorRetryMissingAndRecovery() async throws {
        let harness = makeHarness()
        let rows = try fixture([Wire.WorkerRow].self, "worker-rows.json")
        let row = try #require(rows.first { $0.taskId == "task-fixture-a" })
        let rowPayload = try JSONValue(encoding: [row])
        let emptyPayload = try JSONValue(encoding: [Wire.WorkerRow]())

        // Real decoded wire error body — the exact envelope shape a business
        // failure carries on the wire, the task id bound inside data.
        let bodyJSON = #"{"code":-32001,"message":"worker row backend exploded","data":{"code":"KERNEL_ERROR","taskId":"\#(row.taskId)"}}"#
        let errorBody = try JSONDecoder().decode(Wire.RpcErrorBody.self, from: Data(bodyJSON.utf8))
        let rpcError = KernelError.rpc(code: errorBody.code, message: errorBody.message, data: errorBody.data)
        let failureText = "\(errorBody.message) [\(row.taskId)]"

        let lock = NSLock()
        let failing = UnsafeBox<Bool>(true)
        let servingRows = UnsafeBox<Bool>(true)
        let requested = UnsafeBox<[[String]]>([])
        let defaults = fixtureRoutes()
        harness.factory.route = { method, params in
            if method == "worker/rows",
               let params,
               let decoded = try? params.decode(Wire.WorkerRowsParams.self),
               decoded.taskIds == [row.taskId] {
                lock.lock()
                requested.set(requested.value + [decoded.taskIds])
                let serve = servingRows.value
                lock.unlock()
                return serve ? rowPayload : emptyPayload
            }
            return defaults(method, params)
        }
        harness.factory.errorRoute = { method, params in
            guard method == "worker/rows",
                  let params,
                  let decoded = try? params.decode(Wire.WorkerRowsParams.self),
                  decoded.taskIds == [row.taskId] else { return nil }
            lock.lock()
            let isFailing = failing.value
            lock.unlock()
            return isFailing ? rpcError : nil
        }

        try await boot(harness)
        let controller = mountController(harness)
        controller.liveVisible = true
        controller.workerTaskByRowKey["row-a"] = row.taskId

        _ = harness.model.syncTranscriptVisibility(sessionId: SID, visible: true)

        let geometry = ChatScrollController.Geometry(
            offset: 0,
            viewportHeight: 120,
            documentHeight: 120,
            maxOffset: 0
        )
        let frame = ChatScrollController.RowMeasurement(minY: 0, maxY: 60)
        controller.workerVisibilityApply(
            geometry: geometry,
            frames: ["row-a": frame]
        )

        let summary = harness.model.workerCards.summary(sessionId: SID, taskId: row.taskId)
        // The errored response completes the projection as `.failed`, never
        // wedging in `.loading` and never masquerading as legal absence.
        #expect(await awaitPublished("errored row fails", summary.$phase) { $0 == .failed })
        #expect(summary.failure == failureText)
        #expect(harness.log.count(of: "worker/rows") == 1)

        // Repeating the same measurement is not a hidden retry: terminal
        // failure waits for the explicit button action.
        controller.workerVisibilityApply(
            geometry: geometry,
            frames: ["row-a": frame]
        )
        #expect(harness.log.count(of: "worker/rows") == 1)

        // The retry button action is the only recovery path; with the route
        // healthy again a single retry recovers to `.loaded`.
        lock.lock()
        failing.set(false)
        lock.unlock()
        harness.model.retryWorkerCardSummary(sessionId: SID, taskId: row.taskId)
        #expect(await awaitPublished("row recovers to loaded", summary.$phase) { $0 == .loaded })
        #expect(harness.log.count(of: "worker/rows") == 2)
        #expect(summary.profile == row.profile)
        #expect(summary.status == row.status)
        #expect(summary.createdAtMs == row.createdAtMs)

        // Withdrawal plus lifecycle marks the loaded row stale; reentry
        // forces a re-read. When that read errors the projection fails but
        // every installed field survives underneath the failure — the card
        // keeps rendering the last verified truth.
        controller.workerVisibilityApply(geometry: geometry, frames: [:])
        harness.model.workerCardsLifecycle(sessionId: SID, taskId: row.taskId)
        lock.lock()
        failing.set(true)
        lock.unlock()
        controller.workerVisibilityApply(
            geometry: geometry,
            frames: ["row-a": frame]
        )
        #expect(await awaitPublished("loaded row re-read fails", summary.$phase) { $0 == .failed })
        #expect(summary.failure == failureText)
        #expect(summary.profile == row.profile)
        #expect(summary.status == row.status)
        #expect(summary.createdAtMs == row.createdAtMs)
        #expect(harness.log.count(of: "worker/rows") == 3)

        // A retry answered by a legal empty page is terminal absence: all
        // three installed fields clear with the projection.
        lock.lock()
        failing.set(false)
        servingRows.set(false)
        lock.unlock()
        harness.model.retryWorkerCardSummary(sessionId: SID, taskId: row.taskId)
        #expect(await awaitPublished("empty page completes as missing", summary.$phase) { $0 == .missing })
        #expect(summary.profile == nil)
        #expect(summary.status == nil)
        #expect(summary.createdAtMs == nil)
        #expect(harness.log.count(of: "worker/rows") == 4)

        // One retry recovers once the row is served again.
        lock.lock()
        servingRows.set(true)
        lock.unlock()
        harness.model.retryWorkerCardSummary(sessionId: SID, taskId: row.taskId)
        #expect(await awaitPublished("row recovers after absence", summary.$phase) { $0 == .loaded })
        #expect(summary.profile == row.profile)
        #expect(summary.status == row.status)
        #expect(summary.createdAtMs == row.createdAtMs)
        #expect(harness.log.count(of: "worker/rows") == 5)

        lock.lock()
        let capturedRequests = requested.value
        lock.unlock()
        #expect(capturedRequests == Array(repeating: [row.taskId], count: 3))
    }
}

extension WorkerCardSummariesTests {
    @Test func lateOldAppearanceLeaveCannotRevokeCurrentAppearance() async throws {
        let harness = makeHarness()
        let rows = try fixture([Wire.WorkerRow].self, "worker-rows.json")
        let row = try #require(rows.first { $0.taskId == "task-fixture-a" })
        let payload = try JSONValue(encoding: [row])
        let defaults = fixtureRoutes()
        harness.factory.route = { method, params in
            if method == "worker/rows",
               let request = try? params?.decode(Wire.WorkerRowsParams.self),
               request.sessionId == SID, request.taskIds == [row.taskId] {
                return payload
            }
            return defaults(method, params)
        }
        try await boot(harness)
        let model = harness.model
        let session = try #require(model.sessions[PK]?.first)

        let oldLease = model.beginChatViewLease(sessionId: SID)
        await model.view(session: session, projectKey: PK, lease: oldLease)
        let oldSurface = mountController(harness)
        oldSurface.liveVisible = true
        _ = model.syncTranscriptVisibility(sessionId: SID, visible: true)

        // While the old appearance is still current, its scoped save lands.
        #expect(model.saveDraft(sessionId: SID, text: "old-appearance-draft", lease: oldLease))
        #expect(model.draft(for: SID)?.text == "old-appearance-draft")

        let currentLease = model.beginChatViewLease(sessionId: SID)
        #expect(!model.isCurrentChatViewLease(sessionId: SID, lease: oldLease))
        await model.view(session: session, projectKey: PK, lease: currentLease)
        let currentSurface = mountController(harness)
        currentSurface.liveVisible = true
        _ = model.syncTranscriptVisibility(sessionId: SID, visible: true)
        model.workerCardsApplyVisibility(
            sessionId: SID, token: currentSurface.validatorToken,
            pairs: [("row-a", row.taskId)])
        let summary = model.workerCards.summary(sessionId: SID, taskId: row.taskId)
        try #require(await awaitPublished("current appearance loads card", summary.$phase) { $0 == .loaded })
        #expect(summary.profile == row.profile)
        #expect(harness.log.count(of: "worker/rows") == 1)

        // The current appearance saves its own draft; a stale disappear
        // flush and a stale onChange save are both refused and the new
        // text is read back untouched.
        #expect(model.saveDraft(sessionId: SID, text: "new-current-draft", lease: currentLease))
        #expect(!model.saveDraftAndEndChatViewLease(sessionId: SID, text: "stale-disappear-draft", lease: oldLease))
        #expect(!model.saveDraft(sessionId: SID, text: "stale-onchange-draft", lease: oldLease))
        #expect(model.draft(for: SID)?.text == "new-current-draft")

        await model.leave(sessionId: SID, lease: oldLease)
        #expect(model.isCurrentChatViewLease(sessionId: SID, lease: currentLease))
        #expect(model.transcriptSurfaceTokenIsCurrent(sessionId: SID, token: currentSurface.validatorToken))
        #expect(model.isTranscriptSurfaceVisible(sessionId: SID))
        #expect(model.engines[SID] != nil)
        #expect(model.workerCards.state(for: SID).occupancy["row-a"] == row.taskId)
        #expect(summary.profile == row.profile)
        #expect(harness.log.count(of: "worker/rows") == 1)

        // A stale async view continuation remains unable to register as owner.
        #expect(!model.isCurrentChatViewLease(sessionId: SID, lease: oldLease))
        await model.leave(sessionId: SID, lease: currentLease)
        #expect(!model.isTranscriptSurfaceVisible(sessionId: SID))
        #expect(!model.transcriptSurfaceTokenIsCurrent(sessionId: SID, token: currentSurface.validatorToken))
        #expect(model.engines[SID] == nil)
        #expect(model.workerCards.state(for: SID).occupancy.isEmpty)
        model.workerCardsApplyVisibility(
            sessionId: SID, token: currentSurface.validatorToken,
            pairs: [("row-a", row.taskId)])
        #expect(harness.log.count(of: "worker/rows") == 1)

        // Actually reopen: a new lease is claimed at the synchronous
        // appearance, the view runs, and the saved draft is read back.
        let reopenLease = model.beginChatViewLease(sessionId: SID)
        await model.view(session: session, projectKey: PK, lease: reopenLease)
        #expect(model.isCurrentChatViewLease(sessionId: SID, lease: reopenLease))
        #expect(model.draft(for: SID)?.text == "new-current-draft")

        // The last current appearance flushes different final text and
        // ends its lease in one scoped operation.
        #expect(model.saveDraftAndEndChatViewLease(sessionId: SID, text: "final-flush-draft", lease: reopenLease))
        await model.leave(sessionId: SID, lease: reopenLease)

        // A post-exit stale callback cannot overwrite the flushed text.
        #expect(!model.saveDraft(sessionId: SID, text: "post-exit-stale-draft", lease: reopenLease))
        #expect(!model.saveDraftAndEndChatViewLease(sessionId: SID, text: "post-exit-old-draft", lease: oldLease))
        #expect(model.draft(for: SID)?.text == "final-flush-draft")

        // Reopening once more reads back the final text.
        let finalLease = model.beginChatViewLease(sessionId: SID)
        await model.view(session: session, projectKey: PK, lease: finalLease)
        #expect(model.draft(for: SID)?.text == "final-flush-draft")
    }

    @Test func undoKicksStillVisibleCardExactlyOncePerGeneration() async throws {
        let rows = try fixture([Wire.WorkerRow].self, "worker-rows.json")
        let row = try #require(rows.first { $0.taskId == "task-fixture-a" })
        var replacement = row
        replacement.profile = "undo-profile"
        replacement.status = "undone-status"
        replacement.createdAtMs = row.createdAtMs + 1
        let firstPayload = try JSONValue(encoding: [row])
        let secondPayload = try JSONValue(encoding: [replacement])
        let useSecond = UnsafeBox(false)
        let requested = UnsafeBox([[String]]())
        let lock = NSLock()
        let defaults = fixtureRoutes()
        let harness = makeHarness()
        harness.factory.route = { method, params in
            if method == "worker/rows",
               let request = try? params?.decode(Wire.WorkerRowsParams.self),
               request.sessionId == SID {
                lock.lock()
                requested.set(requested.value + [request.taskIds])
                lock.unlock()
                return useSecond.value ? secondPayload : firstPayload
            }
            return defaults(method, params)
        }
        try await boot(harness)
        let model = harness.model
        let controller = mountController(harness)
        controller.liveVisible = true
        _ = model.syncTranscriptVisibility(sessionId: SID, visible: true)
        let io = FrameIO(), owner = NSObject()
        defer { withExtendedLifetime(owner) {} }
        io.controller = controller
        controller.io = io
        io.geometry = .init(offset: 0, viewportHeight: 120, documentHeight: 120, maxOffset: 0)
        io.frames = ["a": .init(minY: 0, maxY: 60)]
        controller.workerVisibilityRegister(key: "a", taskId: row.taskId, owner: owner)
        controller.workerVisibilityRegister(key: "b", taskId: "task-fixture-b", owner: owner)
        let summary = model.workerCards.summary(sessionId: SID, taskId: row.taskId)
        io.tick()
        try #require(await awaitPublished("first visible generation", summary.$phase) { $0 == .loaded })
        #expect(summary.profile == row.profile)
        #expect(harness.log.count(of: "worker/rows") == 1)

        let seq = try #require(model.engines[SID]?.seq)
        useSecond.set(true)
        harness.factory.connection(0).emit(.sessionEvent(sessionEvent(
            "turn/undone", seq: seq + 1,
            payload: "\"messageIds\":{\"from\":1,\"to\":1}")))
        try #require(await awaitPublished("undo generation consumed", model.$engines) {
            $0[SID]?.seq == seq + 1
        })
        await nextTurn()
        try #require(io.sampling)
        io.tick()
        try #require(await awaitPublished("undo replacement fields", summary.$phase) { $0 == .loaded })
        #expect(summary.profile == "undo-profile")
        #expect(summary.status == "undone-status")
        #expect(summary.createdAtMs == row.createdAtMs + 1)
        #expect(harness.log.count(of: "worker/rows") == 2)

        io.tick(12)
        await nextTurn()
        #expect(harness.log.count(of: "worker/rows") == 2)
        lock.lock()
        let captured = requested.value
        lock.unlock()
        #expect(captured == [[row.taskId], [row.taskId]])
        #expect(!captured.contains(["task-fixture-b"]))
    }
}

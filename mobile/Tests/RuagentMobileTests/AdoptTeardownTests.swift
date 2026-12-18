import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

/// §5.5.5 adopt cross-identity teardown: switching the connection to a
/// DIFFERENT identity destroys every state unit whole, in the fixed
/// order, retiring all six transcript projections of every session —
/// including sessions collected only through one projection — while
/// identity A's late replies never land in the replacement units.
/// Every connection preparation and every event consumption waits on
/// unbounded completion signals only — never a fixed duration.
@Suite("adopt cross-identity teardown")
@MainActor
struct AdoptTeardownTests {

    /// A full transcript scope of the old identity: real history rows
    /// through the scripted read, then a REAL failed read so the
    /// per-end failure latches and the failure end exist, plus the
    /// window revision probe marker (7) the original audit probe used.
    /// Orphan keys — sessions present in exactly ONE projection each —
    /// ride the same switch: the union collection of dropTranscript is
    /// what must retire them all.
    @Test func crossIdentityAdoptDestroysUnitsAndAllTranscriptProjections() async throws {
        let rig = try WorkerWindowRig(count: 4)
        try await rig.connectUnbounded()
        await rig.enter()
        let connA = rig.harness.factory.connection(0)

        // Fill the transcript scope: cursor/hasMore/rows land through
        // the scripted newest page, then one REAL failure seeds the
        // failure end, the per-end latch and the error.
        rig.model.requestNewestHistory(sessionId: SID)
        _ = await awaitSignal("newest page landed", rig.model.$historyCursors) {
            $0[SID] != nil
        }
        connA.errorRoute = { method, _ in
            method == "session/history"
                ? rpcError(message: "fail", dataCode: "SESSION_HISTORY_FAILED") : nil
        }
        // A forced re-read that fails: the failure latch, failure end
        // and the error all land inside the window's own bookkeeping.
        rig.model.historyWindowRevisions[SID] = 7
        rig.model.requestNewestHistory(sessionId: SID)
        _ = await awaitSignal("history read failed", rig.model.$sessionErrors) {
            $0[SID]?.kind == .historyReadFailed
        }
        #expect(rig.model.historyEndFailed(SID, end: "newest"),
                "the per-end latch is seeded before the switch")
        rig.model.historyStale.insert(SID)

        // Orphan keys: five DIFFERENT sessions present in exactly one
        // externally writable projection each, plus one present only in
        // the window table. The fixed teardown must collect the union —
        // a wipe ordered ahead of the collection stranded exactly these.
        let orphanHistory = "orphan-history"
        let orphanCursor = "orphan-cursor"
        let orphanHasMore = "orphan-hasmore"
        let orphanRevision = "orphan-revision"
        let orphanStale = "orphan-stale"
        let orphanWindow = "orphan-window"
        rig.model.history[orphanHistory] = []
        rig.model.historyCursors[orphanCursor] = 41
        rig.model.historyHasMore[orphanHasMore] = true
        rig.model.historyWindowRevisions[orphanRevision] = 3
        rig.model.historyStale.insert(orphanStale)
        rig.model.windows[orphanWindow] = AppModel.HistWindow()

        // Park identity A's worker window read so its late reply exists.
        connA.gate("worker/window")
        let panelRead = Task {
            await rig.model.loadWorkersPanel(sessionId: SID, force: true)
        }
        let cursor = rig.harness.log.cursor()
        _ = await rig.harness.log.next(after: cursor, matching: {
            $0.method == "worker/window" && $0.stage == "parked"
        })
        // Freeze the parked reply's payload: it must stay distinguishable
        // from the replacement connection's truth below.
        let frozenRows = rig.dataset.value
        let base = fixtureRoutes()
        connA.route = { method, params in
            if method == "worker/window" {
                let requested = params?["rows"]?.number.map(Int.init) ?? 0
                let limit = min(requested, frozenRows.count)
                return .object([
                    "ids": .array(frozenRows.compactMap { $0["taskId"] }),
                    "rows": .array(Array(frozenRows.prefix(limit)))
                ])
            }
            return base(method, params)
        }
        let generationBefore = try #require(rig.model.workerWindows[SID]?.generation)
        #expect(rig.model.projectDirectories[PK] != nil,
                "the directory unit is live before the switch")

        // Switch to identity B. Everything of A dies SYNCHRONOUSLY inside
        // adopt — the assertions run before any of B's traffic.
        try rig.harness.store.save("token.m.ts.net.other-device", value: "tok-B")
        await rig.model.reconnect(host: "m.ts.net", deviceId: "other-device")

        #expect(rig.model.projectDirectories[PK] == nil,
                "cross-identity adopt destroys every directory unit")
        #expect(rig.model.workerWindows[SID] == nil,
                "cross-identity adopt destroys every worker window unit")
        #expect(rig.model.windows[SID] == nil,
                "the transcript window unit is destroyed")
        #expect(rig.model.history[SID] == nil, "history projection empty")
        #expect(rig.model.historyCursors[SID] == nil, "cursor projection empty")
        #expect(rig.model.historyHasMore[SID] == nil, "hasMore projection empty")
        #expect(rig.model.historyWindowRevisions[SID] == nil,
                "the revision projection dies with the scope — never a stale 7")
        #expect(!rig.model.historyEndFailed(SID, end: "newest")
                && !rig.model.historyEndFailed(SID, end: "older"),
                "both per-end failure latches are gone")
        #expect(!rig.model.historyStale.contains(SID), "the stale mark is gone")
        #expect(rig.model.sessionErrors[SID] == nil,
                "the failure error of the dead identity is gone")

        // The orphan keys die with them: every projection the union
        // collection covers must be empty at its orphan key.
        #expect(rig.model.history[orphanHistory] == nil,
                "orphan history rows retire with the identity")
        #expect(rig.model.historyCursors[orphanCursor] == nil,
                "orphan cursor retires with the identity")
        #expect(rig.model.historyHasMore[orphanHasMore] == nil,
                "orphan hasMore retires with the identity")
        #expect(rig.model.historyWindowRevisions[orphanRevision] == nil,
                "orphan revision retires with the identity")
        #expect(!rig.model.historyStale.contains(orphanStale),
                "orphan stale mark retires with the identity")
        #expect(rig.model.windows[orphanWindow] == nil,
                "orphan window retires with the identity")

        // Rebuild on B FIRST: the re-created unit must be the exact
        // target the dead reply then fails to hit. The replacement
        // dataset drops the tail row so the frozen dead reply — which
        // still carries it — is distinguishable from B's own truth.
        let droppedTail = try #require(rig.ids.last)
        rig.dataset.set(rig.dataset.value.filter { $0["taskId"]?.string != droppedTail })
        _ = await awaitSignal("B grant verified", rig.model.$grantVerified) {
            $0.contains(PK)
        }
        await rig.model.setProjectVisible(PK, true)
        await rig.model.openProject(PK)
        rig.model.claimWorkerPanelSurface(sessionId: SID, owner: "panel-owner-b")
        await rig.model.loadWorkersPanel(sessionId: SID)
        let generationAfter = try #require(rig.model.workerWindows[SID]?.generation,
                                           "B's panel entry must mint a fresh unit")
        #expect(generationAfter != generationBefore,
                "the rebuilt unit can never reuse the dead generation")
        let rebuiltOrder = rig.model.workerWindowOrder(sessionId: SID)
        #expect(rebuiltOrder == rig.ids,
                "the rebuilt ordering is B's own read truth")
        #expect(!rebuiltOrder.contains(droppedTail),
                "B's truth genuinely differs from the frozen dead reply")

        // NOW release the dead connection's parked request. The request
        // itself can never complete — the connection was detached by the
        // switch — so nothing of it may land; the strong evidence that
        // DECODED success data is fenced lives in
        // decodedSuccessDataOfDeadGenerationNeverLandsAfterRebuild below.
        connA.ungate()
        await panelRead.value
        #expect(rig.model.workerWindowOrder(sessionId: SID) == rebuiltOrder,
                "nothing of the dead connection may overwrite B's unit")
        #expect(!rig.model.workerWindowOrder(sessionId: SID).contains(droppedTail),
                "the dead connection's extra row must never land")
        #expect(rig.model.workerWindows[SID]?.generation == generationAfter,
                "B's unit generation survives untouched")
        #expect(rig.model.workerWindowRows[SID]?[droppedTail] == nil,
                "nothing may write rows into B's unit")
        // B's transcript scope starts clean: no projection of A's scope
        // may resurface through the interleaving either.
        #expect(rig.model.historyWindowRevisions[SID] == nil,
                "no transcript projection resurrects behind the rebuild")
    }

    /// The strong interleaving (audit M4 final-review round-2 blocker 2):
    /// identity A's worker/window request REALLY completes and decodes
    /// its four rows — the decoded success data parks at the production
    /// decode gate. The identity switches, B rebuilds the same session's
    /// panel with a DIFFERENT three-row truth, and only THEN are A's
    /// decoded rows released into `finishWorkerWindowRead`: the funnel's
    /// own fencing must drop them while B's generation, ordering and
    /// rows stay byte-identical.
    @Test func decodedSuccessDataOfDeadGenerationNeverLandsAfterRebuild() async throws {
        let rig = try WorkerWindowRig(count: 4)
        try await rig.connectUnbounded()
        await rig.enter()
        let connA = rig.harness.factory.connection(0)
        #expect(rig.dataset.value.count == 4, "A's window genuinely carries four rows")
        let generationBefore = try #require(rig.model.workerWindows[SID]?.generation)

        // Freeze A's reply payload NOW — before the read dispatches — so
        // the dataset shrink below cannot thin what A decoded.
        let frozenRows = rig.dataset.value
        let base = fixtureRoutes()
        connA.route = { method, params in
            if method == "worker/window" {
                let requested = params?["rows"]?.number.map(Int.init) ?? 0
                let limit = min(requested, frozenRows.count)
                return .object([
                    "ids": .array(frozenRows.compactMap { $0["taskId"] }),
                    "rows": .array(Array(frozenRows.prefix(limit)))
                ])
            }
            return base(method, params)
        }

        // Install the production decode gate: the reply completes, the
        // four rows decode, and the task parks AFTER decoding, BEFORE
        // the completion funnel.
        let gate = TestGate()
        rig.model.workerWindowDecodedGateForTesting = { _ in await gate.park() }
        let panelRead = Task {
            await rig.model.loadWorkersPanel(sessionId: SID, force: true)
        }
        let cursor = rig.harness.log.cursor()
        _ = await rig.harness.log.next(after: cursor, matching: {
            $0.method == "worker/window" && $0.stage == "replied"
        })
        // The task reaching the gate IS the proof the decode succeeded:
        // the hook sits strictly after the decoded result exists and
        // strictly before finishWorkerWindowRead. The gate is removed
        // immediately so no later read of either identity can park.
        await gate.awaitEntry()
        rig.model.workerWindowDecodedGateForTesting = nil
        #expect(gate.entryCount == 1,
                "exactly A's decoded read parks — nothing else may reach the gate")

        // Switch to identity B with A's decoded rows still parked. The
        // teardown destroys A's units; the assertions run before any of
        // B's traffic.
        try rig.harness.store.save("token.m.ts.net.other-device", value: "tok-B")
        await rig.model.reconnect(host: "m.ts.net", deviceId: "other-device")
        #expect(rig.model.workerWindows[SID] == nil,
                "cross-identity adopt destroys A's worker window unit")
        #expect(rig.model.projectDirectories[PK] == nil,
                "cross-identity adopt destroys A's directory unit")

        // B rebuilds the same session with a DIFFERENT three-row truth:
        // the tail row of A's frozen four is dropped, so any leakage of
        // A's decoded rows is directly observable.
        let droppedTail = try #require(rig.ids.last)
        rig.dataset.set(rig.dataset.value.filter { $0["taskId"]?.string != droppedTail })
        #expect(rig.dataset.value.count == 3, "B's truth genuinely differs from A's four rows")
        _ = await awaitSignal("B grant verified", rig.model.$grantVerified) {
            $0.contains(PK)
        }
        await rig.model.setProjectVisible(PK, true)
        await rig.model.openProject(PK)
        rig.model.claimWorkerPanelSurface(sessionId: SID, owner: "panel-owner-b")
        await rig.model.loadWorkersPanel(sessionId: SID)
        let generationAfter = try #require(rig.model.workerWindows[SID]?.generation,
                                           "B's panel entry must mint a fresh unit")
        #expect(generationAfter != generationBefore,
                "the rebuilt unit can never reuse the dead generation")
        let rebuiltOrder = rig.model.workerWindowOrder(sessionId: SID)
        #expect(rebuiltOrder == rig.ids,
                "the rebuilt ordering is B's own three-row truth")
        #expect(rebuiltOrder.count == 3 && !rebuiltOrder.contains(droppedTail),
                "B's ordering carries exactly its three rows")

        // The strongest input: release A's ALREADY DECODED four rows
        // into the completion funnel now — with B's unit live. Awaiting
        // the panel read task is the exact completion witness: the
        // decoded data passed through finishWorkerWindowRead, whose
        // fencing is the only thing that can drop it.
        gate.open()
        await panelRead.value
        #expect(rig.model.workerWindowOrder(sessionId: SID) == rebuiltOrder,
                "A's decoded four rows must never overwrite B's ordering")
        #expect(!rig.model.workerWindowOrder(sessionId: SID).contains(droppedTail),
                "A's decoded tail row must never enter B's ordering")
        #expect(rig.model.workerWindows[SID]?.generation == generationAfter,
                "B's generation survives the dead decoded reply untouched")
        let rowsAfter = rig.model.workerWindowRows[SID] ?? [:]
        #expect(rowsAfter.count == 3,
                "B's row table still carries exactly its own three rows")
        #expect(rowsAfter[droppedTail] == nil,
                "A's decoded tail row must never write into B's row table")
        for taskId in rebuiltOrder {
            #expect(rowsAfter[taskId] != nil,
                    "every row of B's own truth survives in the table")
        }
    }
}

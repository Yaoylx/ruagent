import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

/// §5.5.7 Worker-window teardown: every drive waits on explicit task
/// handles or completion signals only — never a fixed duration, and
/// never through any helper that carries one.
@Suite struct WorkerWindowTeardownTests {

    /// ① The reconcile loop parked on its zero-row window read when the
    /// unit is destroyed: no new worker/rows request leaves the
    /// connection afterwards, and occludedPendingReads is never written.
    /// The strengthened evidence (audit M4 final-review round-2 blocker
    /// 2): the scope is REBUILT with a live unit before the dead loop is
    /// released — visible rows re-registered and the panel covered, so a
    /// misbehaving dead loop would either fire worker/rows or record
    /// occluded reads into observable state. Both assertions are real
    /// observations, not the vacuous nil of a destroyed unit.
    @MainActor
    @Test func dropWorkerWindowCancelsReconcileMidWindow() async throws {
        let rig = try WorkerWindowRig(count: 4)
        try await rig.connectUnbounded()
        await rig.enter()
        let conn = rig.harness.factory.connection(0)
        let removed = try #require(rig.ids[1])
        let visibleId = try #require(rig.ids[0])

        // Register visible rows so the reconcile genuinely owes point
        // reads after its membership check.
        rig.model.setVisibleWorkerRows(sessionId: SID, owner: "panel-owner",
                                       ids: Set([visibleId]))

        // The undo snapshot invalidation demands a reconcile; park its
        // zero-row membership window on the wire.
        conn.gate("reply/worker/window/0")
        rig.dataset.set(rig.dataset.value.filter { $0["taskId"]?.string != removed })
        // The cursor precedes the emission: every reconcile the undo
        // produces is strictly a consequence of it, so the parked entry
        // can never land before the cursor — capturing afterwards raced
        // the cooperative reconcile task and intermittently missed the
        // entry into an unbounded wait.
        let cursor = rig.harness.log.cursor()
        let undoSeq = (rig.model.engines[SID]?.seq ?? 0) + 1
        conn.emit(.sessionEvent(sessionEvent(
            "turn/undone", seq: undoSeq,
            payload: "\"messageIds\":{\"from\":1,\"to\":2}")))
        await rig.awaitEventConsumedUnbounded(undoSeq)
        _ = await rig.harness.log.next(after: cursor,
            matching: {
            $0.method == "reply/worker/window/0" && $0.stage == "parked"
            })
        let reconcileTask = try #require(rig.model.workerWindowReconcileTask(sessionId: SID),
                                         "the reconcile service never started")

        // Destroy the unit while the loop waits on the parked window:
        // revocation of the whole project is the production driver of
        // dropWorkerWindowState. The reconcile task is cancelled with it.
        let original = conn.route
        conn.route = { method, params in
            method == "project/list" ? .array([]) : original(method, params)
        }
        await rig.model.refreshCatalog()
        #expect(rig.model.workerWindows[SID] == nil,
                "the worker-window unit must be destroyed")
        #expect(!rig.model.grantVerified.contains(PK))

        // REBUILD the scope BEFORE the dead loop is released: a live
        // unit is what makes the write assertions observable at all.
        // The rebuilt unit carries re-registered visible rows, and the
        // panel is then COVERED — the two shapes a fencing violation
        // could take are a fired worker/rows (visible) or an occluded
        // read recorded into the unit (covered but mounted).
        conn.route = original
        await rig.model.refreshCatalog()
        #expect(rig.model.grantVerified.contains(PK), "the re-grant verifies")
        rig.model.claimWorkerPanelSurface(sessionId: SID, owner: "panel-owner-2")
        await rig.model.loadWorkersPanel(sessionId: SID)
        let rebuiltUnit = try #require(rig.model.workerWindows[SID],
                                       "the rebuilt unit is live before the dead loop exits")
        _ = rebuiltUnit
        rig.model.setVisibleWorkerRows(sessionId: SID, owner: "panel-owner-2",
                                       ids: Set([visibleId]))
        rig.model.setWorkerPanelExposed(sessionId: SID, owner: "panel-owner-2", exposed: false)
        #expect(rig.model.workerPanelMounted(sessionId: SID)
                && !rig.model.workerPanelVisible(sessionId: SID),
                "the rebuilt panel is mounted but covered — the exact occluded-write shape")

        // The request-count baseline is taken AFTER the rebuild and
        // BEFORE the release — every read the rebuild itself owed is
        // already complete, so anything landing past this point can
        // only be the dead loop misbehaving.
        let rowsBeforeRelease = rig.rowCalls.count

        // Release the dead window's reply, then join the explicit task
        // handle: the loop can only leave its window await once the read
        // settles, so the handle is the exact completion witness of the
        // whole causal chain — window completion, the cancellation check
        // and the loop's exit.
        conn.ungate()
        await reconcileTask.value
        #expect(rig.rowCalls.count == rowsBeforeRelease,
                "a cancelled reconcile must never fire worker/rows after teardown")
        // The occluded-obligation write is now a REAL observable: the
        // unit is alive, covered and mounted with visible rows
        // registered, so a reconcile that survived its cancellation
        // would have written exactly here.
        #expect(rig.model.workerWindows[SID] != nil,
                "the rebuilt unit is alive — the occluded assertion is meaningful")
        #expect(rig.model.workerWindows[SID]?.occludedPendingReads == nil,
                "occludedPendingReads must never be written by the dead loop")
    }

    /// ② A reconcile registered AFTER the teardown keeps its slot when
    /// the old loop ends: the defer clears only while the token matches.
    /// The replacement is held OBSERVABLY in flight (audit M4
    /// final-review round-2 blocker 2): its zero-row window parks on
    /// the replacement connection's wire BEFORE the dead loop's defer
    /// runs, so the slot assertion happens while the replacement still
    /// owns work — never after a completed replacement could have
    /// cleared its own slot.
    @MainActor
    @Test func deadReconcileNeverClearsReplacementSlot() async throws {
        let rig = try WorkerWindowRig(count: 4)
        try await rig.connectUnbounded()
        await rig.enter()
        let conn = rig.harness.factory.connection(0)
        let removed = try #require(rig.ids[1])

        // Park the FIRST reconcile's zero-row membership window.
        conn.gate("reply/worker/window/0")
        rig.dataset.set(rig.dataset.value.filter { $0["taskId"]?.string != removed })
        // Same cursor discipline as above: capture before the emission.
        let cursor = rig.harness.log.cursor()
        let undoSeq = (rig.model.engines[SID]?.seq ?? 0) + 1
        conn.emit(.sessionEvent(sessionEvent(
            "turn/undone", seq: undoSeq,
            payload: "\"messageIds\":{\"from\":1,\"to\":2}")))
        await rig.awaitEventConsumedUnbounded(undoSeq)
        _ = await rig.harness.log.next(after: cursor,
            matching: {
            $0.method == "reply/worker/window/0" && $0.stage == "parked"
            })
        let firstTask = try #require(rig.model.workerWindowReconcileTask(sessionId: SID))
        let firstToken = try #require(rig.model.workerWindows[SID]?.reconcile?.token)

        // Teardown: the revocation destroys the unit with the loop still
        // parked — its slot dies inside the unit.
        let original = conn.route
        conn.route = { method, params in
            method == "project/list" ? .array([]) : original(method, params)
        }
        await rig.model.refreshCatalog()
        #expect(rig.model.workerWindows[SID] == nil, "the unit must be destroyed")

        // Re-grant and re-enter BEFORE the dead loop ends. The
        // REPLACEMENT connection gates its own zero-row replies from
        // the moment it is minted, so the replacement reconcile parks
        // observably in flight — the exact in-flight state the token
        // contract exists for.
        conn.route = original
        rig.harness.factory.onMint = { connB in
            connB.gate("reply/worker/window/0")
        }
        try await rig.connectUnbounded()
        let connB = rig.harness.factory.connection(1)
        #expect(connB.ordinal > conn.ordinal,
                "the replacement connection is strictly newer")
        await rig.enter(owner: "panel-owner-2")
        // The cursor precedes the demand registration: the parked
        // zero-row this demand produces can only land after it.
        let cursorBeforeDemand = rig.harness.log.cursor()
        rig.model.reconcileWorkerWindowMembership(sessionId: SID)

        // The replacement reconcile parked IN FLIGHT — matched strictly
        // on the replacement connection's ordinal AND after the demand
        // cursor, so neither the dead connection's parked entry nor any
        // earlier traffic can ever satisfy the proof.
        _ = await rig.harness.log.next(after: cursorBeforeDemand,
            matching: {
            $0.method == "reply/worker/window/0" && $0.stage == "parked"
                && $0.connectionOrdinal == connB.ordinal
            })
        let replacementToken = try #require(rig.model.workerWindows[SID]?.reconcile?.token,
                                            "the replacement reconcile never registered")
        #expect(replacementToken != firstToken,
                "the replacement must carry a fresh token")
        let replacementTask = try #require(rig.model.workerWindowReconcileTask(sessionId: SID))

        // Release ONLY the dead connection's parked reply — the
        // replacement's own zero-row stays parked, provably in flight —
        // then join the dead loop's handle: its defer ran exactly when
        // the handle settled.
        conn.ungate("reply/worker/window/0")
        await firstTask.value
        #expect(connB.parkedCount() > 0,
                "the replacement reconcile is still parked in flight when the dead defer ran")
        #expect(rig.model.workerWindows[SID]?.reconcile?.token == replacementToken,
                "the dead loop's defer must never clear the replacement slot")

        // Only now release the replacement: it completes its round and
        // exits normally — joined as the completion witness, so the
        // final token state is a fact, not a scheduling leftover.
        connB.ungate()
        await replacementTask.value
    }

    /// ③ A late window reply of the dead generation never lands —
    /// driven through the exact hostile interleaving: the unit dies
    /// with its read parked, a SAME-session unit is re-created first
    /// (fresh generation), the new unit's own entry window completes,
    /// and only THEN is the dead reply released into the live scope.
    /// The dead reply must be dropped by generation fencing while the
    /// rebuilt unit's state and generation stay exactly intact.
    @MainActor
    @Test func lateWindowReplyOfDeadGenerationDrops() async throws {
        let rig = try WorkerWindowRig(count: 4)
        try await rig.connectUnbounded()
        await rig.enter()
        let conn = rig.harness.factory.connection(0)
        let generationBefore = try #require(rig.model.workerWindows[SID]?.generation)

        // Park the refresh window read, then destroy the unit through
        // the project revocation.
        conn.gate("reply/worker/window/30")
        let refresh = Task { await rig.model.loadWorkersPanel(sessionId: SID, force: true) }
        let cursor = rig.harness.log.cursor()
        _ = await rig.harness.log.next(after: cursor,
            matching: {
            $0.method == "reply/worker/window/30" && $0.stage == "parked"
            })

        let original = conn.route
        conn.route = { method, params in
            method == "project/list" ? .array([]) : original(method, params)
        }
        await rig.model.refreshCatalog()
        #expect(rig.model.workerWindows[SID] == nil, "the unit must be destroyed")

        // Re-grant and rebuild BEFORE the dead reply is released. The
        // rebuilt window must differ from the parked one — the dataset
        // loses its tail row — so a landed dead reply is distinguishable
        // from the new unit's own truth. `ungateFutureOnly` keeps the
        // parked old reply parked while letting the fresh entry read
        // answer immediately.
        conn.route = original
        let droppedTail = try #require(rig.ids.last)
        rig.dataset.set(rig.dataset.value.filter { $0["taskId"]?.string != droppedTail })
        conn.ungateFutureOnly("reply/worker/window/30")
        await rig.model.refreshCatalog()
        _ = await awaitSignal("re-granted", rig.model.$grantVerified) {
            $0.contains(PK)
        }
        rig.model.claimWorkerPanelSurface(sessionId: SID, owner: "panel-owner-2")
        await rig.model.loadWorkersPanel(sessionId: SID)
        let generationAfter = try #require(rig.model.workerWindows[SID]?.generation,
                                           "re-grant must mint a fresh unit")
        #expect(generationAfter != generationBefore,
                "generations are never reused across a destroy/recreate boundary")
        let rebuiltOrder = rig.model.workerWindowOrder(sessionId: SID)
        #expect(rebuiltOrder == rig.ids,
                "the rebuilt unit's ordering is its own read's truth")
        #expect(!rebuiltOrder.contains(droppedTail),
                "the rebuilt window genuinely differs from the parked dead one")

        // NOW release the dead reply into the live scope: the new unit
        // exists, so only the generation fencing can stop it. Awaiting
        // the refresh task is the exact completion witness — the reply
        // was delivered, the completion funnel ran and dropped it.
        conn.ungate()
        await refresh.value
        #expect(rig.model.workerWindowOrder(sessionId: SID) == rebuiltOrder,
                "the dead generation's reply must never overwrite the rebuilt ordering")
        #expect(!rig.model.workerWindowOrder(sessionId: SID).contains(droppedTail),
                "the dead reply's extra tail row must never land")
        #expect(rig.model.workerWindows[SID]?.generation == generationAfter,
                "the rebuilt unit's generation survives the dead reply untouched")
        let rowsAfter = rig.model.workerWindowRows[SID] ?? [:]
        #expect(rowsAfter[droppedTail] == nil,
                "the dead reply must never write its rows into the rebuilt unit")
    }
}

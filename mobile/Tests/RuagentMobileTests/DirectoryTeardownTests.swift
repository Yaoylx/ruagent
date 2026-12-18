import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

/// §5.5.7 Directory teardown: every drive waits on explicit task
/// handles or completion signals only — never a fixed duration, and
/// never through any helper that carries one.
@Suite struct DirectoryTeardownTests {

    /// ① An in-flight row read with a registered demand waiter, then
    /// dropProject: the wait resumes because the continuation was
    /// resumed, and the scripted connection's late row reply can neither
    /// recreate the unit nor write the row cache.
    @MainActor
    @Test func dropProjectResumesRowWaitersAndDropsLateReply() async throws {
        let rig = try SessionWindowRig(count: 4)
        try await rig.connectUnbounded()
        await rig.enter()
        let conn = rig.harness.factory.connection(0)
        let target = try #require(rig.ids.last)

        // Park the targeted row read on the wire, then join it through
        // the navigation demand path so a waiter continuation exists.
        conn.gate("session/list")
        let reading = Task { await rig.model.loadSession(projectKey: PK, sessionId: target) }
        let cursor = rig.harness.log.cursor()
        _ = await rig.harness.log.next(after: cursor,
            matching: {
            $0.method == "session/list" && $0.stage == "parked"
            })
        let joining = Task {
            await rig.model.resolveSessionForNavigation(projectKey: PK, sessionId: target)
        }
        // The waiter registration is observed as a FACT on the unit
        // itself — never a scheduling guess: the joining task's
        // continuation lands in the unit's rowWaiters before its own
        // suspension, so the unbounded signal is the exact proof the
        // revocation below has a live waiter to resume.
        _ = await awaitSignal("navigation waiter registered", rig.model.$projectDirectories) {
            ($0[PK]?.rowWaiters[target]?.isEmpty == false)
        }

        // Revoke the project: the catalog pass without it runs
        // dropProject, whose fixed teardown order removes the unit,
        // cancels the read and resumes the waiter.
        let original = conn.route
        conn.route = { method, params in
            method == "project/list" ? .array([]) : original(method, params)
        }
        await rig.model.refreshCatalog()
        #expect(!rig.model.grantVerified.contains(PK))
        #expect(rig.model.projectDirectories[PK] == nil,
                "the unit must be destroyed by the revocation")

        // The teardown already resumed the waiter continuation: the
        // navigation task RETURNS HERE, ahead of the dead reply's
        // release — its continuation could only have been woken by the
        // teardown itself because nothing else signals a dead unit's
        // waiters. Returning nil proves the re-check after the resume
        // found the revoked scope instead of serving stale rows.
        let resolved = await joining.value
        #expect(resolved == nil, "a revoked row can never resolve for navigation")

        // Only NOW release the dead read's reply: it lands in a scope
        // whose unit is already destroyed. Awaiting the read task is
        // the exact completion witness — the reply was delivered, the
        // completion funnel ran, found no unit and dropped the rows.
        conn.route = original
        conn.ungate()
        await reading.value

        // The late reply of the dead read landed in the meantime: the
        // unit must NOT have resurrected and the row cache stays empty.
        #expect(rig.model.projectDirectories[PK] == nil,
                "a late reply must never recreate the destroyed unit")
        #expect(rig.model.sessionSummary(for: target) == nil,
                "a late reply must never write the row cache")
    }

    /// ② clearServerState during an in-flight page read: the page task
    /// settles as CancellationError or its reply is dropped, and the
    /// unit does not exist afterwards.
    @MainActor
    @Test func clearServerStateCancelsInFlightPageRead() async throws {
        let rig = try SessionWindowRig(count: 35)
        try await rig.connectUnbounded()
        await rig.enter()
        let conn = rig.harness.factory.connection(0)

        // Start the manual bottom page and park it on the wire.
        conn.gate("session/list")
        let paging = Task { await rig.model.loadMoreSessions(projectKey: PK) }
        let cursor = rig.harness.log.cursor()
        _ = await rig.harness.log.next(after: cursor,
            matching: {
            $0.method == "session/list" && $0.stage == "parked"
            })
        let pageTask = try #require(rig.model.directoryPageReadTask(projectKey: PK),
                                    "the page read slot must be live")

        await rig.model.unpair()
        #expect(rig.model.projectDirectories[PK] == nil,
                "clearServerState must destroy every directory unit")

        // Release the parked reply so the read can leave its wire await,
        // then join the explicit task handle: the task settles — either
        // cancelled, or its reply delivered and DROPPED by the fencing
        // because the unit no longer exists. Both endings are the plan's
        // allowed outcomes; what must never happen is an install.
        conn.ungate()
        var taskError: Error?
        do {
            _ = try await pageTask.value
        } catch {
            taskError = error
        }
        if let taskError {
            #expect(taskError is CancellationError || taskError is KernelError,
                    "the page task must settle cancelled or transport-dead, got \(taskError)")
        }
        await paging.value
        let pagedIds = rig.ids.dropFirst(SessionWindowRig.pageSize)
        for id in pagedIds {
            #expect(rig.model.sessionSummary(for: id) == nil,
                    "a reply landing after teardown must never install row \(id)")
        }
    }

    /// ③ adopt on a same-identity reconnect: visible, entryPending and
    /// surfaceOwner survive, while the transport slots clear. The resend
    /// evidence is matched strictly against the NEW connection's ordinal
    /// (audit M4 final-review round-2 blocker 2): entries of the first
    /// connection can never satisfy the proof, and the reconnect-driven
    /// resend is distinguished from any read an explicit refreshCatalog
    /// would owe afterwards.
    @MainActor
    @Test func sameIdentityReconnectKeepsVisibilityAndClearsTransport() async throws {
        let rig = try SessionWindowRig(count: 4)
        try await rig.connectUnbounded()
        await rig.enter()
        let conn = rig.harness.factory.connection(0)

        // Park a fresh entry-style window read: entryPending stays
        // marked behind it, and the in-flight slot is live transport
        // state that the reconnect must clear.
        conn.gate("session/window")
        let rereading = Task {
            await rig.model.retryProjectDirectory(PK)
        }
        let cursor = rig.harness.log.cursor()
        _ = await rig.harness.log.next(after: cursor,
            matching: {
            $0.method == "session/window" && $0.stage == "parked"
            })
        rig.model.claimProjectSurface(projectKey: PK, owner: "surface-owner")
        let generationBefore = try #require(rig.model.projectDirectories[PK]?.generation)

        // The facts the resend proof is built on (audit blocker 2): the
        // cursor BEFORE the reconnect and the OLD connection's ordinal.
        // Any session/window the reconnect itself drives can only ever
        // appear after this cursor, on a strictly newer connection.
        let oldOrdinal = conn.ordinal
        let cursorBeforeReconnect = rig.harness.log.cursor()

        // Same host and device: adopt() resets transport only. The
        // reconnect verification re-reads surviving demands on the new
        // connection — that re-issue is itself the causal proof: it can
        // only happen because entryPending survived AND the dead
        // connection's single-flight slot was cleared (otherwise the
        // re-issued read would coalesce into the parked ghost).
        await rig.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        _ = await awaitSignal("re-verified", rig.model.$grantVerified) {
            $0.contains(PK)
        }

        let unit = try #require(rig.model.projectDirectories[PK],
                                "the unit survives a same-identity reconnect")
        #expect(unit.generation == generationBefore,
                "the unit identity is the SAME one — it was never destroyed")
        #expect(rig.model.visibleProjects.contains(PK), "visible survives")
        #expect(rig.model.isProjectSurfaceOwner(projectKey: PK, owner: "surface-owner"),
                "the surface owner survives")

        // The reconnect-driven resend, proven by ordinal and cursor
        // facts rather than by a bare search over every entry: strictly
        // newer connection than the old one, strictly after the
        // pre-reconnect cursor — entries of the FIRST connection can
        // never satisfy this predicate no matter how many it sent.
        let newConnection = rig.harness.factory.connection(1)
        #expect(newConnection.ordinal > oldOrdinal,
                "the replacement connection's ordinal is strictly newer")
        let resend = await rig.harness.log.next(after: cursorBeforeReconnect,
            matching: {
            $0.method == "session/window"
                && $0.connectionOrdinal == newConnection.ordinal
                && $0.stage == "sent"
            })
        #expect(resend.connectionOrdinal == newConnection.ordinal,
                "the resend belongs to the replacement connection exactly")

        // Distinguish the reconnect-driven resend from an explicit
        // refresh: the resend above was observed BEFORE this refresh
        // was even invoked, so it cannot be the refresh's own read.
        // The snapshot window between the two cursors must contain the
        // resend exactly — anything the explicit refresh itself owes
        // lands strictly after the second cursor and is a separate read.
        let cursorBeforeExplicitRefresh = rig.harness.log.cursor()
        await rig.model.refreshCatalog()
        let entries = rig.harness.log.snapshot()
        let resendInsideReconnectWindow = entries.enumerated().contains {
            $0.offset >= cursorBeforeReconnect
                && $0.offset < cursorBeforeExplicitRefresh
                && $0.element.method == "session/window"
                && $0.element.connectionOrdinal == newConnection.ordinal
                && $0.element.stage == "sent"
        }
        #expect(resendInsideReconnectWindow,
                "the reconnect resend is causally distinct from any explicit refresh read")

        conn.ungate()
        newConnection.ungate()
        await rereading.value
    }
}

import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

/// iphone event acceptance (M2 D3): an event the snapshot already
/// CONTAINS (seq <= the snapshot's seq, replayed through the held
/// release) is not accepted — it must not rewrite the history window
/// nor cost a history read. A genuinely new undo still does both.
///
/// Driven through the REAL production path: view → the gated
/// session/attach parks, the duplicate and a sentinel are emitted into
/// `held` in order, ungate → installSnapshot → release replays both.
/// The sentinel's ingestion proves the duplicate was processed first
/// (one ordered stream), so the revision/count assertions afterwards
/// are exact — never a timing guess.
///
/// Synchronization: every wait is a completion signal of the driven
/// work itself — the parked request's wire entry, the publisher of the
/// state the work produces, the ordered reply entry of the very
/// request under test. Nothing in this file waits for a fixed length
/// of time, and no negative assertion is decided by silence: the
/// negative count proof is exact because the control undo's own read
/// is fully observed — sent AND replied — before counting.
@Suite("event acceptance")
@MainActor
struct EventAcceptanceTests {

    /// Boot the harness and view the fixture session with the attach
    /// gated. Returns once the attach is provably parked in the gate.
    private func bootGated(
        _ harness: (model: AppModel, store: MemorySecretStore,
                    factory: ConnectionFactory, log: EventLog)
    ) async -> (viewTask: Task<Void, Never>, connection: FakeConnection) {
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await harness.model.openProject(PK)
        let listed = await awaitSignal("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        #expect(listed, "sessions listed signal succeeded")
        let connection = harness.factory.connection(0)
        let session = harness.model.sessions[PK]!.first!
        connection.gate("session/attach")
        let viewTask = Task { @MainActor in
            await harness.model.view(session: session, projectKey: PK)
        }
        // The attach entering the gate is the deterministic proof the
        // view flow reached the in-flight subscription — the held
        // events are emitted strictly after that. The wire entry IS
        // the completion signal; it exists only on this connection.
        let parked = await harness.log.next(after: 0) {
            $0.method == "session/attach" && $0.stage == "parked"
        }
        #expect(parked.connectionOrdinal == connection.ordinal,
                "the parked attach belongs to the boot connection")
        return (viewTask, connection)
    }

    @Test func duplicateUndoReplayedThroughReleaseRewritesNothing() async throws {
        let harness = makeHarness()
        let boot = await bootGated(harness)
        // seq = SNAPSEQ: the snapshot already contains this undo.
        boot.connection.emit(.sessionEvent(sessionEvent("turn/undone", seq: SNAPSEQ, payload: """
            "turnId":"t-old","text":"old input","messageIds":{"from":2,"to":4}
            """)))
        // The sentinel (a NEW durable event) travels the same ordered
        // stream after the duplicate: observing its ingestion proves
        // the duplicate was fully processed before it.
        boot.connection.emit(.sessionEvent(sessionEvent("turn/started", seq: SNAPSEQ + 1, payload: """
            "turnId":"t-sentinel","text":"sentinel","startedAtMs":1795691002400
            """)))
        boot.connection.ungate()
        let sentineled = await awaitSignal("sentinel ingested after the duplicate", harness.model.$engines) {
            ($0[SID]?.seq ?? 0) >= SNAPSEQ + 1
        }
        #expect(sentineled, "sentinel ingestion signal succeeded")
        await boot.viewTask.value
        let revision = harness.model.windows[SID]?.revision ?? 0
        // A duplicate is not accepted: no undo rewrite — the window
        // revision does not move.
        #expect(revision == 0,
                "a duplicate turn/undone must not bump the window revision, got \(revision)")
        // The first page landing is a state signal: at that point the
        // one legitimate read of the install is fully accounted, so the
        // sent count is exact rather than sampled.
        let firstPage = await awaitSignal("first history page landed", harness.model.$history) {
            !($0[SID] ?? []).isEmpty
        }
        #expect(firstPage, "first history page signal succeeded")
        let settled = harness.log.count(of: "session/history")
        let cursor = harness.log.cursor()

        // Control: a NEW undo IS accepted — the rewrite fires, the
        // revision moves and exactly one more history read goes out.
        boot.connection.emit(.sessionEvent(sessionEvent("turn/undone", seq: SNAPSEQ + 2, payload: """
            "turnId":"t-new","text":"new input","messageIds":{"from":2,"to":4}
            """)))
        let ingested = await awaitSignal("new undo ingested", harness.model.$engines) {
            ($0[SID]?.seq ?? 0) >= SNAPSEQ + 2
        }
        #expect(ingested, "control undo ingestion signal succeeded")
        // The completion signal of the control undo's OWN read: the
        // reply entry strictly after the emission cursor is proof the
        // request was both sent and answered — everything the accepted
        // event owes has fully happened when this resumes.
        let replied = await harness.log.next(after: cursor) {
            $0.method == "session/history" && $0.stage == "replied"
        }
        #expect(replied.method == "session/history" && replied.stage == "replied",
                "the control undo's history read was sent and replied")
        #expect(harness.log.count(of: "session/history") == settled + 1,
                "exactly one history read belongs to the accepted undo — the duplicate owed none (settled at \(settled), now \(harness.log.count(of: "session/history")))")
        #expect(harness.model.windows[SID]?.revision == 1,
                "exactly the control undo rewrote the window, revision \(harness.model.windows[SID]?.revision ?? -1)")
    }
}

import Combine
import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

/// §M4-2 derived-publisher contract: the replay is the value current at
/// SUBSCRIPTION time — never the formation-time snapshot — followed by
/// one emission per write of the projection (including a rewrite of
/// identical content) and no emission for unrelated unit writes.
/// Every wait is the unbounded completion signal of the write itself.
@Suite("derived projection publisher contract")
@MainActor
struct ProjectionPublisherTests {

    /// A synchronous first-value recorder: subscription itself is the
    /// completion — the Deferred replay must already have landed when
    /// `sink` returns, or the contract is broken.
    private final class Recorder<V> {
        private(set) var emissions: [V] = []
        private var cancellable: AnyCancellable?

        func subscribe(_ publisher: some Publisher<V, Never>) {
            cancellable = publisher.sink { [self] value in
                emissions.append(value)
            }
        }
    }

    private func workerRow(_ taskId: String) throws -> Wire.WorkerRow {
        let source = try #require(try fixtureJSON("worker-rows.json").array?.first)
        guard case var .object(row) = source else { throw KernelError.invalidResponse }
        row["taskId"] = .string(taskId)
        return try JSONDecoder().decode(Wire.WorkerRow.self,
                                        from: JSONEncoder().encode(JSONValue.object(row)))
    }

    @Test func sessionOrderPublisherReplaysSubscriptionTimeValue() async throws {
        let harness = makeHarness()
        let model = harness.model

        // Form the publisher FIRST, then advance the model, then
        // subscribe: the replay must be the value current at
        // subscription time — the defect was an eager Just freezing
        // the formation-time snapshot.
        let publisher = model.sessionOrderPublisher
        model.writeDirectoryOrderForTesting(projectKey: PK, ids: ["session-a"])
        let recorder = Recorder<[String: [String]]>()
        recorder.subscribe(publisher)
        #expect(recorder.emissions.count == 1,
                "the replay lands synchronously with the subscription")
        #expect(recorder.emissions.first == [PK: ["session-a"]],
                "the replay is the subscription-time value, not the formation-time [:]")

        // A write of identical content still emits — the erased
        // @Published table fired per write, never per change.
        model.writeDirectoryOrderForTesting(projectKey: PK, ids: ["session-a"])
        #expect(recorder.emissions.count == 2,
                "a same-value rewrite still emits")

        // A mutation of an unrelated unit field emits nothing.
        model.mutateDirectoryUnitForTesting(projectKey: PK) { unit in
            unit.layoutStamp = 42
        }
        #expect(recorder.emissions.count == 2,
                "an unrelated unit write never emits")

        // A genuinely different write emits the new value.
        model.writeDirectoryOrderForTesting(projectKey: PK, ids: ["session-a", "session-b"])
        #expect(recorder.emissions.count == 3)
        #expect(recorder.emissions.last == [PK: ["session-a", "session-b"]])
    }

    @Test func workerWindowOrdersPublisherReplaysSubscriptionTimeValue() async throws {
        let harness = makeHarness()
        let model = harness.model

        let publisher = model.workerWindowOrdersPublisher
        model.writeWorkerWindowOrderForTesting(sessionId: SID, ids: ["task-a"])
        let recorder = Recorder<[String: [String]]>()
        recorder.subscribe(publisher)
        #expect(recorder.emissions.count == 1,
                "the replay lands synchronously with the subscription")
        #expect(recorder.emissions.first == [SID: ["task-a"]],
                "the replay is the subscription-time value, not the formation-time [:]")

        model.writeWorkerWindowOrderForTesting(sessionId: SID, ids: ["task-a"])
        #expect(recorder.emissions.count == 2,
                "a same-value rewrite still emits")

        model.mutateWorkerWindowUnitForTesting(sessionId: SID) { unit in
            unit.layoutStamp = 7
        }
        #expect(recorder.emissions.count == 2,
                "an unrelated unit write never emits")

        model.writeWorkerWindowOrderForTesting(sessionId: SID, ids: ["task-a", "task-b"])
        #expect(recorder.emissions.count == 3)
        #expect(recorder.emissions.last == [SID: ["task-a", "task-b"]])
    }

    @Test func workerWindowRowsPublisherReplaysSubscriptionTimeValue() async throws {
        let harness = makeHarness()
        let model = harness.model
        let rowA = try workerRow("task-a")
        let rowB = try workerRow("task-b")

        let publisher = model.workerWindowRowsPublisher
        model.writeWorkerWindowRowsForTesting(sessionId: SID, rows: ["task-a": rowA])
        let recorder = Recorder<[String: [String: Wire.WorkerRow]]>()
        recorder.subscribe(publisher)
        #expect(recorder.emissions.count == 1,
                "the replay lands synchronously with the subscription")
        #expect(recorder.emissions.first == [SID: ["task-a": rowA]],
                "the replay is the subscription-time value, not the formation-time [:]")

        model.writeWorkerWindowRowsForTesting(sessionId: SID, rows: ["task-a": rowA])
        #expect(recorder.emissions.count == 2,
                "a same-value rewrite still emits")

        model.mutateWorkerWindowUnitForTesting(sessionId: SID) { unit in
            unit.eventClock = 3
        }
        #expect(recorder.emissions.count == 2,
                "an unrelated unit write never emits")

        model.writeWorkerWindowRowsForTesting(sessionId: SID, rows: ["task-a": rowA, "task-b": rowB])
        #expect(recorder.emissions.count == 3)
        #expect(recorder.emissions.last == [SID: ["task-a": rowA, "task-b": rowB]])
    }

    /// The production-path half of the contract (audit M4 final-review
    /// round-2 blocker 2): NO ForTesting write entry anywhere. The
    /// publishers are captured BEFORE the model advances; real traffic —
    /// openProject / loadWorkersPanel / refreshCatalog /
    /// loadWorkersPanel(force:) — builds and rewrites the projections,
    /// and surface-owner/visible-row mutations are the unrelated writes.
    @Test func productionTrafficDrivesAllThreePublishers() async throws {
        let rig = try WorkerWindowRig(count: 4)
        let model = rig.model

        // Capture all three publishers BEFORE any traffic: the replay
        // must still be the subscription-time value, not this
        // formation-time empty state.
        let orderPublisher = model.sessionOrderPublisher
        let ordersPublisher = model.workerWindowOrdersPublisher
        let rowsPublisher = model.workerWindowRowsPublisher

        try await rig.connectUnbounded()
        await rig.enter()
        // The list screen is visible: refreshCatalog re-reads visible
        // projects only, and the rewrite arm below depends on that.
        await model.setProjectVisible(PK, true)

        let orderRecorder = Recorder<[String: [String]]>()
        let ordersRecorder = Recorder<[String: [String]]>()
        let rowsRecorder = Recorder<[String: [String: Wire.WorkerRow]]>()
        orderRecorder.subscribe(orderPublisher)
        ordersRecorder.subscribe(ordersPublisher)
        rowsRecorder.subscribe(rowsPublisher)

        // Subscription-time replays: exactly one synchronous emission
        // each, carrying the truth the production reads installed.
        #expect(orderRecorder.emissions.count == 1,
                "the session-order replay lands synchronously")
        #expect(orderRecorder.emissions.first == model.sessionOrder,
                "the replay is the subscription-time production value")
        #expect((orderRecorder.emissions.first?[PK] ?? []).isEmpty == false,
                "the production path built a non-empty ordering before subscription")
        #expect(ordersRecorder.emissions.count == 1,
                "the worker-orders replay lands synchronously")
        #expect(ordersRecorder.emissions.first?[SID] == rig.ids,
                "the replay carries the production entry window's ordering")
        #expect(rowsRecorder.emissions.count == 1,
                "the worker-rows replay lands synchronously")
        #expect(rowsRecorder.emissions.first?[SID]?.count == rig.dataset.value.count,
                "the replay carries the production entry window's row table")

        // Unrelated production writes — the surface owner and the
        // visible-row registration carry no write signal of their own:
        // nothing may emit for either.
        model.claimWorkerPanelSurface(sessionId: SID, owner: "panel-owner")
        model.setVisibleWorkerRows(sessionId: SID, owner: "panel-owner",
                                   ids: Set([try #require(rig.ids.first)]))
        #expect(orderRecorder.emissions.count == 1,
                "an unrelated surface write never emits on the session ordering")
        #expect(ordersRecorder.emissions.count == 1,
                "an unrelated surface write never emits on the worker ordering")
        #expect(rowsRecorder.emissions.count == 1,
                "an unrelated surface write never emits on the worker rows")

        // A same-content rewrite through the PRODUCTION refresh paths:
        // the dataset never changed, so the windows re-install identical
        // content — and the write-per-write contract still emits. The
        // count is a lower bound: legitimate production traffic of the
        // same scope may add further writes, but every emission must
        // carry the one true value.
        await model.refreshCatalog()
        await model.loadWorkersPanel(sessionId: SID, force: true)
        #expect(orderRecorder.emissions.count >= 2,
                "the production directory rewrite emits even with identical content")
        #expect(orderRecorder.emissions.allSatisfy { $0[PK] == model.sessionOrder[PK] },
                "every emission carries the production ordering")
        #expect(ordersRecorder.emissions.count >= 2,
                "the production window rewrite emits even with identical content")
        #expect(ordersRecorder.emissions.allSatisfy { $0[SID] == rig.ids },
                "every emission carries the production worker ordering")
        #expect(rowsRecorder.emissions.count >= 2,
                "the production row rewrite emits even with identical content")
        #expect(rowsRecorder.emissions.allSatisfy {
            $0[SID]?.count == rig.dataset.value.count
        }, "every emission carries the production row table")
    }

    /// The event-driven half of the contract: the write lands on a
    /// subscription that provably exists BEFORE the write — the
    /// synchronous sink IS the subscription, established inline on this
    /// same thread before the write runs (audit M4 final-review round-2
    /// blocker 2: the previous version spawned a Task whose first run
    /// was never ordered against the write, and no yield/sleep may ever
    /// substitute for that ordering).
    @Test func orderingWriteSignalsAreObservedAfterSynchronousSubscription() async throws {
        let harness = makeHarness()
        let model = harness.model

        // The subscription is synchronous: sink returns only after the
        // publisher chain is live, so the write below can never precede
        // the subscription by any scheduling order — there IS no race.
        let recorder = Recorder<[String: [String]]>()
        recorder.subscribe(model.sessionOrderPublisher)
        #expect(recorder.emissions.count == 1,
                "the replay already landed — the subscription provably exists")
        model.writeDirectoryOrderForTesting(projectKey: PK, ids: ["late-session"])
        #expect(recorder.emissions.count == 2,
                "the write signal reaches the already-subscribed stream")
        #expect(recorder.emissions.last?[PK] == ["late-session"],
                "the emission carries the write's own value")
    }
}

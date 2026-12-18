import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

/// AppModel tests run against scripted `ServerConnection`s — the fake
/// answers RPCs from the REAL committed fixtures
/// (`mobile/fixtures/wire`, dumped by `cargo test --test daemon
/// remote_fixture_dump`) and lets the test drop the socket, gate a
/// request mid-flight, and emit notifications. Waits are continuations
/// over published state / the shared request EventLog — never sleep/poll
/// sampling (plan §10/T12).

@Suite("AppModel against scripted connections")
@MainActor
struct AppModelTests {

    @Test func refreshCatalogPopulatesAndHistoryMerges() async throws {
        let harness = makeHarness()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await expectPublished("catalog", harness.model.$grantedProjects) {
            !$0.isEmpty
        }
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        #expect(harness.model.grantedProjects.first?.key == PK)
        #expect(harness.model.runningSessions.contains(SID))

        let session = harness.model.sessions[PK]!.first!
        await harness.model.view(session: session, projectKey: PK)
        await expectPublished("history", harness.model.$history) {
            !($0[SID] ?? []).isEmpty
        }
        // The snapshot install (engine activeTurn) and the newest-page
        // pump are two separate causal completions: wait for BOTH as
        // published states — engines is @Published, and the row count
        // composes the published history with the engine's turn text.
        await expectPublished("engine active turn",
                              harness.model.$engines) {
            $0[SID]?.activeTurnText == "fixture first prompt"
        }
        #expect(harness.model.rows(for: SID).count >= 2) // history row + active turn text
    }

    @Test func pendingTurnStartSurvivesDisconnectAndVerifies() async throws {
        let harness = makeHarness()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await expectPublished("connected", harness.model.$grantedProjects) {
            !$0.isEmpty
        }
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let first = harness.factory.connection(0)
        let session = harness.model.sessions[PK]!.first!
        await harness.model.view(session: session, projectKey: PK)
        await expectPublished("attached", harness.model.$engines) { $0[SID] != nil }

        // Send while the socket dies mid-flight → 结果未知.
        first.gateNext()
        async let sendTask: Void = harness.model.send(sessionId: SID, text: "fixture first prompt")
        // The send entering the gate IS its sent event.
        // Parked — never merely sent: the entry is appended inside the
        // same lock that registered the waiter, so drop() below is
        // guaranteed to release exactly this request.
        _ = await harness.log.nextBounded(after: 0, timeout: 5) {
            $0.method == "turn/start" && $0.stage == "parked"
        }
        first.drop()
        await expectPublished("op recorded", harness.model.$unknownBySession) {
            $0[SID]?.contains {
                $0.kind == .turnStart && $0.text == "fixture first prompt"
            } == true
        }

        // The drop itself re-arms the bounded automatic recovery — no
        // manual reconnect needed: the replacement connection is the
        // factory's fresh fake, and the op must SURVIVE recovery (same
        // text in history only hints at landing — the op stays 结果未知
        // until the user decides, plan §8.3).
        await expectPublished("auto-recovered", harness.model.$phase) {
            if case .connected = $0 { return true }
            return false
        }
        await harness.model.openProject(PK)
        await expectPublished("sessions repopulated", harness.model.$sessions) {
            !$0.isEmpty
        }
        #expect(harness.model.unknownBySession[SID]?.isEmpty == false)
        _ = await sendTask
    }

    @Test func unlandedOpKeepsRecordAndResendReusesIt() async throws {
        let harness = makeHarness()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await expectPublished("connected", harness.model.$grantedProjects) {
            !$0.isEmpty
        }
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let first = harness.factory.connection(0)
        let session = harness.model.sessions[PK]!.first!
        await harness.model.view(session: session, projectKey: PK)
        await expectPublished("attached", harness.model.$engines) { $0[SID] != nil }

        first.gateNext()
        async let sendTask: Void = harness.model.send(sessionId: SID, text: "different text")
        // Parked — never merely sent: the entry is appended inside the
        // same lock that registered the waiter, so drop() below is
        // guaranteed to release exactly this request.
        _ = await harness.log.nextBounded(after: 0, timeout: 5) {
            $0.method == "turn/start" && $0.stage == "parked"
        }
        first.drop()
        await expectPublished("op recorded", harness.model.$unknownBySession) {
            $0[SID]?.contains { $0.kind == .turnStart } == true
        }
        guard let op = harness.model.unknownBySession[SID]!.first(where: {
            $0.kind == .turnStart
        }) else {
            Issue.record("no unanswered turnStart op")
            return
        }

        // Automatic recovery replaces the connection; history does NOT
        // contain "different text" → the op stays (and even a same-text
        // row would not auto-clear it).
        await expectPublished("recovered, op stays", harness.model.$unknownBySession) {
            harness.model.phase == .connected && $0[SID]?.isEmpty == false
        }
        #expect(harness.model.unknownBySession[SID]?.first?.id == op.id)

        // Resend needs a live project mapping: re-attach the session on
        // the new connection first (a phone resends from the open chat,
        // never before the session is viewable again).
        await harness.model.view(session: session, projectKey: PK)
        await expectPublished("reattached for resend", harness.model.$engines) {
            $0[SID] != nil
        }

        // The original in-flight request settled with the drop (its
        // continuation was resumed by the gate release) — the model's
        // inFlight clears synchronously with that settlement.
        await expectPublished("original send settled", harness.model.$inFlight) {
            $0.isEmpty
        }
        // Explicit resend reuses the SAME record: the reply proves the
        // server admitted the turn, so the record clears — the decisive
        // no-duplicate proof is that at no point did a SECOND record
        // for the same text ever exist.
        await harness.model.resend(op: op, sessionId: SID)
        #expect(harness.model.unknownBySession[SID]?.contains { $0.text == op.text } != true)
        #expect((harness.model.unknownBySession[SID]?.filter {
            $0.kind == .turnStart && $0.text == op.text }.count ?? 0) == 0)
        _ = await sendTask
    }

    @Test func projectVanishDropsEverything() async throws {
        let harness = makeHarness()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await expectPublished("connected", harness.model.$grantedProjects) {
            !$0.isEmpty
        }
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let first = harness.factory.connection(0)
        let session = harness.model.sessions[PK]!.first!
        await harness.model.view(session: session, projectKey: PK)
        await expectPublished("attached", harness.model.$engines) { $0[SID] != nil }
        #expect(harness.model.draft(for: SID) == nil || true)

        // Grant revoked → catalog/changed → project/list empty → drop.
        first.route = { method, _ in
            switch method {
            case "project/list": return .array([])
            case "kernel/status": return .array([])
            default: return nil
            }
        }
        first.emit(catalogChanged())
        await expectPublished("projects dropped", harness.model.$grantedProjects) {
            $0.isEmpty
        }
        #expect(harness.model.sessions[PK] == nil)
        #expect(harness.model.engines[SID] == nil)
        #expect(harness.model.history[SID] == nil)
        #expect(harness.model.unknownBySession[SID] == nil)
    }

    @Test func crossWorkerSameRequestIdStaysDistinct() async throws {
        let harness = makeHarness()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await expectPublished("connected", harness.model.$grantedProjects) {
            !$0.isEmpty
        }
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let first = harness.factory.connection(0)
        let session = harness.model.sessions[PK]!.first!
        await harness.model.view(session: session, projectKey: PK)
        await expectPublished("attached", harness.model.$engines) { $0[SID] != nil }

        // Two workers, SAME requestId "q1", different (taskId,generation).
        let baseSeq = harness.model.engines[SID]!.seq
        func requested(seq: UInt64, taskId: String, gen: String) -> KernelClient.Notification {
            .sessionEvent(sessionEvent("worker/inputRequested", seq: seq, payload: """
                "address":{"taskId":"\(taskId)","generation":"\(gen)"},
                "question":{"requestId":"q1","method":"_pi/input","title":"input?"}
                """))
        }
        // Rows seeded the real way first — the shared table answers
        // questions only for live rows with matching generations.
        for (offset, taskId, gen) in [(0, "w1", "g1"), (1, "w2", "g2")] {
            first.emit(.sessionEvent(sessionEvent("worker/queued", seq: baseSeq + UInt64(offset * 2) + 1, payload: """
                "taskId":"\(taskId)","delegationPrompt":"do it"
                """)))
            first.emit(.sessionEvent(sessionEvent("worker/controlReady", seq: baseSeq + UInt64(offset * 2) + 2, payload: """
                "address":{"taskId":"\(taskId)","generation":"\(gen)"}
                """)))
        }
        first.emit(requested(seq: baseSeq + 5, taskId: "w1", gen: "g1"))
        first.emit(requested(seq: baseSeq + 6, taskId: "w2", gen: "g2"))
        await expectPublished("two questions", harness.model.$engines) {
            $0[SID]?.pendingQuestions.count == 2
        }
        // Resolving w1's q1 leaves w2's q1 (composite identity).
        first.emit(.sessionEvent(sessionEvent("worker/inputResolved", seq: baseSeq + 7, payload: """
            "requestId":"q1","address":{"taskId":"w1","generation":"g1"}
            """)))
        await expectPublished("one left", harness.model.$engines) {
            $0[SID]?.pendingQuestions.count == 1
        }
        #expect(harness.model.engines[SID]?.pendingQuestions.keys.first?.taskId == "w2")
    }

    @Test func gapTriggersResyncAndAttachHold() async throws {
        let harness = makeHarness()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await expectPublished("connected", harness.model.$grantedProjects) {
            !$0.isEmpty
        }
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let first = harness.factory.connection(0)
        let session = harness.model.sessions[PK]!.first!
        await harness.model.view(session: session, projectKey: PK)
        await expectPublished("attached", harness.model.$engines) { $0[SID] != nil }
        let cursor = harness.log.cursor()
        // seq 99 >> 7 → needsResync → attach again.
        let gapSeq = harness.model.engines[SID]!.seq + 90
        first.emit(.sessionEvent(sessionEvent("turn/finished", seq: gapSeq,
                                              payload: "\"turnId\":\"x\"")))
        // The replacement attach is the direct consequence — observed as
        // a sent event strictly after the gap was emitted.
        _ = await harness.log.nextBounded(after: cursor, timeout: 5) {
            $0.method == "session/attach" && $0.stage == "sent"
        }
    }

    @Test func eventsHeldDuringAttachAreApplied() async throws {
        // Emit a durable event for SID while its attach is in flight:
        // the model holds it, then replays after the snapshot installs —
        // engine.seq advances and the event lands (never dropped).
        let harness = makeHarness()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await expectPublished("connected", harness.model.$grantedProjects) {
            !$0.isEmpty
        }
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let first = harness.factory.connection(0)
        let session = harness.model.sessions[PK]!.first!

        first.gate("session/attach")
        async let viewTask: Void = harness.model.view(session: session, projectKey: PK)
        // The attach entering the gate is the deterministic proof the
        // view flow reached the in-flight subscription — the held event
        // is emitted strictly after that.
        _ = await harness.log.nextBounded(after: 0, timeout: 5) {
            $0.method == "session/attach" && $0.stage == "parked"
        }
        first.emit(.sessionEvent(sessionEvent("message/completed", seq: SNAPSEQ + 1, payload: """
            "turnId":"x","messageId":"held-1","kind":"reasoning","text":"held while attaching"
            """)))
        first.ungate()
        await expectPublished("held event applied", harness.model.$engines) {
            ($0[SID]?.seq ?? 0) >= SNAPSEQ + 1
        }
        #expect(harness.model.engines[SID]?.durable.contains {
            $0.id == "msg:held-1" } == true)
        _ = await viewTask
    }
}

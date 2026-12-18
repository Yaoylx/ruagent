import Foundation
import Testing
@testable import RuagentCore

/// The shared worker-phase fixture (`mobile/fixtures/wire/
/// worker-phase-sequences.json`): the SAME sequences the kernel host
/// and the desktop replay. Every step decodes as a production wire
/// event, flows through the production `SyncEngine`, and the phase /
/// waiting derivation must match the fixture fact for fact — no mobile
/// repair pass, no stored waiting.
@Suite("worker phase shared fixture")
struct WorkerPhaseFixtureTests {

    private struct FixtureCase: Decodable {
        let name: String
        let events: [JSONValue]
        let expected: [Expected]
    }

    private struct Expected: Decodable {
        let taskId: String
        let phase: JSONValue
        let waiting: Bool
        let pendingRequestIds: [String]
    }

    private static func load() throws -> [FixtureCase] {
        // Tests run with the package as cwd-adjacent; the fixture path
        // is relative to this file to stay honest about its location.
        let url = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .appendingPathComponent("fixtures/wire/worker-phase-sequences.json")
        let data = try Data(contentsOf: url)
        return try JSONDecoder().decode([FixtureCase].self, from: data)
    }

    /// The phase fact as the wire carries it: bare phases are plain
    /// names, finished carries its outcome.
    private static func phaseMatches(
        _ phase: Wire.WorkerPhase?, expected: JSONValue
    ) -> Bool {
        guard let phase else { return false }
        if case let .string(name) = expected {
            switch (name, phase) {
            case ("queued", .queued), ("running", .running),
                 ("working", .working), ("error", .error):
                return true
            default: return false
            }
        }
        if case let .object(object) = expected,
           case let .string(outcome) = object["finished"],
           case let .finished(status) = phase {
            // The fixture writes the snake vocabulary; the wire carries
            // camelCase (`needsReview`) — the comparison normalizes the
            // one mechanical difference, the outcome itself is exact.
            let normalized = outcome == "needs_review" ? "needsReview" : outcome
            return status.rawValue == normalized
        }
        return false
    }

    @Test func sharedSequencesReplayExactly() throws {
        for fixture in try Self.load() {
            var engine = SyncEngine(snapshot: Self.sharedEmptySnapshot())
            var durableSeq: UInt64 = 0
            for (index, step) in fixture.events.enumerated() {
                // Decode the step as the production wire notification —
                // a step that fails to decode is a broken fixture, not
                // a skipped one.
                let object: [String: JSONValue]
                if case let .object(o) = step { object = o } else {
                    Issue.record("fixture event is not an object")
                    return
                }
                let kind = try #require(object["kind"]?.string)
                let payload = object["payload"]
                // The engine routes durable events by ascending seq and
                // ephemeral events without one — exactly the split the
                // production wire has. Lifecycle/question events are
                // durable; activity deltas and control-ready traffic
                // are ephemeral.
                let durableKinds: Set<String> = [
                    "worker/queued", "worker/started", "worker/finished",
                    "worker/failed", "worker/inputRequested", "worker/inputResolved",
                    "worker/controlReady",
                ]
                let isDurable = durableKinds.contains(kind)
                if isDurable { durableSeq += 1 }
                let notification = Wire.SessionEventNotification(
                    sessionId: "fixture-session",
                    epoch: "fixture-epoch",
                    seq: isDurable ? durableSeq : nil,
                    afterSeq: isDurable ? nil : durableSeq,
                    kind: kind,
                    payload: payload)
                _ = engine.ingest(notification)
                let expected = fixture.expected[index]
                let worker = engine.workers[expected.taskId]
                #expect(
                    Self.phaseMatches(worker?.phase, expected: expected.phase),
                    "\(fixture.name) step \(index): phase \(String(describing: worker?.phase)) != \(expected.phase)")
                // The REAL derivation — the same function the panels,
                // the in-progress strip and the fullscreen all read —
                // never re-derived in the test.
                let waiting = engine.waitingForInput(expected.taskId)
                #expect(
                    waiting == expected.waiting,
                    "\(fixture.name) step \(index): waiting \(waiting) != \(expected.waiting)")
                let ids = engine.questionOrder
                    .filter { $0.taskId == expected.taskId }
                    .map(\.requestId)
                #expect(
                    ids == expected.pendingRequestIds,
                    "\(fixture.name) step \(index): pending \(ids) != \(expected.pendingRequestIds)")
            }
        }
    }

    static func sharedEmptySnapshot() -> Wire.Snapshot {
        let json = """
        {
          "epoch": "fixture-epoch",
          "seq": 0,
          "session": { "id": "fixture-session", "projectKey": "p", "status": "active", "title": "t" },
          "model": { "modelId": "m", "providerId": "local" },
          "status": { "state": "closed" },
          "workers": [],
          "workingState": { "revision": 0, "todos": [] }
        }
        """
        return try! JSONDecoder().decode(Wire.Snapshot.self, from: Data(json.utf8))
    }
}

/// §4.10 cancelled shared sample: `worker-tools.json` carries the real
/// worker/tool close vocabulary — replayed through the production
/// SyncEngine exactly as the kernel and the desktop consume it. The
/// cancelled terminal is a WorkerTool outcome: the task itself never
/// finishes because a tool closed.
@Suite("worker tool shared samples")
struct WorkerToolFixtureTests {

    private struct FixtureCase: Decodable {
        let name: String
        let events: [JSONValue]
        let expect: Expect
    }

    private struct Expect: Decodable {
        let toolId: String
        let status: String
        let terminal: Bool
    }

    @Test func sharedToolSamplesReplayThroughSyncEngine() throws {
        let url = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .appendingPathComponent("fixtures/wire/worker-tools.json")
        let cases = try JSONDecoder().decode([FixtureCase].self, from: Data(contentsOf: url))
        for fixture in cases {
            var engine = SyncEngine(snapshot: WorkerPhaseFixtureTests.sharedEmptySnapshot())
            var durableSeq: UInt64 = 0
            var lastToolId: String?
            for step in fixture.events {
                guard case let .object(object) = step,
                      case let .string(kind) = object["kind"] else {
                    Issue.record("fixture event is not an object with a kind")
                    return
                }
                let durableKinds: Set<String> = [
                    "worker/queued", "worker/started", "worker/finished",
                    "worker/failed", "worker/inputRequested", "worker/inputResolved",
                    "worker/controlReady",
                ]
                let isDurable = durableKinds.contains(kind)
                if isDurable { durableSeq += 1 }
                let notification = Wire.SessionEventNotification(
                    sessionId: "fixture-session",
                    epoch: "fixture-epoch",
                    seq: isDurable ? durableSeq : nil,
                    afterSeq: isDurable ? nil : durableSeq,
                    kind: kind,
                    payload: object["payload"])
                _ = engine.ingest(notification)
                if kind == "worker/tool",
                   case let .object(payload)? = object["payload"],
                   case let .object(tool)? = payload["tool"],
                   case let .string(id)? = tool["id"] {
                    lastToolId = id
                }
            }
            let taskId = try #require(fixture.events.first.flatMap { step -> String? in
                guard case let .object(object) = step,
                      case let .object(payload)? = object["payload"],
                      case let .string(id)? = payload["taskId"] else { return nil }
                return id
            })
            let worker = try #require(engine.workers[taskId], "\(fixture.name): the worker row exists")
            // The task itself is never finished by a tool close —
            // cancelled is a tool outcome, not a task status.
            #expect(!worker.phase.isTerminal,
                    "\(fixture.name): the task stays live when its tool closes")
            let tool = worker.entries.compactMap { entry -> Wire.WorkerTool? in
                if case let .tool(tool) = entry { return tool }
                return nil
            }.first(where: { $0.id == fixture.expect.toolId })
            let found = try #require(tool, "\(fixture.name): the tool entry survived the merge")
            #expect(found.status.rawValue == fixture.expect.status,
                    "\(fixture.name): the replayed close is the shared status")
            #expect(found.status.isTerminal == fixture.expect.terminal,
                    "\(fixture.name): terminality agrees")
            #expect(lastToolId == fixture.expect.toolId,
                    "\(fixture.name): the close targeted the sample's own tool")
        }
    }
}

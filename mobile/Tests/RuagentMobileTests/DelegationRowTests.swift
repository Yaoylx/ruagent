import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

/// night1127-toolcards, attribution revision: a failed work_agent call
/// renders as its own error tool row; live worker fields show with
/// proven attribution while the worker runs — the server invariant
/// (Queued only after create_pending, ids never reused for real
/// entries) makes the single open row of a task the owner of its worker
/// entry, even when a failed earlier call shares the id, and the
/// phone's taskId-keyed worker dictionary cannot hold duplicates;
/// truncated history no longer blocks attribution; two concurrent open
/// rows of one task still block it; nothing is ever falsely ended.
///
/// Every state is driven through the REAL production path
/// (AppModel.view → session/attach → scripted connection events →
/// rows(for:) → RowsReducer.displayRows) with the exact wire JSON shapes
/// the daemon serializes. Waits consume the model's own published state
/// or the connection event log — never a sleep, never two actors
/// waiting on each other.
@Suite("repeated delegation tool rows")
@MainActor
struct DelegationRowTests {

    // MARK: boot helpers

    private func idleSnapshotJSON() -> JSONValue {
        try! JSONDecoder().decode(JSONValue.self, from: Data("""
        {
          "epoch": "\(EPOCH)",
          "model": { "modelId": "first", "providerId": "local" },
          "seq": 0,
          "session": {
            "id": "\(SID)",
            "projectKey": "\(PK)",
            "status": "active",
            "title": "委派重试"
          },
          "status": { "state": "running" },
          "workers": [],
          "workingState": { "revision": 0, "todos": [] }
        }
        """.utf8))
    }

    private func emptyHistoryJSON() -> JSONValue {
        try! JSONDecoder().decode(JSONValue.self, from: Data("""
        {
          "firstMessageId": null,
          "lastMessageId": 0,
          "hasMoreBefore": false,
          "legacyFormat": false,
          "rows": []
        }
        """.utf8))
    }

    private func bootIdle(
        _ harness: (model: AppModel, store: MemorySecretStore,
                    factory: ConnectionFactory, log: EventLog),
        history: JSONValue? = nil,
        expectHistoryRows: Int = 0
    ) async {
        let conn0box = NSMutableArray()
        harness.factory.onMint = { conn in
            if conn0box.count == 0 {
                conn0box.add(conn)
                let original = conn.route
                let snap = self.idleSnapshotJSON()
                let hist = history ?? self.emptyHistoryJSON()
                conn.route = { method, params in
                    if method == "session/attach" { return snap }
                    if method == "session/history" { return hist }
                    return original(method, params)
                }
            }
        }
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let session = harness.model.sessions[PK]!.first!
        await harness.model.view(session: session, projectKey: PK)
        await expectPublished("engine installed", harness.model.$engines) {
            $0[SID] != nil
        }
        if expectHistoryRows >= 0 {
            await expectPublished("history landed", harness.model.$history) {
                ($0[SID] ?? []).count == expectHistoryRows
            }
        }
    }

    private func rows(_ model: AppModel) -> [RowsReducer.DisplayRow] {
        let engine = model.engines[SID]
        return RowsReducer.displayRows(model.rows(for: SID),
                                       historyTruncated: model.historyHasMore[SID] == true,
                                       elapsedByCall: engine?.elapsedByCall,
                                       activeTurnRunning: engine?.running ?? false,
                                       activeTurnBeforeMessageId: engine?.activeTurnBeforeMessageId)
    }

    // MARK: wire event builders (daemon shapes)

    private func turnStarted(_ turnId: String = "run:1", seq: UInt64 = 1, text: String = "委派",
                             beforeMessageId: Int? = nil) -> Wire.SessionEventNotification {
        var payload = "\"turnId\":\"\(turnId)\",\"text\":\"\(text)\",\"startedAtMs\":1"
        if let beforeMessageId { payload += ",\"beforeMessageId\":\(beforeMessageId)" }
        return sessionEvent("turn/started", seq: seq, payload: payload)
    }

    private func propose(_ callId: String, task: String, seq: UInt64, prompt: String) -> Wire.SessionEventNotification {
        let args = "{\"task_id\":\"\(task)\",\"prompt\":\"\(prompt)\"}"
            .replacingOccurrences(of: "\\", with: "\\\\")
            .replacingOccurrences(of: "\"", with: "\\\"")
        return sessionEvent("tool/proposed", seq: seq,
            payload: "\"turnId\":\"run:1\",\"step\":1,\"callId\":\"\(callId)\",\"toolName\":\"work_agent\",\"argumentsPreview\":\"\(args)\",\"argumentsTruncated\":false,\"taskId\":\"\(task)\"")
    }

    private func finish(_ callId: String, outcome: String, seq: UInt64, task: String, elapsed: Int = 42) -> Wire.SessionEventNotification {
        sessionEvent("tool/finished", seq: seq,
            payload: "\"turnId\":\"run:1\",\"callId\":\"\(callId)\",\"toolName\":\"work_agent\",\"outcome\":\"\(outcome)\",\"elapsedMs\":\(elapsed),\"outputChars\":0,\"taskId\":\"\(task)\"")
    }

    private func workerQueued(_ task: String, seq: UInt64, prompt: String) -> Wire.SessionEventNotification {
        sessionEvent("worker/queued", seq: seq,
            payload: "\"taskId\":\"\(task)\",\"delegationPrompt\":\"\(prompt)\"")
    }

    private func workerFailed(_ task: String, seq: UInt64, error: String) -> Wire.SessionEventNotification {
        sessionEvent("worker/failed", seq: seq,
            payload: "\"taskId\":\"\(task)\",\"error\":\"\(error)\"")
    }

    private func ingest(
        _ harness: (model: AppModel, store: MemorySecretStore,
                    factory: ConnectionFactory, log: EventLog),
        _ events: [Wire.SessionEventNotification]
    ) async {
        let conn = harness.factory.connection(0)
        for event in events {
            conn.emit(.sessionEvent(event))
        }
        let lastSeq = events.compactMap(\.seq).max()
        if let lastSeq {
            await expectPublished("events ingested", harness.model.$engines) {
                ($0[SID]?.seq ?? 0) >= lastSeq
            }
        }
    }

    private func delegations(_ display: [RowsReducer.DisplayRow]) -> [(String, RowsReducer.ToolView)] {
        display.compactMap { row in
            if case let .delegation(_, taskId, tool) = row { return (taskId, tool) }
            return nil
        }
    }

    private func toolRows(_ display: [RowsReducer.DisplayRow]) -> [RowsReducer.ToolView] {
        display.compactMap { row in
            if case let .tool(_, tool) = row { return tool }
            return nil
        }
    }

    // MARK: Failed-only — the argument/validation failure shape with NO worker events at all

    @Test func argumentErrorWithoutWorkerEventsIsErrorToolRow() async throws {
        let harness = makeHarness()
        await bootIdle(harness)
        // An invalid-arguments failure happens before any worker event
        // exists at all — no queued, no failed. The row must still be
        // the per-call error tool row on the tool outcome alone.
        await ingest(harness, [
            turnStarted(),
            propose("call-1", task: "task-a", seq: 2, prompt: "fix the thing"),
            finish("call-1", outcome: "invalidArguments", seq: 3, task: "task-a", elapsed: 12),
        ])
        let display = rows(harness.model)
        #expect(delegations(display).isEmpty, "a failed call must not render a delegation card")
        let failures = toolRows(display).filter { $0.callId == "call-1" }
        #expect(failures.count == 1)
        if let row = failures.first {
            #expect(row.outcome == "invalidArguments")
            #expect(row.elapsedMs == 12)
            #expect(row.running == false)
            #expect(row.taskId == "task-a", "the failure row keeps its taskId for reuse accounting")
        }
    }

    // MARK: Failed only with a worker/failed event (pre-Queued validation)

    @Test func firstFailureFailedOnlyIsErrorToolRow() async throws {
        let harness = makeHarness()
        await bootIdle(harness)
        await ingest(harness, [
            turnStarted(),
            propose("call-1", task: "task-a", seq: 2, prompt: "fix the thing"),
            finish("call-1", outcome: "executionFailed", seq: 3, task: "task-a"),
            workerFailed("task-a", seq: 4, error: "unknown worker profile"),
        ])
        let display = rows(harness.model)
        #expect(delegations(display).isEmpty)
        let failures = toolRows(display).filter { $0.callId == "call-1" }
        #expect(failures.count == 1)
        if let row = failures.first {
            #expect(row.outcome == "executionFailed")
        }
    }

    // MARK: Queued + Failed — the create_pending collision shape

    @Test func firstFailureQueuedThenFailedIsErrorToolRow() async throws {
        let harness = makeHarness()
        await bootIdle(harness)
        await ingest(harness, [
            turnStarted(),
            propose("call-1", task: "task-a", seq: 2, prompt: "fix the thing"),
            workerQueued("task-a", seq: 3, prompt: "fix the thing"),
            finish("call-1", outcome: "executionFailed", seq: 4, task: "task-a"),
            workerFailed("task-a", seq: 5, error: "task task-a already exists"),
        ])
        let display = rows(harness.model)
        #expect(delegations(display).isEmpty)
        let failures = toolRows(display).filter { $0.callId == "call-1" }
        #expect(failures.count == 1)
        if let row = failures.first {
            #expect(row.outcome == "executionFailed")
        }
    }

    // MARK: failed first call + same-id retry — the retry owns the worker

    @Test func failedFirstCallPlusSameIdRetryAttributes() async throws {
        let harness = makeHarness()
        await bootIdle(harness)
        // The first failure is pre-Queued (invalidArguments — no worker
        // events at all), so the ONLY worker entry of the id is the
        // retry's. The failed call is its own plain error row and the
        // retry is the single open row: attribution now succeeds.
        await ingest(harness, [
            turnStarted(),
            propose("call-1", task: "task-a", seq: 2, prompt: "fix the thing"),
            finish("call-1", outcome: "invalidArguments", seq: 3, task: "task-a", elapsed: 60),
            propose("call-2", task: "task-a", seq: 4, prompt: "fix the thing"),
            workerQueued("task-a", seq: 5, prompt: "fix the thing"),
        ])
        let display = rows(harness.model)
        let failures = toolRows(display).filter { $0.callId == "call-1" }
        #expect(failures.count == 1, "the failed first call stays its own error tool row")
        #expect(failures.first?.outcome == "invalidArguments")
        let cards = delegations(display)
        #expect(cards.count == 1, "only the open retry renders as a delegation card")
        if let (_, retry) = cards.first {
            #expect(retry.callId == "call-2")
            #expect(retry.workerAttributed,
                    "the single worker entry provably belongs to the retry")
            #expect(retry.outcome == nil && retry.resultPreview == nil,
                    "the retry is still open — not falsely ended")
        }
    }

    // MARK: unique fresh id — proven attribution survives

    @Test func uniqueFreshIdOwnsWorkerProjection() async throws {
        let harness = makeHarness()
        await bootIdle(harness)
        await ingest(harness, [
            turnStarted(),
            propose("call-1", task: "task-a", seq: 2, prompt: "fix the thing"),
            workerQueued("task-a", seq: 3, prompt: "fix the thing"),
        ])
        let display = rows(harness.model)
        let cards = delegations(display)
        #expect(cards.count == 1)
        if let (_, tool) = cards.first {
            #expect(tool.workerAttributed, "the single open row of a fresh id owns the worker projection")
        }
    }

    // MARK: same text, distinct callIds never merge

    @Test func sameTextDistinctCallIdsStayTwoRows() async throws {
        let harness = makeHarness()
        await bootIdle(harness)
        await ingest(harness, [
            turnStarted(),
            propose("call-1", task: "task-a", seq: 2, prompt: "identical"),
            propose("call-2", task: "task-b", seq: 3, prompt: "identical"),
        ])
        let display = rows(harness.model)
        let cards = delegations(display)
        #expect(cards.count == 2)
        let ids = cards.map { $0.1.callId }.sorted()
        #expect(ids == ["call-1", "call-2"])
    }

    // MARK: ambiguity — two open rows of one task

    @Test func twoOpenRowsOfOneTaskAreBothUnattributed() async throws {
        let harness = makeHarness()
        await bootIdle(harness)
        await ingest(harness, [
            turnStarted(),
            propose("call-1", task: "task-a", seq: 2, prompt: "first attempt"),
            propose("call-2", task: "task-a", seq: 3, prompt: "second attempt"),
        ])
        let display = rows(harness.model)
        let cards = delegations(display)
        #expect(cards.count == 2)
        for (_, tool) in cards {
            #expect(!tool.workerAttributed,
                    "ambiguous row \(tool.callId) must not claim the worker")
            #expect(tool.outcome == nil, "an open row is never falsely ended")
        }
    }

    // MARK: concurrent calls — one open row remaining attributes

    @Test func oneOpenRowRemainingAfterOtherFinishedAttributes() async throws {
        let harness = makeHarness()
        await bootIdle(harness)
        await ingest(harness, [
            turnStarted(),
            propose("call-1", task: "task-a", seq: 2, prompt: "first attempt"),
            propose("call-2", task: "task-a", seq: 3, prompt: "second attempt"),
            finish("call-1", outcome: "succeeded", seq: 4, task: "task-a"),
            workerQueued("task-a", seq: 5, prompt: "second attempt"),
        ])
        let display = rows(harness.model)
        let cards = delegations(display)
        #expect(cards.count == 2, "the succeeded first call is still a delegation card")
        let open = cards.first { $0.1.callId == "call-2" }?.1
        #expect(open?.workerAttributed == true,
                "the only open row owns the single worker entry")
        #expect(open?.outcome == nil)
        let done = cards.first { $0.1.callId == "call-1" }?.1
        #expect(done?.workerAttributed == false,
                "a terminal row never gets live worker attribution")
        #expect(done?.outcome == "succeeded")
    }

    // MARK: truncated history no longer blocks attribution

    @Test func truncatedHistoryStillAttributes() async throws {
        let harness = makeHarness()
        // A page with hasMoreBefore=true: rows beyond the window cannot
        // be counted, so uniqueness of the open row is unprovable.
        let history = try! JSONDecoder().decode(JSONValue.self, from: Data("""
        {
          "firstMessageId": 40,
          "lastMessageId": 40,
          "hasMoreBefore": true,
          "legacyFormat": false,
          "rows": [
            {"kind":"user","messageId":40,"text":"委派"}
          ]
        }
        """.utf8))
        await bootIdle(harness, history: history, expectHistoryRows: 1)
        await ingest(harness, [
            turnStarted("run:9"),
            propose("call-9", task: "task-z", seq: 2, prompt: "late task"),
        ])
        let display = rows(harness.model)
        let cards = delegations(display)
        #expect(cards.count == 1)
        if let (_, tool) = cards.first {
            #expect(tool.workerAttributed, "the server invariant carries the proof")
            #expect(tool.outcome == nil, "still open — not falsely ended")
        }
    }

    // MARK: attach merge by callId — the persisted error result wins

    @Test func historyResultWinsAndFailureNeverBecomesCard() async throws {
        let harness = makeHarness()
        let history = try! JSONDecoder().decode(JSONValue.self, from: Data("""
        {
          "firstMessageId": 1,
          "lastMessageId": 3,
          "hasMoreBefore": false,
          "legacyFormat": false,
          "rows": [
            {"kind":"user","messageId":1,"text":"委派"},
            {"kind":"toolCall","messageId":2,"callId":"call-1","name":"work_agent",
             "input":{"task_id":"task-a","prompt":"fix the thing"},"taskId":"task-a",
             "result":{"messageId":3,"preview":"task task-a already exists; worker was not started","truncated":false,"isError":true}}
          ]
        }
        """.utf8))
        await bootIdle(harness, history: history, expectHistoryRows: 2)
        await ingest(harness, [
            turnStarted(),
            propose("call-1", task: "task-a", seq: 2, prompt: "fix the thing"),
            finish("call-1", outcome: "executionFailed", seq: 3, task: "task-a"),
        ])
        let display = rows(harness.model)
        let all = toolRows(display).filter { $0.callId == "call-1" }
        #expect(all.count == 1, "the live row and the history row merge into one by callId")
        if let row = all.first {
            #expect(row.resultIsError, "the persisted per-call error result wins")
            #expect(row.resultPreview?.contains("already exists") == true)
        }
        #expect(delegations(display).isEmpty,
                "the failed call never becomes a delegation card after merge")
    }

    // MARK: resultless history delegation — overlay fills live state, never falsely ended

    @Test func resultlessHistoryDelegationStaysOpen() async throws {
        let harness = makeHarness()
        let history = try! JSONDecoder().decode(JSONValue.self, from: Data("""
        {
          "firstMessageId": 1,
          "lastMessageId": 2,
          "hasMoreBefore": false,
          "legacyFormat": false,
          "rows": [
            {"kind":"user","messageId":1,"text":"委派"},
            {"kind":"toolCall","messageId":2,"callId":"call-1","name":"work_agent",
             "input":{"task_id":"task-a","prompt":"still running"},"taskId":"task-a"}
          ]
        }
        """.utf8))
        await bootIdle(harness, history: history, expectHistoryRows: 2)
        let display = rows(harness.model)
        let cards = delegations(display)
        #expect(cards.count == 1, "a resultless persisted delegation is still an open card")
        if let (_, tool) = cards.first {
            #expect(!tool.running, "an idle-session orphan never spins — its turn is over")
            #expect(tool.workerAttributed, "a fresh id with a single open row owns the worker projection")
            // The session is IDLE (no active turn, no live row, no
            // running worker): exactly the facts the view reads, the
            // card is an orphan — 未记录结果, never 运行中.
            let engine = harness.model.engines[SID]
            #expect(engine?.running == false, "the boot session is idle")
            let workerRunning = engine?.workers[tool.taskId ?? ""].map {
                !$0.phase.isTerminal
            } ?? false
            let callActive = tool.running || workerRunning
            #expect(callActive == false, "nothing about this call is active")
            #expect(
                DelegationEvidence.stateLabel(
                    terminal: tool.resultPreview != nil || tool.outcome != nil,
                    resultStatus: nil, callActive: callActive, workerState: nil) == "未记录结果",
                "an orphan open row is 未记录结果, never spinning")
        }
    }

    /// Stage-3 recheck (a): starting an UNRELATED new turn must not
    /// revive the old orphan — its message id is not beyond the
    /// boundary the new turn was claimed at.
    @Test func unrelatedNewTurnDoesNotReviveOldOrphan() async throws {
        let harness = makeHarness()
        let history = try! JSONDecoder().decode(JSONValue.self, from: Data("""
        {
          "firstMessageId": 1,
          "lastMessageId": 2,
          "hasMoreBefore": false,
          "legacyFormat": false,
          "rows": [
            {"kind":"user","messageId":1,"text":"委派"},
            {"kind":"toolCall","messageId":2,"callId":"call-1","name":"work_agent",
             "input":{"task_id":"task-a","prompt":"the old delegation"},"taskId":"task-a"}
          ]
        }
        """.utf8))
        await bootIdle(harness, history: history, expectHistoryRows: 2)
        // The new turn was claimed at message 2 — the orphan's own id:
        // the orphan is NOT part of this turn.
        await ingest(harness, [
            turnStarted("run:2", seq: 1, text: "无关的新任务", beforeMessageId: 2),
        ])
        #expect(harness.model.engines[SID]?.running == true, "the turn is active")
        let display = rows(harness.model)
        let cards = delegations(display)
        #expect(cards.count == 1, "one card total — the old orphan")
        if let (_, tool) = cards.first {
            #expect(tool.callId == "call-1")
            #expect(!tool.running, "the orphan stays 未记录结果 while another turn runs")
        }
    }

    /// Stage-3 recheck (b): a resultless history row BEYOND the active
    /// turn's boundary belongs to the running turn — it spins.
    @Test func resultlessRowOfCurrentTurnShowsRunning() async throws {
        let harness = makeHarness()
        await bootIdle(harness, expectHistoryRows: 0)
        await ingest(harness, [
            turnStarted("run:2", seq: 1, text: "继续", beforeMessageId: 0),
        ])
        // A refresh lands a resultless row with an id beyond the
        // boundary: it belongs to the running turn.
        let conn = harness.factory.connection(0)
        let original = conn.route
        conn.route = { method, params in
            if method == "session/history" {
                return try! JSONDecoder().decode(JSONValue.self, from: Data("""
                {
                  "firstMessageId": 1,
                  "lastMessageId": 2,
                  "hasMoreBefore": false,
                  "legacyFormat": false,
                  "rows": [
                    {"kind":"user","messageId":1,"text":"继续"},
                    {"kind":"toolCall","messageId":2,"callId":"call-2","name":"work_agent",
                     "input":{"task_id":"task-b","prompt":"the current delegation"},"taskId":"task-b"}
                  ]
                }
                """.utf8))
            }
            return original(method, params)
        }
        await harness.model.refreshNewestHistory(sessionId: SID)
        await expectPublished("history landed", harness.model.$history) {
            ($0[SID] ?? []).count == 2
        }
        let display = rows(harness.model)
        if let (_, tool) = delegations(display).first {
            #expect(tool.callId == "call-2")
            #expect(tool.running, "a resultless row beyond the turn boundary is running")
        } else {
            Issue.record("expected the delegation card of the current turn")
        }
    }

    /// Stage-3 recheck r2: an OMITTED boundary (kernels before the
    /// field) must never place known old history rows inside the active
    /// turn — the orphan stays 未记录结果.
    @Test func omittedBoundaryDoesNotReviveOldOrphan() async throws {
        let harness = makeHarness()
        let history = try! JSONDecoder().decode(JSONValue.self, from: Data("""
        {
          "firstMessageId": 1,
          "lastMessageId": 2,
          "hasMoreBefore": false,
          "legacyFormat": false,
          "rows": [
            {"kind":"user","messageId":1,"text":"委派"},
            {"kind":"toolCall","messageId":2,"callId":"call-1","name":"work_agent",
             "input":{"task_id":"task-a","prompt":"the old delegation"},"taskId":"task-a"}
          ]
        }
        """.utf8))
        await bootIdle(harness, history: history, expectHistoryRows: 2)
        // No beforeMessageId at all — the old-kernel shape.
        await ingest(harness, [
            turnStarted("run:2", seq: 1, text: "无关的新任务"),
        ])
        #expect(harness.model.engines[SID]?.running == true, "the turn is active")
        let display = rows(harness.model)
        if let (_, tool) = delegations(display).first {
            #expect(tool.callId == "call-1")
            #expect(!tool.running, "an unknown boundary proves nothing — 未记录结果")
        } else {
            Issue.record("expected the orphan delegation card")
        }
    }

    /// An explicit zero boundary means the turn began on empty history:
    /// every resultless row beyond it belongs to the turn.
    @Test func explicitZeroBoundaryShowsRunning() async throws {
        let harness = makeHarness()
        let history = try! JSONDecoder().decode(JSONValue.self, from: Data("""
        {
          "firstMessageId": 1,
          "lastMessageId": 2,
          "hasMoreBefore": false,
          "legacyFormat": false,
          "rows": [
            {"kind":"user","messageId":1,"text":"委派"},
            {"kind":"toolCall","messageId":2,"callId":"call-1","name":"work_agent",
             "input":{"task_id":"task-a","prompt":"the delegation"},"taskId":"task-a"}
          ]
        }
        """.utf8))
        await bootIdle(harness, history: history, expectHistoryRows: 2)
        await ingest(harness, [
            turnStarted("run:2", seq: 1, text: "继续", beforeMessageId: 0),
        ])
        let display = rows(harness.model)
        if let (_, tool) = delegations(display).first {
            #expect(tool.running, "an explicit zero boundary means empty-history start")
        } else {
            Issue.record("expected the delegation card")
        }
    }

    /// Stage-3 recheck (c): a finished turn WITHOUT tool/finished and
    /// WITHOUT a persisted range freezes its live rows — running is
    /// false, the card is 未记录结果, never spinning.
    @Test func finishedTailWithoutToolFinishDoesNotRun() async throws {
        let harness = makeHarness()
        await bootIdle(harness, expectHistoryRows: 0)
        // A real kernel commits the turn's user input BEFORE the first
        // request, so the authoritative post-turn page is never empty:
        // it carries the input (message 1) but NOT the missing tool
        // result. An empty page would mean the turn never happened
        // server-side and rightly wipes the tail — never this scenario.
        let conn = harness.factory.connection(0)
        let original = conn.route
        conn.route = { method, params in
            if method == "session/history" {
                return try! JSONDecoder().decode(JSONValue.self, from: Data("""
                {
                  "firstMessageId": 1,
                  "lastMessageId": 1,
                  "hasMoreBefore": false,
                  "legacyFormat": false,
                  "rows": [
                    {"kind":"user","messageId":1,"text":"委派"}
                  ]
                }
                """.utf8))
            }
            return original(method, params)
        }
        await ingest(harness, [
            turnStarted("run:1", seq: 1, text: "委派", beforeMessageId: 0),
            propose("call-1", task: "task-a", seq: 2, prompt: "fix the thing"),
            workerQueued("task-a", seq: 3, prompt: "fix the thing"),
            workerFailed("task-a", seq: 4, error: "worker exploded"),
            // No messageIds: the tail rows stay, frozen.
            sessionEvent("turn/finished", seq: 5,
                payload: "\"turnId\":\"run:1\",\"outcome\":\"completed\",\"elapsedMs\":500"),
        ])
        let display = rows(harness.model)
        let cards = delegations(display)
        #expect(cards.count == 1, "the tail still shows the call")
        if let (_, tool) = cards.first {
            #expect(!tool.running, "a finished turn never spins — 未记录结果")
            #expect(tool.outcome == nil, "no finish event arrived for the call")
        }
    }

    // MARK: history success + running retry — distinct rows, open retry attributed

    @Test func successCardAndRunningRetryCardDiffer() async throws {
        let harness = makeHarness()
        let history = try! JSONDecoder().decode(JSONValue.self, from: Data("""
        {
          "firstMessageId": 1,
          "lastMessageId": 4,
          "hasMoreBefore": false,
          "legacyFormat": false,
          "rows": [
            {"kind":"user","messageId":1,"text":"委派"},
            {"kind":"toolCall","messageId":2,"callId":"call-1","name":"work_agent",
             "input":{"task_id":"task-a","prompt":"first try"},"taskId":"task-a",
             "result":{"messageId":3,"preview":"{\\"worker\\":{\\"status\\":\\"completed\\",\\"summary\\":\\"done\\"}}","truncated":false,"isError":false}},
            {"kind":"toolCall","messageId":4,"callId":"call-2","name":"work_agent",
             "input":{"task_id":"task-a","prompt":"retry instructions"},"taskId":"task-a"}
          ]
        }
        """.utf8))
        await bootIdle(harness, history: history, expectHistoryRows: 3)
        await ingest(harness, [
            turnStarted("run:2"),
            propose("call-2", task: "task-a", seq: 2, prompt: "retry instructions"),
            workerQueued("task-a", seq: 3, prompt: "retry instructions"),
        ])
        let display = rows(harness.model)
        let cards = delegations(display)
        #expect(cards.count == 2, "the succeeded call and the running retry are distinct cards")
        let done = cards.first { $0.1.callId == "call-1" }?.1
        #expect(done?.workerAttributed == false, "the terminal success shows per-call data only")
        #expect(done?.resultIsError == false)
        let open = cards.first { $0.1.callId == "call-2" }?.1
        #expect(open?.workerAttributed == true,
                "the single open row owns the worker projection")
        #expect(open?.outcome == nil && open?.resultPreview == nil)
    }
}

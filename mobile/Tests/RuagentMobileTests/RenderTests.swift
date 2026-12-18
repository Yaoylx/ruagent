import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

/// iphone-chat-mac-parity-1126 errata §3/§4 render-only cases plus the
/// panel data path against the REAL committed wire fixtures
/// (remote_fixture_dump output — post auth-plane rebuild).

@Suite("rows reducer")
struct RowsReducerTests {
    /// Same text twice must stay two rows: identity is keys, never
    /// content.
    @Test func sameTextTwoRowsStayDistinct() {
        let rows: [AppModel.ChatRow] = [
            .stream(id: "m1", kind: "answer", text: "同一段话"),
            .stream(id: "m2", kind: "answer", text: "同一段话"),
        ]
        let display = RowsReducer.displayRows(rows)
        XCTAssert_equalCount(display, 2)
        guard case let .assistant(k1, t1, _) = display[0],
              case let .assistant(k2, t2, _) = display[1] else {
            Issue.record("expected two assistant rows, got \(display)")
            return
        }
        #expect(t1 == t2)
        #expect(k1 != k2)
    }

    /// Thinking sandwiched between two read-only tools joins ONE group,
    /// exactly the desktop grouping rule.
    @Test func thinkingInsideReadOnlyGroup() {
        let snapshot = snapshotFixture()
        var engine = SyncEngine(snapshot: snapshot)
        let base = engine.seq
        ingest(&engine, kind: "tool/proposed", seq: base + 1, payload: [
            "turnId": .string("t1"), "callId": .string("c1"),
            "toolName": .string("file_read"),
            "argumentsPreview": .string("{\"path\":\"a\"}"),
            "argumentsTruncated": .bool(false),
        ])
        ingest(&engine, kind: "message/completed", seq: base + 2, payload: [
            "turnId": .string("t1"), "messageId": .string("th1"),
            "kind": .string("reasoning"), "text": .string("看一下内容"),
        ])
        ingest(&engine, kind: "tool/proposed", seq: base + 3, payload: [
            "turnId": .string("t1"), "callId": .string("c2"),
            "toolName": .string("search_files"),
            "argumentsPreview": .string("{\"query\":\"x\"}"),
            "argumentsTruncated": .bool(false),
        ])
        let rows = engine.durable.map { AppModel.ChatRow.live($0) }
        let display = RowsReducer.displayRows(rows)
        let groups = display.filter {
            if case .toolGroup = $0 { return true }
            return false
        }
        XCTAssert_equalCount(groups, 1)
        guard let first = groups.first,
              case let .toolGroup(_, tools, inner) = first else { return }
        XCTAssert_equalCount(tools, 2)
        // The thinking row stays INSIDE the group rows.
        #expect(inner.contains {
            if case .thinking = $0 { return true }
            return false
        })
    }

    /// An open (unfinished) tool keeps running state; a failed one shows
    /// the wire outcome verbatim, with arguments preserved from the
    /// proposed event even though started/finished carry none.
    @Test func openAndFailedToolStates() {
        let snapshot = snapshotFixture()
        var engine = SyncEngine(snapshot: snapshot)
        let base = engine.seq
        ingest(&engine, kind: "tool/proposed", seq: base + 1, payload: [
            "turnId": .string("t1"), "callId": .string("c1"),
            "toolName": .string("file_edit"),
            "argumentsPreview": .string("{\"path\":\"LoginView.swift\"}"),
            "argumentsTruncated": .bool(false),
        ])
        ingest(&engine, kind: "tool/started", seq: base + 2, payload: [
            "turnId": .string("t1"), "callId": .string("c1"),
            "toolName": .string("file_edit"),
        ])
        ingest(&engine, kind: "tool/finished", seq: base + 3, payload: [
            "turnId": .string("t1"), "callId": .string("c1"),
            "toolName": .string("file_edit"),
            "outcome": .string("executionFailed"),
            "elapsedMs": .number(812), "outputChars": .number(0),
        ])
        ingest(&engine, kind: "tool/proposed", seq: base + 4, payload: [
            "turnId": .string("t1"), "callId": .string("c2"),
            "toolName": .string("run_tests"),
            "argumentsPreview": .string("{}"),
            "argumentsTruncated": .bool(false),
        ])
        let rows = engine.durable.map { AppModel.ChatRow.live($0) }
        let display = RowsReducer.displayRows(rows)
        let tools = display.compactMap { row -> RowsReducer.ToolView? in
            if case let .tool(_, tool) = row { return tool }
            return nil
        }
        XCTAssert_equalCount(tools, 2)
        guard tools.count >= 2 else {
            Issue.record("expected 2 tools, got \(tools.count)")
            return
        }
        let finished = tools[0]
        #expect(finished.running == false)
        #expect(finished.outcome == "executionFailed")
        #expect(finished.elapsedMs == 812)
        // started carried no arguments — the seeded preview must survive.
        #expect(finished.argumentsPreview.contains("LoginView.swift"))
        let open = tools[1]
        #expect(open.running == true)
    }

    /// Scalar tool inputs must render a detail, never crash: the old
    /// NSJSONSerialization path raised an uncatchable Objective-C
    /// exception on a top-level scalar (the iPhone crash). Objects stay
    /// pretty printed with sorted keys; non-finite numbers fail through
    /// Swift errors and carry no detail.
    @Test func scalarToolInputDetailsRenderWithoutCrashing() {
        func detail(of input: JSONValue) -> String? {
            guard case let .tool(_, tool) = RowsReducer.historyRow(
                "k", .toolCall(messageId: 1, callId: "c1", name: "file_read",
                               input: input, taskId: nil, result: nil))
            else { return nil }
            return tool.detail
        }
        #expect(detail(of: .string("plain")) == "\"plain\"")
        #expect(detail(of: .number(42)) == "42")
        #expect(detail(of: .bool(true)) == "true")
        #expect(detail(of: .null) == "null")
        // Object formatting is preserved: sorted keys, pretty printed.
        #expect(detail(of: .object(["b": .number(1), "a": .string("x")])) ==
            "{\n  \"a\" : \"x\",\n  \"b\" : 1\n}")
        // Non-finite numbers fail through Swift errors — no crash, no
        // bogus text, the row simply carries no detail.
        #expect(detail(of: .number(.nan)) == nil)
        #expect(detail(of: .number(.infinity)) == nil)
    }

    private func ingest(_ engine: inout SyncEngine, kind: String, seq: UInt64,
                        payload: [String: JSONValue]) {
        var json: [String: JSONValue] = [
            "sessionId": .string("s"), "epoch": .string(engine.epoch),
            "kind": .string(kind), "seq": .number(Double(seq)),
        ]
        json["payload"] = .object(payload)
        let event = try! JSONDecoder().decode(
            Wire.SessionEventNotification.self,
            from: Data((try! JSONValue.object(json).serialized()).utf8))
        #expect(engine.ingest(event) == .accepted)
    }

    private func snapshotFixture() -> Wire.Snapshot {
        let url = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .appendingPathComponent("fixtures/wire/session-attach-snapshot.json")
        return try! JSONDecoder().decode(Wire.Snapshot.self, from: Data(contentsOf: url))
    }
}

@Suite("panel pretty json")
struct PrettyPanelJSONTests {
    /// pretty() takes arbitrary JSONValue: a top-level scalar crashed
    /// the old NSJSONSerialization path with an uncatchable Objective-C
    /// exception (same bug as RowsReducer.detail). Scalar fragments
    /// render, objects keep sorted keys, non-finite numbers degrade to
    /// the compact fallback or empty instead of crashing.
    @Test func scalarAndSortedObjectFormatting() {
        #expect(pretty(.string("plain")) == "\"plain\"")
        #expect(pretty(.null) == "null")
        #expect(pretty(.number(42)) == "42")
        #expect(pretty(.bool(true)) == "true")
        // Object formatting is stable: sorted keys, pretty printed.
        #expect(pretty(.object(["b": .number(1), "a": .string("x")])) ==
            "{\n  \"a\" : \"x\",\n  \"b\" : 1\n}")
        // Non-finite numbers cannot encode: Swift error, no crash, no
        // bogus text.
        #expect(pretty(.number(.nan)) == "")
    }
}

@Suite("markdown highlighter")
struct HighlighterTests {
    /// Entities must round-trip byte-exactly: `&amp;lt;` in markup is the
    /// source text `&lt;` — the decode order is load-bearing.
    @Test func entityBearingCodeRoundTrips() {
        let markup = "<span class=\"hljs-keyword\">if</span> a &lt; b &amp;&amp; c &gt; d &amp;lt;"
        let attributed = InlineHighlighter.attributedFromMarkup(markup, dark: false)
        #expect(String(attributed.characters) == "if a < b && c > d &lt;")
    }

    /// Colors land on the right runs: keywords in the github palette.
    @Test func keywordColorRuns() {
        let markup = "<span class=\"hljs-keyword\">let</span> x = <span class=\"hljs-number\">1</span>"
        let attributed = InlineHighlighter.attributedFromMarkup(markup, dark: false)
        var sawColoredLet = false
        var sawPlainX = false
        for run in attributed.runs {
            let segment = String(attributed.characters[run.range])
            if segment == "let" && run.foregroundColor != nil { sawColoredLet = true }
            if segment == " x = " && run.foregroundColor == nil { sawPlainX = true }
        }
        #expect(sawColoredLet)
        #expect(sawPlainX)
    }

    /// A streaming half-finished fence must never lose text: whatever
    /// hljs returns, the integrity guard restores the full original.
    @Test func truncatedFenceKeepsFullText() {
        let text = "guard let x = value else {\n    return\n"
        let result = InlineHighlighter.render(text, language: "swift", dark: false)
        // swift is NOT in the desktop language set: plain passthrough.
        #expect(String(result.characters) == text)
        let rustResult = InlineHighlighter.render(text, language: "rust", dark: false)
        #expect(String(rustResult.characters) == text)
    }

    /// Unknown languages render plain; the desktop list is exact.
    @Test func languageSetMatchesDesktop() {
        #expect(InlineHighlighter.resolveLanguage("swift") == nil)
        #expect(InlineHighlighter.resolveLanguage("rust") == "rust")
        #expect(InlineHighlighter.resolveLanguage("ts") == "typescript")
        #expect(InlineHighlighter.resolveLanguage("sh") == "shellscript")
        #expect(InlineHighlighter.resolveLanguage("python") == "python")
        #expect(InlineHighlighter.resolveLanguage("objective-c") == nil)
    }
}

private func XCTAssert_equalCount<T>(_ collection: [T], _ count: Int) {
    #expect(collection.count == count)
}

private func json(_ text: String) -> JSONValue {
    try! JSONDecoder().decode(JSONValue.self, from: Data(text.utf8))
}
/// Stage-3 review regressions: worker state transitions driven by the
/// real engine events, orphan-vs-active delegation labels, the
/// detail-preferred profile, and elapsed survival across the live drop.
@Suite("stage3 worker state and delegation evidence")
struct Stage3DelegationTests {

    private func ingest(_ engine: inout SyncEngine, kind: String, seq: UInt64?,
                        payload: [String: JSONValue]) {
        var json: [String: JSONValue] = [
            "sessionId": .string("s"), "epoch": .string(engine.epoch),
            "kind": .string(kind),
        ]
        if let seq { json["seq"] = .number(Double(seq)) }
        json["payload"] = .object(payload)
        let event = try! JSONDecoder().decode(
            Wire.SessionEventNotification.self,
            from: Data((try! JSONValue.object(json).serialized()).utf8))
        #expect(engine.ingest(event) == .accepted)
    }

    private func snapshotFixture() -> Wire.Snapshot {
        let url = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .appendingPathComponent("fixtures/wire/session-attach-snapshot.json")
        return try! JSONDecoder().decode(Wire.Snapshot.self, from: Data(contentsOf: url))
    }

    /// queued → started → activity (working) → inputRequested (waiting)
    /// → inputResolved (working): the exact lifecycle sequence of the
    /// stage-3 review, through real engine events only.
    @Test func workerStateFollowsLifecycleAndQuestions() {
        var engine = SyncEngine(snapshot: snapshotFixture())
        let base = engine.seq
        ingest(&engine, kind: "worker/queued", seq: base + 1, payload: [
            "taskId": .string("task-q"), "delegationPrompt": .string("do it"),
        ])
        #expect(engine.workers["task-q"]?.phase == .queued)
        ingest(&engine, kind: "worker/started", seq: base + 2, payload: [
            "taskId": .string("task-q"),
        ])
        #expect(engine.workers["task-q"]?.phase == .running)
        ingest(&engine, kind: "worker/activityDelta", seq: nil, payload: [
            "taskId": .string("task-q"), "text": .string("working on it"),
        ])
        #expect(engine.workers["task-q"]?.phase == .working,
                "live activity proves work in progress")
        ingest(&engine, kind: "worker/inputRequested", seq: base + 3, payload: [
            "address": .object(["taskId": .string("task-q"), "generation": .string("g1")]),
            "question": .object(["requestId": .string("q1"), "method": .string("_pi/input"),
                                 "title": .string("input?")]),
        ])
        #expect((engine.workers["task-q"]?.phase != nil) && !(engine.workers["task-q"]?.phase.isTerminal ?? true))
        // Activity while a question is open does NOT end the wait.
        ingest(&engine, kind: "worker/activityDelta", seq: nil, payload: [
            "taskId": .string("task-q"), "text": .string("still there"),
        ])
        #expect((engine.workers["task-q"]?.phase != nil) && !(engine.workers["task-q"]?.phase.isTerminal ?? true),
                "an unanswered question keeps the worker waiting")
        ingest(&engine, kind: "worker/inputResolved", seq: base + 4, payload: [
            "requestId": .string("q1"),
            "address": .object(["taskId": .string("task-q"), "generation": .string("g1")]),
        ])
        #expect(engine.workers["task-q"]?.phase == .working,
                "the resolved question returns the worker to work")
    }

    /// v8 shared table: a question for a row the client never saw is
    /// ignored entirely — the host only sends input events for live
    /// rows, and anything else is foreign traffic, never an invented
    /// worker.
    @Test func inputRequestedWithoutARowIsIgnored() {
        var engine = SyncEngine(snapshot: snapshotFixture())
        let base = engine.seq
        ingest(&engine, kind: "worker/inputRequested", seq: base + 1, payload: [
            "address": .object(["taskId": .string("task-late"), "generation": .string("g1")]),
            "question": .object(["requestId": .string("q1"), "method": .string("_pi/input"),
                                 "title": .string("input?")]),
        ])
        #expect(engine.workers["task-late"] == nil,
                "no row, no question — the event is foreign traffic")
        #expect(engine.pendingQuestions.isEmpty)
    }

    /// The same question lands exactly once the row exists with the
    /// matching generation — the seeding path every real worker takes.
    @Test func inputRequestedSeedsThroughTheLiveRow() {
        var engine = SyncEngine(snapshot: snapshotFixture())
        let base = engine.seq
        ingest(&engine, kind: "worker/queued", seq: base + 1, payload: [
            "taskId": .string("task-late"), "delegationPrompt": .string("do it"),
        ])
        ingest(&engine, kind: "worker/controlReady", seq: base + 2, payload: [
            "address": .object(["taskId": .string("task-late"), "generation": .string("g1")]),
        ])
        ingest(&engine, kind: "worker/inputRequested", seq: base + 3, payload: [
            "address": .object(["taskId": .string("task-late"), "generation": .string("g1")]),
            "question": .object(["requestId": .string("q1"), "method": .string("_pi/input"),
                                 "title": .string("input?")]),
        ])
        #expect(engine.workers["task-late"]?.phase == .working)
        #expect(engine.pendingQuestions.count == 1)
    }

    /// Orphan vs active delegation labels: the exact per-call evidence
    /// vocabulary, no rendering involved.
    @Test func orphanAndActiveDelegationLabels() {
        // An open row in an idle session with no live evidence: orphan.
        #expect(DelegationEvidence.stateLabel(
            terminal: false, resultStatus: nil, callActive: false,
            workerState: nil) == "未记录结果")
        // The SAME open row while the turn is active: running.
        #expect(DelegationEvidence.stateLabel(
            terminal: false, resultStatus: nil, callActive: true,
            workerState: nil) == "运行中")
        // Live worker states win while active.
        #expect(DelegationEvidence.stateLabel(
            terminal: false, resultStatus: nil, callActive: true,
            workerState: "waiting for your input") == "等你回答")
        #expect(DelegationEvidence.stateLabel(
            terminal: false, resultStatus: nil, callActive: true,
            workerState: "queued") == "排队中")
        // Terminal rows follow per-call evidence, never the clock.
        #expect(DelegationEvidence.stateLabel(
            terminal: true, resultStatus: "completed", callActive: false,
            workerState: nil) == "worker 已完成")
        #expect(DelegationEvidence.stateLabel(
            terminal: true, resultStatus: nil, callActive: false,
            workerState: nil) == "调用已返回")
    }

    /// The profile comes from the complete detail even when the live
    /// preview is truncated mid-JSON — the fallback order is detail →
    /// preview, never the other way.
    @Test func argumentsProfilePrefersCompleteDetail() {
        let tool = RowsReducer.ToolView(
            key: "k", callId: "c", name: "work_agent",
            argumentsPreview: "{\"task_id\":\"t\",\"worker_profile\":\"cod",
            detail: "{\"task_id\":\"t\",\"worker_profile\":\"reviewer\"}",
            resultPreview: nil, resultIsError: false, resultTruncated: false,
            running: false, outcome: nil, elapsedMs: nil, outputChars: nil,
            live: false, readOnly: false, taskId: "t")
        #expect(DelegationEvidence.argumentsProfile(of: tool) == "reviewer",
                "the complete detail yields the profile the truncated preview cannot")
        // Without detail, a truncated preview yields nothing — never
        // a half-parsed guess.
        var noDetail = tool
        noDetail.detail = nil
        #expect(DelegationEvidence.argumentsProfile(of: noDetail) == nil)
    }

    /// Elapsed ms of a finished call survives the turn's live drop: the
    /// engine caches it per call id before removing the rows, and the
    /// reducer fills the history row from the cache — never inventing.
    @Test func elapsedSurvivesTheLiveDrop() {
        var engine = SyncEngine(snapshot: snapshotFixture())
        let base = engine.seq
        ingest(&engine, kind: "turn/started", seq: base + 1, payload: [
            "turnId": .string("t1"), "text": .string("委派"), "startedAtMs": .number(1),
        ])
        ingest(&engine, kind: "tool/proposed", seq: base + 2, payload: [
            "turnId": .string("t1"), "callId": .string("c1"),
            "toolName": .string("work_agent"),
            "argumentsPreview": .string("{\"task_id\":\"task-a\"}"),
            "argumentsTruncated": .bool(false), "taskId": .string("task-a"),
        ])
        ingest(&engine, kind: "tool/finished", seq: base + 3, payload: [
            "turnId": .string("t1"), "callId": .string("c1"),
            "toolName": .string("work_agent"), "outcome": .string("succeeded"),
            "elapsedMs": .number(300), "outputChars": .number(0),
            "taskId": .string("task-a"),
        ])
        engine.dropLiveTurn("t1")
        #expect(engine.elapsedByCall["c1"] == 300,
                "the elapsed fact survives the live rows it arrived with")
        #expect(engine.durable.allSatisfy { item in
            if case let .tool(_, _, callId, _, _, _, _, _, _, _, _, _) = item {
                return callId != "c1"
            }
            return true
        }, "the live rows themselves are gone")

        // The history row carries no elapsed fact of its own; the cache
        // fills exactly this call's row.
        let historyRowJSON = """
        {"kind":"toolCall","messageId":2,"callId":"c1","name":"work_agent",
         "input":{"task_id":"task-a","prompt":"x"},"taskId":"task-a",
         "result":{"messageId":3,"preview":"{}","truncated":false,"isError":false}}
        """
        let wire = try! JSONDecoder().decode(
            Wire.HistoryRow.self, from: Data(historyRowJSON.utf8))
        let rows: [AppModel.ChatRow] = [.history(wire, key: "h2")]
        let display = RowsReducer.displayRows(rows, elapsedByCall: engine.elapsedByCall)
        let tools = display.compactMap { row -> RowsReducer.ToolView? in
            if case let .delegation(_, _, tool) = row { return tool }
            if case let .tool(_, tool) = row { return tool }
            return nil
        }
        #expect(tools.first?.elapsedMs == 300,
                "the known elapsed lands on the merged history row")
    }
}


/// Stage-3 recheck items 2/3: snapshot normalization, terminal
/// vocabulary coverage and terminal question cleanup.
@Suite("stage3 worker terminal states")
struct Stage3TerminalTests {

    private func ingest(_ engine: inout SyncEngine, kind: String, seq: UInt64?,
                        payload: [String: JSONValue]) {
        var json: [String: JSONValue] = [
            "sessionId": .string("s"), "epoch": .string(engine.epoch),
            "kind": .string(kind),
        ]
        if let seq { json["seq"] = .number(Double(seq)) }
        json["payload"] = .object(payload)
        let event = try! JSONDecoder().decode(
            Wire.SessionEventNotification.self,
            from: Data((try! JSONValue.object(json).serialized()).utf8))
        #expect(engine.ingest(event) == .accepted)
    }

    private func snapshotWithWorkers(_ workersJSON: String) -> Wire.Snapshot {
        let url = URL(fileURLWithPath: #filePath)
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .deletingLastPathComponent()
            .appendingPathComponent("fixtures/wire/session-attach-snapshot.json")
        var object = try! JSONSerialization.jsonObject(
            with: Data(contentsOf: url)) as! [String: Any]
        object["activeTurn"] = NSNull()
        object["workers"] = try! JSONSerialization.jsonObject(
            with: Data(workersJSON.utf8))
        return try! JSONDecoder().decode(
            Wire.Snapshot.self,
            from: try! JSONSerialization.data(withJSONObject: object))
    }

    /// Snapshot terminal phases never resurrect: finished/error rows
    /// are immutable under later traffic (the shared transition table).
    @Test func snapshotTerminalStatesNeverResurrect() {
        for (fixture, check): (String, (SyncEngine.WorkerActivity?) -> Bool) in [
            ("{\"kind\":\"finished\",\"status\":\"completed\"}", { a in
                if case .finished(.completed) = a?.phase { return true }; return false }),
            ("{\"kind\":\"error\"}", { $0?.phase == .error }),
        ] {
            let snap = snapshotWithWorkers("""
            [{"taskId":"task-x","phase":\(fixture),"activity":[],"pendingQuestions":[]}]
            """)
            var engine = SyncEngine(snapshot: snap)
            #expect(check(engine.workers["task-x"]))
            ingest(&engine, kind: "worker/activityDelta", seq: nil, payload: [
                "taskId": .string("task-x"), "text": .string("late noise"),
            ])
            #expect(check(engine.workers["task-x"]),
                    "a terminal phase never comes back to working")
        }
    }

    /// v8: snapshot rows replace wholesale — the wire phase IS the
    /// worker's state, and waiting derives from open questions alone.
    /// A working phase with unanswered questions waits; a working phase
    /// without them works. There is no stored waiting to repair.
    @Test func snapshotWaitingDerivesFromOpenQuestions() {
        // A question binds only through the row's REAL control address —
        // rows carry it in the snapshot exactly the way the kernel
        // tracks it.
        let waitingSnap = snapshotWithWorkers("""
        [{"taskId":"task-w","phase":{"kind":"working"},"activity":[],
          "address":{"taskId":"task-w","generation":"g1"},
          "pendingQuestions":[{"requestId":"q1","method":"_pi/input","title":"input?","details":{}}]}]
        """)
        let waiting = SyncEngine(snapshot: waitingSnap)
        #expect(waiting.workers["task-w"]?.phase == .working)
        #expect(waiting.pendingQuestions.count == 1,
                "the open question is the waiting fact — derived, never stored")
        #expect(waiting.waitingForInput("task-w"),
                "the shared display derivation: nonterminal + open question is waiting")
        let runningSnap = snapshotWithWorkers("""
        [{"taskId":"task-w","phase":{"kind":"running"},"activity":[],
          "address":{"taskId":"task-w","generation":"g1"},
          "pendingQuestions":[{"requestId":"q1","method":"_pi/input","title":"input?","details":{}}]}]
        """)
        let running = SyncEngine(snapshot: runningSnap)
        #expect(running.waitingForInput("task-w"),
                "a running row with an open question is waiting too — not only working rows")

        // A row WITHOUT an address has no live generation: its leftover
        // questions belong to a dead generation and never bind.
        let addresslessSnap = snapshotWithWorkers("""
        [{"taskId":"task-w","phase":{"kind":"working"},"activity":[],
          "pendingQuestions":[{"requestId":"q1","method":"_pi/input","title":"input?","details":{}}]}]
        """)
        let addressless = SyncEngine(snapshot: addresslessSnap)
        #expect(addressless.pendingQuestions.isEmpty,
                "no address means no answerable generation — nothing binds")
        #expect(!addressless.waitingForInput("task-w"),
                "and without a bound question nothing waits")

        let freeSnap = snapshotWithWorkers("""
        [{"taskId":"task-w","phase":{"kind":"working"},"activity":[],"pendingQuestions":[]}]
        """)
        let free = SyncEngine(snapshot: freeSnap)
        #expect(free.workers["task-w"]?.phase == .working)
        #expect(free.pendingQuestions.isEmpty)
    }

    /// The PRODUCTION display functions: every nonterminal phase reads
    /// `waiting for your input` while a question is open — queued and
    /// running never sneak their bare words past the waiting fact —
    /// and terminal truth (the finished outcome, a failure) is never
    /// replaced by a stale `waiting` flag.
    @Test func productionWorkerDisplayTextCoversWaitingAcrossPhases() throws {
        for phase in [Wire.WorkerPhase.queued, .running, .working] {
            #expect(WorkerFullscreenOverlay.phaseText(phase, waiting: true) == "waiting for your input",
                    "\(phase) with an open question waits")
        }
        #expect(WorkerFullscreenOverlay.phaseText(.queued, waiting: false) == "queued")
        #expect(WorkerFullscreenOverlay.phaseText(.running, waiting: false) == "running")
        #expect(WorkerFullscreenOverlay.phaseText(.working, waiting: false) == "working")
        // Terminal truth wins over a stale waiting flag: the finished
        // outcome names itself, a failure stays failed.
        #expect(WorkerFullscreenOverlay.phaseText(.finished(status: .completed), waiting: true) == "completed",
                "a terminal outcome keeps its own word even with waiting left over")
        #expect(WorkerFullscreenOverlay.phaseText(.finished(status: .needsReview), waiting: true) == "needsReview")
        #expect(WorkerFullscreenOverlay.phaseText(.error, waiting: true) == "failed")
        // The composed displayStatus entry the header and the panels
        // actually call: a live nonterminal activity waits, a live
        // finished result overrides the bare finished status.
        let working = SyncEngine.WorkerActivity(
            taskId: "task-d", phase: .working, entries: [],
            result: nil, error: nil)
        #expect(WorkerFullscreenOverlay.displayStatus(live: working, detailStatus: "working",
                                               waiting: true) == "waiting for your input")
        let finished = SyncEngine.WorkerActivity(
            taskId: "task-d", phase: .finished(status: .completed), entries: [],
            result: try JSONDecoder().decode(Wire.WorkResult.self, from: Data(
                "{\"taskId\":\"task-d\",\"status\":\"needsReview\",\"summary\":\"done\",\"remainingIssues\":[]}".utf8)),
            error: nil)
        #expect(WorkerFullscreenOverlay.displayStatus(live: finished, detailStatus: "completed",
                                               waiting: true) == "needsReview",
                "the live result's own outcome beats the bare finished phase")
    }

    /// Terminal phases win over leftover questions — the questions are
    /// cleared facts of a finished worker, never a waiting state.
    @Test func snapshotTerminalStateKeepsPriority() {
        let snap = snapshotWithWorkers("""
        [{"taskId":"task-t","phase":{"kind":"finished","status":"completed"},"activity":[],
          "pendingQuestions":[{"requestId":"q1","method":"_pi/input","title":"input?","details":{}}]}]
        """)
        let engine = SyncEngine(snapshot: snap)
        if case .finished(.completed) = engine.workers["task-t"]?.phase {
            // expected
        } else {
            Issue.record("a terminal phase survives the snapshot verbatim")
        }
    }

    /// Terminal events clear the task's pending questions — other
    /// tasks' questions stay intact.
    @Test func terminalClearsOwnQuestionsOnly() {
        let snap = snapshotWithWorkers("[]")
        var engine = SyncEngine(snapshot: snap)
        let base = engine.seq
        func requested(seq: UInt64, taskId: String) {
            ingest(&engine, kind: "worker/inputRequested", seq: seq, payload: [
                "address": .object(["taskId": .string(taskId), "generation": .string("g1")]),
                "question": .object(["requestId": .string("q-" + taskId),
                                     "method": .string("_pi/input"),
                                     "title": .string("input?")]),
            ])
        }
        // Rows seeded the real way first — the shared table answers
        // questions only for live rows.
        for (offset, taskId) in [(0, "task-a"), (1, "task-b")] {
            ingest(&engine, kind: "worker/queued", seq: base + 1 + UInt64(offset * 2), payload: [
                "taskId": .string(taskId), "delegationPrompt": .string("do it"),
            ])
            ingest(&engine, kind: "worker/controlReady", seq: base + 2 + UInt64(offset * 2), payload: [
                "address": .object(["taskId": .string(taskId), "generation": .string("g1")]),
            ])
        }
        requested(seq: base + 5, taskId: "task-a")
        requested(seq: base + 6, taskId: "task-b")
        #expect(engine.pendingQuestions.count == 2)
        #expect((engine.workers["task-a"]?.phase != nil) && !(engine.workers["task-a"]?.phase.isTerminal ?? true))

        // worker/failed of task-a clears exactly its question.
        ingest(&engine, kind: "worker/failed", seq: base + 7, payload: [
            "taskId": .string("task-a"), "error": .string("boom"),
        ])
        #expect(engine.workers["task-a"]?.phase == .error)
        #expect(engine.pendingQuestions.count == 1,
                "the dead worker's question is gone")
        #expect(engine.questionOrder.allSatisfy { $0.taskId == "task-b" },
                "the other task's question is untouched")

        // worker/finished of task-b clears the rest.
        ingest(&engine, kind: "worker/finished", seq: base + 8, payload: [
            "taskId": .string("task-b"),
            "result": .object(["status": .string("completed"), "summary": .string("done")]),
        ])
        #expect(engine.pendingQuestions.isEmpty)
        #expect(engine.questionOrder.isEmpty)
    }
}

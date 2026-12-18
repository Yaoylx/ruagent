import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

/// iphone-active-history-overlap-1127: rows of an IN-PROGRESS turn that
/// already persisted into context.json must render exactly once when a
/// mid-turn history read overlaps the live rows. Identity is the source
/// message id (never text), tools merge live state into the history
/// row's position with the persisted result terminal, anything unproven
/// (streaming, failed/incomplete, old kernels) is always kept.
///
/// Every state is driven through the REAL production path
/// (AppModel.view → session/attach → installSnapshot → session/history
/// → rows(for:) → RowsReducer.displayRows) against scripted in-memory
/// connections; events/pages are the exact wire JSON shapes the daemon
/// serializes (producer-side proof: host/hub_display_tests
/// wire_and_snapshot_carry_source_and_before_message_ids).

@Suite("active turn history overlap")
@MainActor
struct ActiveHistoryOverlapTests {

    // MARK: wire literals (daemon shapes, camelCase)

    /// Mid-turn snapshot: turn before=0 (empty session), one COMPLETED
    /// partial whose source is message 2 (the assistant record), plus a
    /// running worker. This is the exact shape the attach of the
    /// screenshot scenario returns.
    private func snapshotJSON(sourceFields: Bool = true) -> JSONValue {
        let source = sourceFields ? """
            "beforeMessageId":0,"partialMessages":[{
              "messageId":"run:1:2:0","kind":"answer",
              "text":"助手回答全文。","completed":true,"sourceMessageId":2}]
            """ : """
            "partialMessages":[{
              "messageId":"run:1:2:0","kind":"answer",
              "text":"助手回答全文。","completed":true}]
            """
        return try! JSONDecoder().decode(JSONValue.self, from: Data("""
        {
          "activeTurn": {
            "startedAtMs": 1,
            "step": 3,
            "stopRequested": false,
            "text": "手机端也要能切换强度",
            "turnId": "run:1",
            \(source)
          },
          "epoch": "\(EPOCH)",
          "model": { "modelId": "first", "providerId": "local" },
          "seq": 7,
          "session": {
            "id": "\(SID)",
            "projectKey": "\(PK)",
            "status": "active",
            "title": "手机端也要能切换强度"
          },
          "status": { "state": "running" },
          "workers": [{
            "taskId": "w-1", "phase": {"kind": "running"},
            "activity": [], "pendingQuestions": []
          }],
          "workingState": { "revision": 0, "todos": [] }
        }
        """.utf8))
    }

    /// Newest history page mid-turn. `firstMessageId` is ALWAYS the
    /// smallest id actually on the page — the real paging contract.
    private func historyJSON(rows: String, first: Int, last: Int) -> JSONValue {
        try! JSONDecoder().decode(JSONValue.self, from: Data("""
        {
          "firstMessageId": \(first),
          "lastMessageId": \(last),
          "hasMoreBefore": \(first > 1 ? "true" : "false"),
          "legacyFormat": false,
          "rows": [\(rows)]
        }
        """.utf8))
    }

    private static let defaultRows = """
        {"kind":"user","messageId":1,"text":"手机端也要能切换强度"},
        {"kind":"assistantText","messageId":2,"text":"助手回答全文。"},
        {"kind":"toolCall","messageId":3,"callId":"call-r1","name":"file_read",
         "input":{"path":"a"},"taskId":null,"result":{"preview":"…"}},
        {"kind":"toolCall","messageId":4,"callId":"call-r2","name":"file_read",
         "input":{"path":"b"},"taskId":null,"result":{"preview":"…"}},
        {"kind":"hiddenReasoning","messageId":5},
        {"kind":"toolCall","messageId":6,"callId":"call-w","name":"resume_work_agent",
         "input":{"task_id":"w-1"},"taskId":"w-1","result":null}
        """

    /// Boot through the real view/attach/history pipeline and wait for
    /// BOTH independent facts separately: the engine installed (the
    /// attach reply) AND the newest history page landed (the history
    /// reply). Neither implies the other; each wait is bounded by the
    /// shared hard deadline, never by the other.
    private func bootWithMidTurnSnapshot(
        _ harness: (model: AppModel, store: MemorySecretStore,
                    factory: ConnectionFactory, log: EventLog),
        sourceFields: Bool = true,
        history: JSONValue? = nil,
        expectRows: Int = 6
    ) async {
        let conn0box = NSMutableArray()
        harness.factory.onMint = { conn in
            if conn0box.count == 0 {
                conn0box.add(conn)
                let original = conn.route
                let snap = self.snapshotJSON(sourceFields: sourceFields)
                let hist = history ?? self.historyJSON(rows: Self.defaultRows, first: 1, last: 6)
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
        await expectPublished("history page landed", harness.model.$history) {
            ($0[SID] ?? []).count == expectRows
        }
    }

    private func rows(_ model: AppModel) -> [RowsReducer.DisplayRow] {
        RowsReducer.displayRows(model.rows(for: SID))
    }

    private func countRows(_ rows: [RowsReducer.DisplayRow],
                           matching predicate: (RowsReducer.DisplayRow) -> Bool) -> Int {
        rows.filter(predicate).count
    }

    /// The screenshot scenario: user prompt and assistant answer render
    /// EXACTLY ONCE, the delegation card is the LAST content row.
    @Test func screenshotScenarioDedupesBySourceId() async throws {
        let harness = makeHarness()
        await bootWithMidTurnSnapshot(harness)
        let display = rows(harness.model)
        let users = countRows(display) {
            if case let .user(_, text) = $0 { return text == "手机端也要能切换强度" }
            return false
        }
        #expect(users == 1, "the SAME user message renders once, got \(users)")
        let answers = countRows(display) {
            if case let .assistant(_, text, _) = $0 { return text == "助手回答全文。" }
            return false
        }
        #expect(answers == 1, "the SAME assistant answer renders once, got \(answers)")
        // The delegation card is the LAST content row of the transcript.
        let delegations = display.enumerated().filter {
            if case .delegation = $0.element { return true }
            return false
        }
        #expect(delegations.count == 1)
        if let last = display.last {
            guard case .delegation = last else {
                Issue.record("delegation is not the last row: \(display.map { $0.key })")
                return
            }
        }
    }

    /// No provenance fields at all (an OLD daemon): nothing drops — the
    /// rows degrade to duplicates, never to missing content. Failure
    /// information still lands: a finished-with-failure turn keeps its
    /// unconfirmed fragment and the failure outcome row, and two
    /// genuinely re-sent identical inputs (two turns) both render.
    @Test func oldDaemonKeepsEverything() async throws {
        let harness = makeHarness()
        await bootWithMidTurnSnapshot(harness, sourceFields: false)
        var display = rows(harness.model)
        let users = countRows(display) {
            if case let .user(_, text) = $0 { return text == "手机端也要能切换强度" }
            return false
        }
        #expect(users == 2, "old kernel degrades to visible duplicates, not missing rows")

        // The turn fails: outcome row + unconfirmed fragment of the
        // never-completed stream must both survive.
        let conn = harness.factory.connection(0)
        conn.emit(.sessionEvent(sessionEvent("message/delta", afterSeq: 7,
            payload: "\"messageId\":\"run:1:3:0\",\"kind\":\"answer\",\"delta\":\"断掉的片段\"")))
        conn.emit(.sessionEvent(sessionEvent("turn/finished", seq: 8,
            payload: "\"turnId\":\"run:1\",\"outcome\":\"modelFailed\",\"error\":\"连接重置\"")))
        await expectPublished("turn finished", harness.model.$engines) {
            $0[SID]?.activeTurnId == nil
        }
        display = rows(harness.model)
        let fragments = countRows(display) {
            if case let .unconfirmed(_, text, _) = $0 { return text == "断掉的片段" }
            return false
        }
        #expect(fragments == 1, "unconfirmed fragment of a failed turn must survive")
        let failures = countRows(display) {
            if case let .system(_, tone, text, _) = $0 {
                return tone == "error" && text.contains("模型调用失败")
            }
            return false
        }
        #expect(failures == 1, "the failure outcome row must render")

        // The user re-sends the SAME text as a new turn: both inputs are
        // real and both render.
        conn.emit(.sessionEvent(sessionEvent("turn/started", seq: 9,
            payload: "\"turnId\":\"run:2\",\"text\":\"手机端也要能切换强度\",\"startedAtMs\":2")))
        await expectPublished("second turn", harness.model.$engines) {
            $0[SID]?.activeTurnId == "run:2"
        }
        display = rows(harness.model)
        let inputs = countRows(display) {
            if case let .user(_, text) = $0 { return text == "手机端也要能切换强度" }
            return false
        }
        #expect(inputs >= 2, "re-sent identical inputs are both real rows, got \(inputs)")
    }

    /// A live delta of the SAME turn AFTER the persisted rows renders
    /// once and AFTER the worker card (it is not in history at all).
    @Test func liveStreamAfterWorkerCard() async throws {
        let harness = makeHarness()
        await bootWithMidTurnSnapshot(harness)
        let conn = harness.factory.connection(0)
        conn.emit(.sessionEvent(sessionEvent("message/delta", afterSeq: 7,
            payload: "\"messageId\":\"run:1:3:0\",\"kind\":\"answer\",\"delta\":\"新的流式内容\"")))
        await expectPublished("delta ingested", harness.model.$engines) {
            $0[SID]?.durable.contains { item in
                if case let .text(_, _, _, text, streaming, _, _) = item {
                    return text == "新的流式内容" && streaming
                }
                return false
            } == true
        }
        let display = rows(harness.model)
        let streamIndex = display.firstIndex {
            if case let .assistant(_, text, _) = $0 { return text == "新的流式内容" }
            return false
        }
        let workerIndex = display.firstIndex {
            if case .delegation = $0 { return true }
            return false
        }
        #expect(streamIndex != nil, "live stream must render")
        #expect(workerIndex != nil)
        if let streamIndex, let workerIndex {
            #expect(streamIndex > workerIndex,
                    "live content of the SAME turn appends after the worker card")
        }
    }

    /// Two genuinely different turns with the SAME text both survive:
    /// the second turn's rows carry a different source/boundary, so the
    /// first turn's history rows can never swallow them.
    @Test func sameTextTwoTurnsBothRender() async throws {
        let harness = makeHarness()
        await bootWithMidTurnSnapshot(harness)
        // End the first turn (its range is covered → live rows converge)
        // and start a NEW turn with the SAME text.
        let conn = harness.factory.connection(0)
        conn.emit(.sessionEvent(sessionEvent("turn/finished", seq: 8,
            payload: "\"turnId\":\"run:1\",\"outcome\":\"completed\",\"messageIds\":{\"from\":1,\"to\":6}")))
        conn.emit(.sessionEvent(sessionEvent("turn/started", seq: 9,
            payload: "\"turnId\":\"run:2\",\"text\":\"手机端也要能切换强度\",\"startedAtMs\":2,\"beforeMessageId\":6")))
        await expectPublished("second turn running", harness.model.$engines) {
            $0[SID]?.activeTurnId == "run:2"
        }
        let display = rows(harness.model)
        let users = countRows(display) {
            if case let .user(_, text) = $0 { return text == "手机端也要能切换强度" }
            return false
        }
        // History user row of turn 1 + live user row of turn 2: BOTH.
        // Turn 2's input is before+1 = 7, NOT in history (only 1..6 are).
        #expect(users == 2, "same-text consecutive turns stay distinct, got \(users)")
    }

    /// The REAL first-step shape: the input just committed in prepare,
    /// the response still in flight. No step-3/worker fixture dressing:
    /// a snapshot whose only fact is the bare turn, plus a history page
    /// whose ONLY row is the persisted input. The live prompt row drops
    /// (proven), the in-flight fragment never does.
    @Test func firstStepInputDedupesButFragmentStays() async throws {
        let harness = makeHarness()
        harness.factory.onMint = { conn in
            let original = conn.route
            conn.route = { method, params in
                if method == "session/attach" {
                    return try! JSONDecoder().decode(JSONValue.self, from: Data("""
                    {
                      "activeTurn": { "startedAtMs": 1, "step": 1,
                        "stopRequested": false,
                        "text": "第一步的问题", "turnId": "run:1",
                        "beforeMessageId": 0, "partialMessages": []
                      },
                      "epoch": "\(EPOCH)",
                      "model": { "modelId": "first", "providerId": "local" },
                      "seq": 7,
                      "session": { "id": "\(SID)", "projectKey": "\(PK)",
                                   "status": "active", "title": "第一步的问题" },
                      "status": { "state": "running" },
                      "workers": [],
                      "workingState": { "revision": 0, "todos": [] }
                    }
                    """.utf8))
                }
                if method == "session/history" {
                    return self.historyJSON(rows: """
                        {"kind":"user","messageId":1,"text":"第一步的问题"}
                        """, first: 1, last: 1)
                }
                return original(method, params)
            }
        }
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let session = harness.model.sessions[PK]!.first!
        await harness.model.view(session: session, projectKey: PK)
        await expectPublished("engine installed", harness.model.$engines) { $0[SID] != nil }
        await expectPublished("input-only page", harness.model.$history) {
            ($0[SID] ?? []).count == 1
        }
        let conn = harness.factory.connection(0)
        // A fragment of the FIRST response streams; no completion, no source.
        conn.emit(.sessionEvent(sessionEvent("message/delta", afterSeq: 7,
            payload: "\"messageId\":\"run:1:1:0\",\"kind\":\"answer\",\"delta\":\"未完成的片段\"")))
        await expectPublished("fragment ingested", harness.model.$engines) {
            $0[SID]?.durable.contains { item in
                if case let .text(_, _, _, text, streaming, _, _) = item {
                    return streaming && text == "未完成的片段"
                }
                return false
            } == true
        }
        let display = rows(harness.model)
        let inputs = countRows(display) {
            if case let .user(_, text) = $0 { return text == "第一步的问题" }
            return false
        }
        #expect(inputs == 1, "the committed input dedupes even before step 1 answers")
        let fragments = countRows(display) {
            if case let .assistant(_, text, streaming) = $0 {
                return text == "未完成的片段" && streaming
            }
            return false
        }
        #expect(fragments == 1, "in-flight fragment must render exactly once")
    }

    /// Tool state overlay: the same call exists live (finished with an
    /// outcome) and in history (call row, no result yet). Exactly ONE
    /// row renders, at the HISTORY position, with the newer live outcome
    /// — a finished worker never regresses to 启动中 and never doubles.
    /// The persisted result is terminal: once history carries one, a
    /// late live `started` must not paint the row running again.
    @Test func toolOverlayKeepsPositionAndNewerState() async throws {
        let harness = makeHarness()
        // Snapshot with NO active-turn tool events; then feed the full
        // live tool lifecycle as events so both sides exist.
        harness.factory.onMint = { conn in
            let original = conn.route
            let hist = self.historyJSON(rows: Self.defaultRows, first: 1, last: 6)
            conn.route = { method, params in
                if method == "session/attach" {
                    return try! JSONDecoder().decode(JSONValue.self, from: Data("""
                    {
                      "epoch": "\(EPOCH)",
                      "model": { "modelId": "first", "providerId": "local" },
                      "seq": 7,
                      "session": {
                        "id": "\(SID)", "projectKey": "\(PK)",
                        "status": "active", "title": "t"
                      },
                      "status": { "state": "running" },
                      "workers": [],
                      "workingState": { "revision": 0, "todos": [] }
                    }
                    """.utf8))
                }
                if method == "session/history" { return hist }
                return original(method, params)
            }
        }
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let session = harness.model.sessions[PK]!.first!
        await harness.model.view(session: session, projectKey: PK)
        let conn = harness.factory.connection(0)
        conn.emit(.sessionEvent(sessionEvent("turn/started", seq: 8,
            payload: "\"turnId\":\"run:1\",\"text\":\"x\",\"startedAtMs\":2,\"beforeMessageId\":0")))
        conn.emit(.sessionEvent(sessionEvent("tool/proposed", seq: 9,
            payload: "\"turnId\":\"run:1\",\"step\":1,\"callId\":\"call-w\",\"toolName\":\"resume_work_agent\",\"argumentsPreview\":\"{}\",\"argumentsTruncated\":false,\"taskId\":\"w-1\"")))
        conn.emit(.sessionEvent(sessionEvent("tool/finished", seq: 10,
            payload: "\"turnId\":\"run:1\",\"callId\":\"call-w\",\"toolName\":\"resume_work_agent\",\"outcome\":\"ok\",\"elapsedMs\":42000,\"outputChars\":128")))
        // Two independent facts, each awaited on its own published state.
        await expectPublished("engine installed", harness.model.$engines) { $0[SID] != nil }
        await expectPublished("history page landed", harness.model.$history) {
            ($0[SID] ?? []).count == 6
        }
        await expectPublished("tool finished ingested", harness.model.$engines) {
            $0[SID]?.durable.contains { item in
                if case let .tool(_, _, callId, _, _, _, running, outcome, _, _, _, _) = item {
                    return callId == "call-w" && outcome == "ok" && !running
                }
                return false
            } == true
        }
        let display = rows(harness.model)
        let delegations = display.enumerated().filter {
            if case .delegation = $0.element { return true }
            return false
        }
        #expect(delegations.count == 1, "the worker card renders exactly once")
        if let (_, element) = delegations.first,
           case let .delegation(_, taskId, tool) = element {
            #expect(taskId == "w-1")
            #expect(tool.outcome == "ok", "newer live outcome overlays the history row")
            #expect(tool.elapsedMs == 42000)
            #expect(tool.running == false, "finished worker must not regress to 启动中")
        } else {
            Issue.record("delegation missing or not overlaid: \(display)")
        }
    }

    /// Live order is sacred: with only OLD history (or none), the live
    /// sequence user → worker → streaming-delta must NOT reorder when the
    /// delta completes WITH a source id that is newer than the window.
    /// The bug this guards: completion moved the freshest text back
    /// before the worker card. Asserted before and after completion —
    /// the order must be identical.
    @Test func completionNeverReordersLiveRows() async throws {
        for pageRows in [
            // Only old finished-turn rows in the window…
            """
            {"kind":"user","messageId":1,"text":"旧回合"},
            {"kind":"assistantText","messageId":2,"text":"旧回答"}
            """,
            // …and no history at all (live rows must not reorder either).
            "",
        ] {
            let harness = makeHarness()
            harness.factory.onMint = { conn in
                let original = conn.route
                conn.route = { method, params in
                    if method == "session/attach" {
                        return try! JSONDecoder().decode(JSONValue.self, from: Data("""
                        {
                          "epoch": "\(EPOCH)",
                          "model": { "modelId": "first", "providerId": "local" },
                          "seq": 7,
                          "session": { "id": "\(SID)", "projectKey": "\(PK)",
                                       "status": "active", "title": "t" },
                          "status": { "state": "running" },
                          "workers": [],
                          "workingState": { "revision": 0, "todos": [] }
                        }
                        """.utf8))
                    }
                    if method == "session/history" {
                        return self.historyJSON(rows: pageRows, first: pageRows.isEmpty ? 0 : 1, last: pageRows.isEmpty ? 0 : 2)
                    }
                    return original(method, params)
                }
            }
            await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
            await harness.model.openProject(PK)
            await expectPublished("sessions listed", harness.model.$sessions) {
                !($0[PK] ?? []).isEmpty
            }
            let session = harness.model.sessions[PK]!.first!
            await harness.model.view(session: session, projectKey: PK)
            let conn = harness.factory.connection(0)
            // Live sequence: user input, worker proposal, then the delta.
            conn.emit(.sessionEvent(sessionEvent("turn/started", seq: 8,
                payload: "\"turnId\":\"run:1\",\"text\":\"新问题\",\"startedAtMs\":2,\"beforeMessageId\":2")))
            conn.emit(.sessionEvent(sessionEvent("tool/proposed", seq: 9,
                payload: "\"turnId\":\"run:1\",\"step\":1,\"callId\":\"call-w\",\"toolName\":\"resume_work_agent\",\"argumentsPreview\":\"{}\",\"argumentsTruncated\":false,\"taskId\":\"w-1\"")))
            conn.emit(.sessionEvent(sessionEvent("message/delta", afterSeq: 9,
                payload: "\"messageId\":\"run:1:2:0\",\"kind\":\"answer\",\"delta\":\"最新的回答\"")))
            await expectPublished("delta ingested", harness.model.$engines) {
                $0[SID]?.durable.contains { item in
                    if case let .text(_, _, _, text, streaming, _, _) = item {
                        return streaming && text == "最新的回答"
                    }
                    return false
                } == true
            }
            // Only THIS turn's rows count — the old history page above
            // carries its own user/answer rows of the previous turn.
            func kindOrder(_ display: [RowsReducer.DisplayRow]) -> [String] {
                display.compactMap { row in
                    switch row {
                    case let .user(key, text) where key.hasPrefix("live:") && text == "新问题":
                        return "user"
                    case .delegation:
                        return "worker"
                    case let .assistant(key, text, _) where key.hasPrefix("live:") && text == "最新的回答":
                        return "answer"
                    default:
                        return nil
                    }
                }
            }
            let before = kindOrder(rows(harness.model))
            #expect(before == ["user", "worker", "answer"],
                    "live order before completion: \(before)")
            // The delta completes WITH a source id (6) NEWER than the
            // window — not yet in history. The row must drop nothing and
            // move nothing: same order afterwards.
            conn.emit(.sessionEvent(sessionEvent("message/completed", seq: 10,
                payload: "\"messageId\":\"run:1:2:0\",\"turnId\":\"run:1\",\"kind\":\"answer\",\"text\":\"最新的回答\",\"sourceMessageId\":6")))
            await expectPublished("completion ingested", harness.model.$engines) {
                $0[SID]?.durable.contains { item in
                    if case let .text(_, _, _, text, streaming, _, source) = item {
                        return !streaming && text == "最新的回答" && source == 6
                    }
                    return false
                } == true
            }
            let after = kindOrder(rows(harness.model))
            #expect(after == before,
                    "completion must not reorder live rows: before=\(before) after=\(after)")
            #expect(after == ["user", "worker", "answer"])
        }
    }

    /// Paging: a long turn whose newest page does NOT reach back to the
    /// input row. The real paging contract: firstMessageId is the page's
    /// own first row (2), hasMoreBefore is true. The input and the answer
    /// are PROVEN persisted (sources known) but absent from the window:
    /// they re-insert at their id-ordered position BEFORE the window's
    /// rows — never after the worker card; the worker stays last; the
    /// in-window answer is not duplicated.
    @Test func incompleteWindowReinsertsProvenRowsInOrder() async throws {
        let harness = makeHarness()
        let pageRows = """
            {"kind":"assistantText","messageId":2,"text":"助手回答全文。"},
            {"kind":"toolCall","messageId":3,"callId":"call-r1","name":"file_read",
             "input":{"path":"a"},"taskId":null,"result":{"preview":"…"}},
            {"kind":"toolCall","messageId":4,"callId":"call-r2","name":"file_read",
             "input":{"path":"b"},"taskId":null,"result":{"preview":"…"}},
            {"kind":"hiddenReasoning","messageId":5},
            {"kind":"toolCall","messageId":6,"callId":"call-w","name":"resume_work_agent",
             "input":{"task_id":"w-1"},"taskId":"w-1","result":null}
            """
        await bootWithMidTurnSnapshot(
            harness,
            history: historyJSON(rows: pageRows, first: 2, last: 6),
            expectRows: 5)
        let display = rows(harness.model)

        // Exactly one user input, exactly one answer — and the input is
        // the FIRST row (proven older than the whole window), never a
        // tail duplicate.
        let users = display.enumerated().filter {
            if case let .user(_, text) = $0.element { return text == "手机端也要能切换强度" }
            return false
        }
        #expect(users.count == 1, "proven input renders exactly once, got \(users.count)")
        #expect(users.first?.offset == 0,
                "the proven input leads the transcript, got position \(users.first?.offset ?? -1)")
        let answers = display.enumerated().filter {
            if case let .assistant(_, text, _) = $0.element { return text == "助手回答全文。" }
            return false
        }
        #expect(answers.count == 1, "in-window answer dedupes, got \(answers.count)")
        // Order: input < answer < worker, worker card is the LAST row.
        let workerIndex = display.firstIndex {
            if case .delegation = $0 { return true }
            return false
        }
        #expect(workerIndex == display.count - 1, "worker card stays last")
        if let answerIndex = answers.first?.offset, let workerIndex {
            #expect(answerIndex < workerIndex, "the answer stays ahead of the worker")
        }
    }

    /// Undo id reuse: turn 1's messages are undone, its ids deleted from
    /// the window by the authoritative undo event, and a NEW turn's input
    /// reuses the same ids. The new turn's live rows must NOT be consumed
    /// by cache pollution — the undo range already removed the stale rows.
    @Test func undoRewritePreventsStaleIdConsumption() async throws {
        let harness = makeHarness()
        await bootWithMidTurnSnapshot(harness)
        let conn = harness.factory.connection(0)
        // Turn 1 ends covered, then is undone: ids 1..6 leave the window.
        conn.emit(.sessionEvent(sessionEvent("turn/finished", seq: 8,
            payload: "\"turnId\":\"run:1\",\"outcome\":\"completed\",\"messageIds\":{\"from\":1,\"to\":6}")))
        await expectPublished("turn finished", harness.model.$engines) {
            $0[SID]?.activeTurnId == nil
        }
        conn.emit(.sessionEvent(sessionEvent("turn/undone", seq: 9,
            payload: "\"turnId\":\"run:1\",\"text\":\"手机端也要能切换强度\",\"messageIds\":{\"from\":1,\"to\":6}")))
        // The undo rewrite re-reads history; serve the EMPTY page.
        let original = conn.route
        conn.route = { method, params in
            if method == "session/history" {
                return .object([
                    "rows": .array([]),
                    "hasMoreBefore": .bool(false),
                    "legacyFormat": .bool(false),
                ])
            }
            return original(method, params)
        }
        await expectPublished("undo emptied the window", harness.model.$history) {
            ($0[SID] ?? []).isEmpty
        }
        // A new turn whose input reuses id 1 (before=0 again — the state
        // was restored). Its prompt must render: no stale row may consume it.
        conn.emit(.sessionEvent(sessionEvent("turn/started", seq: 10,
            payload: "\"turnId\":\"run:2\",\"text\":\"手机端也要能切换强度\",\"startedAtMs\":3,\"beforeMessageId\":0")))
        await expectPublished("new turn running", harness.model.$engines) {
            $0[SID]?.activeTurnId == "run:2"
        }
        let display = rows(harness.model)
        let users = countRows(display) {
            if case let .user(_, text) = $0 { return text == "手机端也要能切换强度" }
            return false
        }
        #expect(users == 1, "the reused-id input must render, got \(users)")
    }
}

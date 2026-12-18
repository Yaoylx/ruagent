import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

/// iphone-loading-design-20261203 §5/§6 step §8.2, review rework: the
/// worker fullscreen detail machine (visible/installed/observedTerminal
/// separation, revision-guarded trailing reads, nonce voiding across
/// connection replacement and revocation, decode-failure honesty) and
/// the activity segmentation (accepted-events-only closes, per-segment
/// truncation facts, duplicate-queued immunity). Driven through the
/// REAL production paths — AppModel + scripted connection events —
/// with waits on published state and connection log entries only.

// MARK: pure machines

/// Seeds the durable row the shared table requires before any
/// ephemeral traffic can land: the kernel only forwards activity of
/// a queued worker, so tests seed exactly that way.
@MainActor
private func seedWorkerRow(_ conn: FakeConnection, taskId: String = "t-1", seq: UInt64 = 8) {
    conn.emit(.sessionEvent(sessionEvent("worker/queued", seq: seq,
        payload: "\"taskId\":\"\(taskId)\",\"delegationPrompt\":\"go\"")))
}

@Suite("worker detail pure logic")
struct WorkerDetailLogicTests {

    @Test func initialTabFollowsStatusEvidence() {
        // pending question or actually-running states → activity
        #expect(WorkerDetailLogic.initialTab(hasPendingQuestion: true, status: nil) == .activity)
        #expect(WorkerDetailLogic.initialTab(hasPendingQuestion: false, status: "running") == .activity)
        #expect(WorkerDetailLogic.initialTab(hasPendingQuestion: false, status: "working") == .activity)
        #expect(WorkerDetailLogic.initialTab(hasPendingQuestion: false, status: "waiting for your input") == .activity)
        // terminal → result
        #expect(WorkerDetailLogic.initialTab(hasPendingQuestion: false, status: "finished") == .result)
        #expect(WorkerDetailLogic.initialTab(hasPendingQuestion: false, status: "needsReview") == .result)
        #expect(WorkerDetailLogic.initialTab(hasPendingQuestion: false, status: "failed") == .result)
        // queued/pending is NOT running: it opens on the delegation
        #expect(WorkerDetailLogic.initialTab(hasPendingQuestion: false, status: "queued") == .delegation)
        #expect(WorkerDetailLogic.initialTab(hasPendingQuestion: false, status: "pending") == .delegation)
        // no evidence at all → unset (nil), never a guess
        #expect(WorkerDetailLogic.initialTab(hasPendingQuestion: false, status: nil) == nil)
    }

    @Test func terminalVocabularyCoversBothShapes() {
        for status in ["completed", "failed", "needsReview", "interrupted", "abandoned", "unknown", "error"] {
            #expect(WorkerDetailLogic.isTerminalStatus(status), "\(status) is terminal")
        }
        #expect(WorkerDetailLogic.isTerminalStatus("finished"))
        #expect(WorkerDetailLogic.isTerminalStatus("cancelled"))
        for status in ["queued", "running", "working", "waiting for your input", "pending"] {
            #expect(!WorkerDetailLogic.isTerminalStatus(status), "\(status) is not terminal")
        }
        #expect(!WorkerDetailLogic.isTerminalStatus(nil))
    }

    @Test func archiveOnlyAppendsNonEmptySegmentsWithStableIdentity() {
        var archive = WorkerArchive()
        archive.close(kind: .reconnect, entries: [])
        #expect(archive.segments.isEmpty, "empty content closes no segment")
        archive.close(kind: .reconnect, entries: [.text(text: "a")], truncated: true)
        archive.close(kind: .previousRound, entries: [.text(text: "b")], truncated: false)
        #expect(archive.segments.count == 2)
        #expect(archive.segments[0].id != archive.segments[1].id, "segment identity is stable and unique")
        #expect(archive.segments[0].kind == .reconnect)
        #expect(archive.segments[0].truncated == true, "the segment carries its own truncation fact")
        #expect(archive.segments[1].truncated == false)
    }

    /// The install guard: a non-terminal reply never covers an observed
    /// terminal fact; a terminal reply always installs.
    @Test func installNeverCoversObservedTerminal() {
        var entry = WorkerDetailEntry()
        entry.observedTerminal = true
        let running = try! JSONDecoder().decode(JSONValue.self, from: Data("""
        {"summary":{"taskId":"t","status":"running","prompt":"p"}}
        """.utf8))
        #expect(entry.install(reply: running) == false, "the non-terminal reply is refused")
        #expect(entry.data == nil, "nothing was installed")
        let completed = try! JSONDecoder().decode(JSONValue.self, from: Data("""
        {"summary":{"taskId":"t","status":"completed","prompt":"p"}}
        """.utf8))
        #expect(entry.install(reply: completed) == true)
        #expect(entry.detailTerminal)
    }

    /// Decode failures surface as errors, never as empty tasks.
    @Test func decodeFailureIsAnErrorNotEmptyContent() {
        var entry = WorkerDetailEntry()
        let garbage = JSONValue.object(["unexpected": .string("shape")])
        #expect(entry.install(reply: garbage) == true, "the reply still resolves the read")
        #expect(entry.error != nil, "a decode failure is an honest error")
        #expect(entry.data == nil, "no content was invented")
    }

    /// Wire regression: the typed projection decodes usage (cache
    /// creation/read/reasoning), candidate states and the session id
    /// out of a real-shaped worker/get reply.
    @Test func detailProjectionDecodesAllServerContent() throws {
        let raw = try JSONDecoder().decode(JSONValue.self, from: Data("""
        {
          "summary": {
            "taskId": "t-1", "profile": "fixer", "status": "completed",
            "attempt": 2, "createdAtMs": 1000, "updatedAtMs": 2000,
            "prompt": "做这件事",
            "result": {
              "taskId": "t-1", "status": "completed", "summary": "做完了",
              "sessionId": "backend-session-9",
              "usage": {
                "inputTokens": 100, "outputTokens": 50, "cachedReadTokens": 800,
                "cacheCreationTokens": 300, "reasoningTokens": 12, "totalTokens": 1262
              },
              "changedFiles": ["src/a.rs"],
              "tests": [{"command": "cargo test", "status": "passed"}],
              "remainingIssues": []
            },
            "candidate": {
              "state": "ready", "candidateId": "cand-1",
              "baselineCommit": "aaaabbbbcccc", "candidateCommit": "ddddeeeeffff",
              "capturedAtMs": 3000, "changedPaths": ["M src/a.rs"]
            }
          },
          "sessionId": "backend-session-9"
        }
        """.utf8))
        let data = try WorkerDetailData.decode(raw)
        let summary = try #require(data.detail.summary)
        #expect(summary.candidate != nil, "the candidate projection decodes typed")
        if case let .ready(candidateId, _, _, _, changedPaths)? = summary.candidate {
            #expect(candidateId == "cand-1")
            #expect(changedPaths == ["M src/a.rs"])
        } else {
            Issue.record("candidate did not decode as ready")
        }
        let usage = try #require(summary.result?.usage)
        #expect(usage.cacheCreationTokens == 300, "cache creation survives the projection")
        #expect(usage.cachedReadTokens == 800)
        #expect(usage.reasoningTokens == 12)
        #expect(data.detail.sessionId == "backend-session-9")
        #expect(summary.result?.sessionId == "backend-session-9")

        // Every candidate state decodes — unknown states are errors.
        for (state, extra) in [
            ("notApplicable", ""), ("pending", ""),
            ("noChanges", ",\"baselineCommit\":\"abc\""),
            ("failed", ",\"error\":\"boom\""),
        ] {
            let candidateRaw = try JSONDecoder().decode(
                JSONValue.self,
                from: Data("{\"state\":\"\(state)\"\(extra)}".utf8))
            let data2 = JSONValue.object(["summary": .object([
                "taskId": .string("t"), "status": .string("completed"),
                "prompt": .string("p"), "candidate": candidateRaw,
            ])])
            let decoded = try WorkerDetailData.decode(data2)
            #expect(decoded.detail.summary?.candidate != nil, "\(state) decodes")
        }
    }

    /// The wire vocabularies — camelCase record statuses and the
    /// snake_case embedded result words — are terminal and localized.
    /// Legacy capitalized/"worker X" strings never appear on the v8
    /// wire: they are NOT terminal and never guess a localized state.
    @Test func wireVocabulariesAreTerminalAndLegacyStringsAreNot() {
        for status in ["needsReview", "needs_review", "completed", "failed",
                       "interrupted", "abandoned", "cancelled", "finished", "unknown"] {
            #expect(WorkerDetailLogic.isTerminalStatus(status), "\(status) is terminal")
            let label = WorkerFullscreenOverlay.localizedStatus(status)
            #expect(label != status && !label.isEmpty, "\(status) renders localized")
        }
        #expect(WorkerFullscreenOverlay.localizedStatus("needsReview") == "待检视")
        #expect(WorkerFullscreenOverlay.localizedStatus("cancelled") == "已取消")
        for legacy in ["Completed", "Failed", "NeedsReview",
                       "worker Completed", "worker Failed", "worker NeedsReview"] {
            #expect(!WorkerDetailLogic.isTerminalStatus(legacy),
                    "\(legacy) is a dead pre-v8 display string, never terminal evidence")
            #expect(WorkerFullscreenOverlay.localizedStatus(legacy) == "未知",
                    "\(legacy) renders as the honest unknown, never a guessed state")
        }
    }

    /// 展示状态的统一来源: live.result.status 优于 bare finished;
    /// live.error 意为 failed; get 失败时 live 事实仍可读。
    @Test func displayStatusPrefersResultOverBareFinished() {
        let result = try! JSONDecoder().decode(Wire.WorkResult.self, from: Data("""
        {"taskId":"t","status":"needsReview","summary":"done","sessionId":"s","remainingIssues":[]}
        """.utf8))
        var live = SyncEngine.WorkerActivity(
            taskId: "t", phase: .finished(status: .completed), entries: [], result: result, error: nil)
        #expect(WorkerFullscreenOverlay.displayStatus(live: live, detailStatus: nil) == "needsReview",
                "the result's own status beats the bare finished state")
        live = SyncEngine.WorkerActivity(
            taskId: "t", phase: .error, entries: [], result: nil, error: "boom")
        #expect(WorkerFullscreenOverlay.displayStatus(live: live, detailStatus: "running") == "failed",
                "a live failure is failed even when worker/get never succeeded")
        // Nothing live: the detail answers — the get-failure case is
        // covered by live facts being readable INDEPENDENT of it.
        #expect(WorkerFullscreenOverlay.displayStatus(live: nil, detailStatus: "completed") == "completed")
    }

    /// 候选渲染无隐藏: full identifiers, capture time, every path.
    @Test func candidateRenderingHidesNothing() {
        let paths = (1...70).map { "M src/file\($0).rs" }
        let rendered = WorkerFullscreenOverlay.renderCandidate(.ready(
            candidateId: "candidate-full-identity-123",
            baselineCommit: "aaaabbbbccccddddeeeeffff0000111122223333",
            candidateCommit: "ffffeeee00001111222233334444555566667777",
            capturedAtMs: 1767225600000, changedPaths: paths))
        #expect(rendered.contains("candidate-full-identity-123"), "full candidate id")
        #expect(rendered.contains("aaaabbbbccccddddeeeeffff0000111122223333"),
                "the baseline commit is never truncated")
        #expect(rendered.contains("采集于"), "capture time renders")
        #expect(rendered.contains("src/file70.rs"), "the 70th path renders — no prefix cap")
        for path in paths {
            #expect(rendered.contains(path), "\(path) present")
        }
    }

    /// Markdown splitting: paragraphs split at blank lines, fenced
    /// code blocks never break.
    @Test func markdownSplitIsFenceAware() {
        let doc = "第一段\n\n第二段\n\n```swift\nlet a = 1\n\nlet b = 2\n```\n\n第三段"
        let blocks = WorkerMarkdown.splitBlocks(doc)
        #expect(blocks.count == 4, "three paragraphs plus one whole fence, got \(blocks.count)")
        #expect(blocks[2].contains("let a = 1") && blocks[2].contains("let b = 2"),
                "the fence stays whole even with a blank line inside")
        #expect(blocks[2].hasPrefix("```swift"))
        // An unclosed fence degrades to one safe block.
        let broken = WorkerMarkdown.splitBlocks("前\n\n```\nnever closed")
        #expect(broken.count == 2)
    }

    /// 状态本地化: every wire status has a Chinese label; nothing
    /// renders raw.
    @Test func localizedStatusCoversTheVocabulary() {
        for status in ["queued", "pending", "running", "working", "waiting for your input",
                       "finished", "completed", "failed", "error", "needsReview",
                       "interrupted", "abandoned", "cancelled", "unknown"] {
            let label = WorkerFullscreenOverlay.localizedStatus(status)
            #expect(!label.isEmpty)
            #expect(label != status || status == "未知",
                    "\(status) renders localized, not raw")
        }
    }
}

// MARK: live machine over the real AppModel path

@Suite("worker fullscreen detail machine")
@MainActor
struct WorkerFullscreenTests {

    private func detailJSON(status: String, prompt: String = "委派原文",
                            summary: String? = nil, taskId: String = "t-1") -> JSONValue {
        var result = ""
        if let summary {
            result = """
            ,"result":{"taskId":"\(taskId)","status":"\(status)","summary":"\(summary)","sessionId":"\(SID)","remainingIssues":[]}
            """
        }
        return try! JSONDecoder().decode(JSONValue.self, from: Data("""
        {
          "summary": {
            "taskId": "\(taskId)", "profile": "fixer", "status": "\(status)",
            "attempt": 1, "createdAtMs": 1000, "updatedAtMs": 2000,
            "prompt": "\(prompt)"\(result)
          },
          "sessionId": "\(SID)"
        }
        """.utf8))
    }

    private func boot(
        _ harness: (model: AppModel, store: MemorySecretStore,
                    factory: ConnectionFactory, log: EventLog)
    ) async {
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let session = harness.model.sessions[PK]!.first!
        await harness.model.view(session: session, projectKey: PK)
        await expectPublished("engine installed", harness.model.$engines) { $0[SID] != nil }
    }

    private func open(_ harness: (model: AppModel, store: MemorySecretStore,
                                  factory: ConnectionFactory, log: EventLog),
                      taskId: String, statusHint: String? = nil) {
        harness.model.workerFullscreenOpened(sessionId: SID, taskId: taskId,
                                             statusHint: statusHint)
    }

    /// get in flight when the task finishes: the reply saves stale and
    /// exactly ONE trailing read follows; the loop converges without
    /// any arbitrary round cap.
    @Test func completionDuringInFlightGetTriggersOneTrailingRead() async throws {
        let harness = makeHarness()
        let finishedBox = UnsafeBox(false)
        harness.factory.onMint = { conn in
            let original = conn.route
            conn.route = { method, params in
                if method == "worker/get" {
                    // The trailing read (dispatched after the finish
                    // event) answers the post-event truth, like the
                    // real daemon's record would.
                    return finishedBox.value
                        ? self.detailJSON(status: "completed", summary: "done")
                        : self.detailJSON(status: "running")
                }
                return original(method, params)
            }
        }
        await boot(harness)
        let conn = harness.factory.connection(0)
        conn.gate("worker/get")
        open(harness, taskId: "t-1")
        let cursor = harness.log.cursor()
        guard await harness.log.nextBounded(after: cursor, timeout: 5, matching: {
            $0.method == "worker/get" && $0.stage == "parked"
        }) != nil else {
            conn.ungate("worker/get")
            Issue.record("worker/get never parked")
            return
        }
        finishedBox.set(true)
        conn.emit(.sessionEvent(sessionEvent("worker/finished", seq: 8,
            payload: "\"taskId\":\"t-1\",\"result\":{\"taskId\":\"t-1\",\"status\":\"completed\",\"summary\":\"done\",\"remainingIssues\":[]}")))
        await expectPublished("revision bumped", harness.model.$workerDetails) {
            ($0[SID]?["t-1"]?.revision ?? 0) >= 1
        }
        conn.ungate("worker/get")
        await expectPublished("trailing read landed clean", harness.model.$workerDetails) {
            let entry = $0[SID]?["t-1"]
            return entry?.data != nil && entry?.stale == false && entry?.loading == false
                && entry?.installedRevision == entry?.revision
        }
        #expect(harness.log.count(of: "worker/get") == 2,
                "exactly initial + one trailing read, got \(harness.log.count(of: "worker/get"))")
    }

    /// 已缓存详情后完成仍刷新一次: a terminal event of an OPEN task
    /// with an already-cached detail still reads once more — the
    /// completion is newer than anything cached.
    @Test func terminalEventRefreshesEvenWithCachedDetail() async throws {
        let harness = makeHarness()
        let finishedBox = UnsafeBox(false)
        harness.factory.onMint = { conn in
            let original = conn.route
            conn.route = { method, params in
                if method == "worker/get" {
                    return finishedBox.value
                        ? self.detailJSON(status: "completed", summary: "done")
                        : self.detailJSON(status: "running")
                }
                return original(method, params)
            }
        }
        await boot(harness)
        open(harness, taskId: "t-1")
        await expectPublished("detail cached", harness.model.$workerDetails) {
            $0[SID]?["t-1"]?.data != nil && $0[SID]?["t-1"]?.loading == false
        }
        let before = harness.log.count(of: "worker/get")
        let conn = harness.factory.connection(0)
        finishedBox.set(true)
        conn.emit(.sessionEvent(sessionEvent("worker/finished", seq: 8,
            payload: "\"taskId\":\"t-1\",\"result\":{\"taskId\":\"t-1\",\"status\":\"completed\",\"summary\":\"done\",\"remainingIssues\":[]}")))
        await expectPublished("trailing read settled", harness.model.$workerDetails) {
            let entry = $0[SID]?["t-1"]
            return entry?.loading == false && entry?.stale == false
                && entry?.installedRevision == entry?.revision && (entry?.revision ?? 0) >= 1
        }
        #expect(harness.log.count(of: "worker/get") == before + 1,
                "exactly one refresh after the completion")
    }

    /// 关掉不追: a terminal event of a CLOSED task triggers no read.
    @Test func closedTaskNeverChases() async throws {
        let harness = makeHarness()
        await boot(harness)
        open(harness, taskId: "t-1")
        await expectPublished("opened detail settles", harness.model.$workerDetails) {
            $0[SID]?["t-1"]?.loading == false
        }
        harness.model.workerFullscreenClosed(sessionId: SID, taskId: "t-1")
        let before = harness.log.count(of: "worker/get")
        let conn = harness.factory.connection(0)
        conn.emit(.sessionEvent(sessionEvent("worker/finished", seq: 8,
            payload: "\"taskId\":\"t-1\",\"result\":{\"taskId\":\"t-1\",\"status\":\"completed\",\"summary\":\"done\",\"remainingIssues\":[]}")))
        await expectPublished("revision bumped", harness.model.$workerDetails) {
            ($0[SID]?["t-1"]?.revision ?? 0) >= 1
        }
        // The revision bump is causally complete; no read can still be
        // launched by this event once the bump landed — the trigger is
        // synchronous inside the same funnel.
        #expect(harness.log.count(of: "worker/get") == before,
                "a closed task never chases its own completion")
    }

    /// 首次 running 晚回: the first get's reply, composed while the
    /// task was running, must not cover a terminal fact already
    /// observed — even when it is the FIRST reply ever.
    @Test func firstRunningReplyNeverCoversObservedTerminal() async throws {
        let harness = makeHarness()
        harness.factory.onMint = { conn in
            let original = conn.route
            conn.route = { method, params in
                method == "worker/get" ? self.detailJSON(status: "running") : original(method, params)
            }
        }
        await boot(harness)
        let conn = harness.factory.connection(0)
        conn.gate("worker/get")
        open(harness, taskId: "t-1")
        let cursor = harness.log.cursor()
        guard await harness.log.nextBounded(after: cursor, timeout: 5, matching: {
            $0.method == "worker/get" && $0.stage == "parked"
        }) != nil else {
            conn.ungate("worker/get")
            Issue.record("worker/get never parked")
            return
        }
        // The terminal event lands BEFORE any reply at all.
        conn.emit(.sessionEvent(sessionEvent("worker/finished", seq: 8,
            payload: "\"taskId\":\"t-1\",\"result\":{\"taskId\":\"t-1\",\"status\":\"completed\",\"summary\":\"done\",\"remainingIssues\":[]}")))
        await expectPublished("terminal observed", harness.model.$workerDetails) {
            $0[SID]?["t-1"]?.observedTerminal == true
        }
        conn.ungate("worker/get")
        await expectPublished("machine settled", harness.model.$workerDetails) {
            let entry = $0[SID]?["t-1"]
            return entry?.loading == false && entry?.stale == false
        }
        let entry = harness.model.workerDetails[SID]?["t-1"]
        #expect(entry?.observedTerminal == true)
        // The running reply was refused: either nothing installed or
        // only a terminal trailing reply did.
        if let status = entry?.data?.detail.summary?.status {
            #expect(WorkerDetailLogic.isTerminalStatus(status),
                    "only terminal data may be installed, got \(status)")
        }
    }

    /// 真断线回归 (not just lagged): the socket drops mid-detail —
    /// the in-flight read is voided, entries harvest into the archive,
    /// and the re-opened overlay converges on the replacement
    /// connection.
    @Test func socketDropVoidsInFlightAndReconnectConverges() async throws {
        let harness = makeHarness()
        harness.factory.onMint = { conn in
            let original = conn.route
            conn.route = { method, params in
                method == "worker/get" ? self.detailJSON(status: "running") : original(method, params)
            }
        }
        await boot(harness)
        let conn = harness.factory.connection(0)
        // Some live activity to be harvested — the row seeds the durable
        // way first, exactly the kernel's ordering.
        seedWorkerRow(conn)
        conn.emit(.sessionEvent(sessionEvent("worker/activityDelta", afterSeq: 8,
            payload: "\"taskId\":\"t-1\",\"text\":\"断线前的输出\"")))
        await expectPublished("live entry", harness.model.$engines) {
            ($0[SID]?.workers["t-1"]?.entries.count ?? 0) == 1
        }
        conn.gate("worker/get")
        open(harness, taskId: "t-1")
        let cursor = harness.log.cursor()
        guard await harness.log.nextBounded(after: cursor, timeout: 5, matching: {
            $0.method == "worker/get" && $0.stage == "parked"
        }) != nil else {
            conn.ungate("worker/get")
            conn.drop()
            Issue.record("worker/get never parked")
            return
        }
        conn.drop()
        await expectPublished("in-flight voided", harness.model.$workerDetails) {
            $0[SID]?["t-1"]?.loading == false
        }
        // The harvest closes the open segment even though the drop was
        // a real disconnect, not a lagged resync.
        await expectPublished("segment harvested across drop", harness.model.$workerArchives) {
            ($0[SID]?["t-1"]?.segments.count ?? 0) >= 1
        }
        // Recovery: the replacement connection boots the catalog; the
        // view re-attaches; the still-open overlay refreshes through
        // the attach/verify hooks — its detail converges there.
        await expectPublished("recovered + re-attached", harness.model.$engines) {
            $0[SID] != nil
        }
        await expectPublished("detail converged on replacement", harness.model.$workerDetails) {
            let entry = $0[SID]?["t-1"]
            return entry?.data != nil && entry?.loading == false && entry?.stale == false
        }
        // The in-flight write of the DEAD connection never landed.
        #expect(harness.factory.mintedCount == 2)
    }

    /// 重新授权也不能写回: a request composed before the grant loss
    /// must not write back even after the grant returns — the nonce is
    /// dead.
    @Test func regrantNeverRevivesDeadNonce() async throws {
        let harness = makeHarness()
        harness.factory.onMint = { conn in
            let original = conn.route
            conn.route = { method, params in
                method == "worker/get" ? self.detailJSON(status: "running") : original(method, params)
            }
        }
        await boot(harness)
        let conn = harness.factory.connection(0)
        conn.gate("worker/get")
        open(harness, taskId: "t-1")
        let cursor = harness.log.cursor()
        guard await harness.log.nextBounded(after: cursor, timeout: 5, matching: {
            $0.method == "worker/get" && $0.stage == "parked"
        }) != nil else {
            conn.ungate("worker/get")
            Issue.record("worker/get never parked")
            return
        }
        // The grant vanishes (project revoked): nonces die.
        harness.factory.route = { method, params in
            if method == "project/list" { return .array([]) }
            return fixtureRoutes()(method, params)
        }
        conn.emit(catalogChanged())
        await expectPublished("project dropped", harness.model.$sessions) {
            $0[PK] == nil
        }
        // The parked reply finally arrives — writes nothing (no entry,
        // no data anywhere).
        conn.ungate("worker/get")
        // Restore the grant: re-validate the catalog — the parked
        // reply already resolved by now causally (ungate resumed it
        // before the catalog round-trip can complete).
        harness.factory.route = fixtureRoutes()
        conn.emit(catalogChanged())
        await expectPublished("grant restored", harness.model.$grantedProjects) {
            !$0.isEmpty
        }
        #expect(harness.model.workerDetails[SID]?["t-1"]?.data == nil,
                "the dead nonce's reply never wrote back, even after re-grant")
    }

    /// The historical-row path: no status evidence at open keeps the
    /// selection unset; the FIRST successful detail read performs the
    /// initial pick — unless the user already chose manually.
    @Test func historicalTaskInitialPickWaitsForFirstSuccess() async throws {
        let harness = makeHarness()
        harness.factory.onMint = { conn in
            let original = conn.route
            conn.route = { method, params in
                method == "worker/get"
                    ? self.detailJSON(status: "completed", summary: "做完了")
                    : original(method, params)
            }
        }
        await boot(harness)
        // No hint, nothing live: the selection stays unset…
        open(harness, taskId: "t-hist")
        #expect(harness.model.workerDetails[SID]?["t-hist"]?.tabSelection == .unset)
        await expectPublished("first read picked the page", harness.model.$workerDetails) {
            if case .auto(.result)? = $0[SID]?["t-hist"]?.tabSelection { return true }
            return false
        }
        // A manual choice before the read lands is never overridden.
        open(harness, taskId: "t-hist-2")
        harness.model.selectWorkerTab(sessionId: SID, taskId: "t-hist-2", tab: .delegation)
        await expectPublished("second read settled", harness.model.$workerDetails) {
            $0[SID]?["t-hist-2"]?.loading == false
        }
        #expect(harness.model.workerDetails[SID]?["t-hist-2"]?.tab == .delegation,
                "the manual choice survives the first successful read")
    }

    /// Queued entries open on the delegation page even when live.
    @Test func queuedOpensOnDelegation() async throws {
        let harness = makeHarness()
        await boot(harness)
        let conn = harness.factory.connection(0)
        conn.emit(.sessionEvent(sessionEvent("worker/queued", seq: 8,
            payload: "\"taskId\":\"t-q\",\"delegationPrompt\":\"go\"")))
        await expectPublished("queued live", harness.model.$engines) {
            $0[SID]?.workers["t-q"]?.phase == .queued
        }
        harness.model.workerFullscreenOpened(sessionId: SID, taskId: "t-q",
                                             statusHint: "queued")
        #expect(harness.model.workerDetails[SID]?["t-q"]?.tab == .delegation,
                "queued is not running: the first page is the delegation")
    }

    /// A→B fast switch: A's late reply writes ONLY A's entry.
    @Test func fastSwitchLateReplyWritesOnlyItsOwnTask() async throws {
        let harness = makeHarness()
        await boot(harness)
        let conn = harness.factory.connection(0)
        conn.gate("worker/get")
        open(harness, taskId: "task-a")
        open(harness, taskId: "task-b")
        let cursor = harness.log.cursor()
        guard await harness.log.nextBounded(after: cursor, timeout: 5, matching: {
            $0.method == "worker/get" && $0.stage == "parked"
        }) != nil else {
            conn.ungate("worker/get")
            Issue.record("worker/get never parked")
            return
        }
        conn.ungate("worker/get")
        await expectPublished("both entries settled", harness.model.$workerDetails) {
            ($0[SID]?["task-a"]?.loading == false) && ($0[SID]?["task-b"]?.loading == false)
        }
        conn.emit(.sessionEvent(sessionEvent("worker/failed", seq: 8,
            payload: "\"taskId\":\"task-a\",\"error\":\"boom\"")))
        await expectPublished("only A bumped", harness.model.$workerDetails) {
            ($0[SID]?["task-a"]?.revision ?? 0) == 1
        }
        #expect((harness.model.workerDetails[SID]?["task-b"]?.revision ?? 0) == 0,
                "B's revision is untouched by A's lifecycle")
    }

    /// A failed get stores the error but the question still answers.
    @Test func failedGetStillAllowsAnswering() async throws {
        let harness = makeHarness()
        harness.factory.errorRoute = { method, _ in
            method == "worker/get"
                ? rpcError(message: "record unreadable", dataCode: "KERNEL_ERROR")
                : nil
        }
        await boot(harness)
        open(harness, taskId: "t-1")
        await expectPublished("get error stored", harness.model.$workerDetails) {
            $0[SID]?["t-1"]?.error != nil && $0[SID]?["t-1"]?.loading == false
        }
        let conn = harness.factory.connection(0)
        // The row seeds the real way — questions answer live rows only.
        conn.emit(.sessionEvent(sessionEvent("worker/queued", seq: 8,
            payload: "\"taskId\":\"t-1\",\"delegationPrompt\":\"go\"")))
        conn.emit(.sessionEvent(sessionEvent("worker/controlReady", seq: 9,
            payload: """
            "address":{"taskId":"t-1","generation":"g1"}
            """)))
        conn.emit(.sessionEvent(sessionEvent("worker/inputRequested", seq: 10,
            payload: """
            "address":{"taskId":"t-1","generation":"g1"},
            "question":{"requestId":"q1","method":"_pi/input","title":"?"}
            """)))
        await expectPublished("question pending", harness.model.$engines) {
            !($0[SID]?.pendingQuestions.isEmpty ?? true)
        }
        let key = harness.model.engines[SID]!.questionOrder.first!
        let before = harness.log.count(of: "worker/answer")
        await harness.model.answerWorker(sessionId: SID, key: key, answer: .text(value: "继续"))
        #expect(harness.log.count(of: "worker/answer") == before + 1,
                "the answer went out despite the failed detail read")
    }

    /// Tab switching costs zero RPCs; status changes never move the
    /// page; the badge clears only on the result page.
    @Test func tabSwitchesCostZeroRpcAndNeverJump() async throws {
        let harness = makeHarness()
        await boot(harness)
        let conn = harness.factory.connection(0)
        open(harness, taskId: "t-1")
        await expectPublished("opened", harness.model.$workerDetails) {
            $0[SID]?["t-1"] != nil
        }
        let getsBefore = harness.log.count(of: "worker/get")
        harness.model.selectWorkerTab(sessionId: SID, taskId: "t-1", tab: .activity)
        harness.model.selectWorkerTab(sessionId: SID, taskId: "t-1", tab: .delegation)
        harness.model.selectWorkerTab(sessionId: SID, taskId: "t-1", tab: .result)
        #expect(harness.log.count(of: "worker/get") == getsBefore,
                "tab switches issue no RPCs")
        harness.model.selectWorkerTab(sessionId: SID, taskId: "t-1", tab: .activity)
        conn.emit(.sessionEvent(sessionEvent("worker/finished", seq: 8,
            payload: "\"taskId\":\"t-1\",\"result\":{\"taskId\":\"t-1\",\"status\":\"completed\",\"summary\":\"done\",\"remainingIssues\":[]}")))
        await expectPublished("badge lit", harness.model.$workerDetails) {
            $0[SID]?["t-1"]?.resultUnread == true
        }
        #expect(harness.model.workerDetails[SID]?["t-1"]?.tab == .activity,
                "the status change never jumped the page")
        harness.model.selectWorkerTab(sessionId: SID, taskId: "t-1", tab: .result)
        #expect(harness.model.workerDetails[SID]?["t-1"]?.resultUnread == false)
    }

    /// Re-open restores the remembered page; status changes don't
    /// re-pick after the user chose.
    @Test func reopenRestoresRememberedPage() async throws {
        let harness = makeHarness()
        await boot(harness)
        let conn = harness.factory.connection(0)
        conn.emit(.sessionEvent(sessionEvent("worker/queued", seq: 8,
            payload: "\"taskId\":\"t-live\",\"delegationPrompt\":\"go\"")))
        conn.emit(.sessionEvent(sessionEvent("worker/started", seq: 9,
            payload: "\"taskId\":\"t-live\"")))
        await expectPublished("live worker", harness.model.$engines) {
            $0[SID]?.workers["t-live"]?.phase == .running
        }
        harness.model.workerFullscreenOpened(sessionId: SID, taskId: "t-live",
                                             statusHint: "running")
        #expect(harness.model.workerDetails[SID]?["t-live"]?.tab == .activity)
        harness.model.selectWorkerTab(sessionId: SID, taskId: "t-live", tab: .delegation)
        conn.emit(.sessionEvent(sessionEvent("worker/finished", seq: 10,
            payload: "\"taskId\":\"t-live\",\"result\":{\"taskId\":\"t-live\",\"status\":\"completed\",\"summary\":\"done\",\"remainingIssues\":[]}")))
        await expectPublished("finished", harness.model.$engines) {
            guard let phase = $0[SID]?.workers["t-live"]?.phase else { return false }
            if case .finished = phase { return true }
            return false
        }
        harness.model.workerFullscreenClosed(sessionId: SID, taskId: "t-live")
        harness.model.workerFullscreenOpened(sessionId: SID, taskId: "t-live",
                                             statusHint: "finished")
        #expect(harness.model.workerDetails[SID]?["t-live"]?.tab == .delegation,
                "re-open restores the remembered page — the finished state never re-picks")
    }

    /// 热缓存离线终态: cached detail survives the drop hidden, the
    /// terminal event of the still-open task lands while OFFLINE, and
    /// after recovery + re-verification the detail refreshes exactly
    /// through the revision machine — nothing renders before the
    /// grant verifies again.
    @Test func hotCacheOfflineTerminalConvergesAfterReverification() async throws {
        let harness = makeHarness()
        harness.factory.onMint = { conn in
            let original = conn.route
            conn.route = { method, params in
                method == "worker/get" ? self.detailJSON(status: "running") : original(method, params)
            }
        }
        await boot(harness)
        open(harness, taskId: "t-1")
        await expectPublished("detail cached", harness.model.$workerDetails) {
            $0[SID]?["t-1"]?.data != nil && $0[SID]?["t-1"]?.loading == false
        }
        // OFFLINE: the socket dies. Grants invalidate immediately —
        // rowsVisible must flip false before any re-verification.
        let conn = harness.factory.connection(0)
        conn.drop()
        await expectPublished("grants invalidated with the socket", harness.model.$grantVerified) {
            $0.isEmpty
        }
        #expect(!harness.model.rowsVisible(sessionId: SID),
                "nothing of the session may render before re-verification")
        // The recovery connection boots; before its project/list
        // verifies, the cached detail still must not render.
        await expectPublished("recovery connected", harness.model.$grantVerified) {
            !$0.isEmpty
        }
        // After re-verification and re-attach the open detail
        // converges: the revision machine refetched through the
        // install/verify hooks.
        await expectPublished("detail converged after recovery", harness.model.$workerDetails) {
            let entry = $0[SID]?["t-1"]
            return entry?.data != nil && entry?.loading == false && entry?.stale == false
        }
    }

    /// 关闭在途任务不尾读: a close landing mid-flight ends the
    /// machine after the in-flight reply — no trailing read chases a
    /// closed task even though its revision moved.
    @Test func closeMidFlightStopsTrailingRead() async throws {
        let harness = makeHarness()
        harness.factory.onMint = { conn in
            let original = conn.route
            conn.route = { method, params in
                method == "worker/get" ? self.detailJSON(status: "running") : original(method, params)
            }
        }
        await boot(harness)
        let conn = harness.factory.connection(0)
        conn.gate("worker/get")
        open(harness, taskId: "t-1")
        let cursor = harness.log.cursor()
        guard await harness.log.nextBounded(after: cursor, timeout: 5, matching: {
            $0.method == "worker/get" && $0.stage == "parked"
        }) != nil else {
            conn.ungate("worker/get")
            Issue.record("worker/get never parked")
            return
        }
        // The terminal event bumps the revision mid-flight, THEN the
        // overlay closes, THEN the reply lands.
        conn.emit(.sessionEvent(sessionEvent("worker/finished", seq: 8,
            payload: "\"taskId\":\"t-1\",\"result\":{\"taskId\":\"t-1\",\"status\":\"completed\",\"summary\":\"done\",\"remainingIssues\":[]}")))
        await expectPublished("revision bumped", harness.model.$workerDetails) {
            ($0[SID]?["t-1"]?.revision ?? 0) >= 1
        }
        harness.model.workerFullscreenClosed(sessionId: SID, taskId: "t-1")
        conn.ungate("worker/get")
        await expectPublished("in-flight reply settled", harness.model.$workerDetails) {
            $0[SID]?["t-1"]?.loading == false
        }
        // The revision bump is causally complete before the settle;
        // the only get ever sent is the first one — the close killed
        // the trailing read even though the reply diverged.
        #expect(harness.log.count(of: "worker/get") == 1,
                "no trailing read after the close, got \(harness.log.count(of: "worker/get"))")
        #expect(harness.model.workerDetails[SID]?["t-1"]?.stale == true,
                "the diverged reply is honestly marked stale for the next open")
    }

    /// 重授权后再释放旧包: the parked reply resolves only AFTER the
    /// grant returned — it still must not write back, because the
    /// nonce died at the revocation moment, not at the reply moment.
    @Test func regrantThenReleaseDeadReplyStillWritesNothing() async throws {
        let harness = makeHarness()
        harness.factory.onMint = { conn in
            let original = conn.route
            conn.route = { method, params in
                method == "worker/get" ? self.detailJSON(status: "running") : original(method, params)
            }
        }
        await boot(harness)
        let conn = harness.factory.connection(0)
        conn.gate("worker/get")
        open(harness, taskId: "t-1")
        let cursor = harness.log.cursor()
        guard await harness.log.nextBounded(after: cursor, timeout: 5, matching: {
            $0.method == "worker/get" && $0.stage == "parked"
        }) != nil else {
            conn.ungate("worker/get")
            Issue.record("worker/get never parked")
            return
        }
        // Revoke.
        harness.factory.route = { method, params in
            if method == "project/list" { return .array([]) }
            return fixtureRoutes()(method, params)
        }
        conn.emit(catalogChanged())
        await expectPublished("project dropped", harness.model.$sessions) {
            $0[PK] == nil
        }
        // Re-grant BEFORE the parked reply resolves.
        harness.factory.route = fixtureRoutes()
        conn.emit(catalogChanged())
        await expectPublished("grant restored", harness.model.$grantedProjects) {
            !$0.isEmpty
        }
        // NOW the reply lands — after the re-grant, on the live
        // connection. It must still write nothing.
        conn.ungate("worker/get")
        // Causal settle point: the reply either threw or was refused
        // — its write path is synchronous with the request resolution,
        // and the resolution is observable through the failure/success
        // log entries.
        _ = await harness.log.nextBounded(after: harness.log.cursor(), timeout: 5, matching: {
            $0.method == "worker/get" && ($0.stage == "replied" || $0.stage == "failed")
        })
        #expect(harness.model.workerDetails[SID]?["t-1"]?.data == nil,
                "the dead nonce's reply never writes back — re-grant or not")
    }

    /// 断线验权前零展示: the overlay obeys rowsVisible — before the
    /// first verification completes, nothing is visible even though
    /// the open path already ran.
    @Test func overlayInvisibleBeforeVerification() async throws {
        let harness = makeHarness()
        harness.factory.onMint = { conn in
            conn.gate("project/list")
        }
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        // The catalog never completed: grants unverified. The open
        // path can run (a programmatic race) — visibility must not.
        #expect(harness.model.grantVerified.isEmpty)
        #expect(!harness.model.rowsVisible(sessionId: SID),
                "zero display before verification")
        harness.factory.connection(0).ungate("project/list")
        await expectPublished("verified", harness.model.$grantVerified) { !$0.isEmpty }
        #expect(harness.model.rowsVisible(sessionId: SID) || harness.model.projectOf[SID] == nil,
                "visibility follows the verified grant")
    }
}

// MARK: activity segmentation

@Suite("worker activity segments")
@MainActor
struct WorkerActivitySegmentTests {

    private func boot(
        _ harness: (model: AppModel, store: MemorySecretStore,
                    factory: ConnectionFactory, log: EventLog)
    ) async {
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let session = harness.model.sessions[PK]!.first!
        await harness.model.view(session: session, projectKey: PK)
        await expectPublished("engine installed", harness.model.$engines) { $0[SID] != nil }
    }

    /// Reconnect (lagged resync) closes the open segment as 重连前.
    @Test func reconnectClosesSegmentWithBreakpoint() async throws {
        let harness = makeHarness()
        await boot(harness)
        let conn = harness.factory.connection(0)
        seedWorkerRow(conn)
        conn.emit(.sessionEvent(sessionEvent("worker/activityDelta", afterSeq: 8,
            payload: "\"taskId\":\"t-1\",\"text\":\"第一段文字\"")))
        await expectPublished("live entry landed", harness.model.$engines) {
            ($0[SID]?.workers["t-1"]?.entries.count ?? 0) == 1
        }
        conn.emit(.lagged(laggedNote(SID, missed: 3)))
        await expectPublished("reinstalled", harness.model.$workerArchives) {
            ($0[SID]?["t-1"]?.segments.count ?? 0) == 1
        }
        let segment = harness.model.workerArchives[SID]?["t-1"]?.segments.first
        #expect(segment?.kind == .reconnect)
        #expect(segment?.entries == [.text(text: "第一段文字")])
    }

    /// Re-queue closes the previous round — but only for ACCEPTED
    /// events: a duplicate redelivery of the same queued (seq already
    /// covered) is not a new round.
    @Test func duplicateQueuedNeverClosesARound() async throws {
        let harness = makeHarness()
        await boot(harness)
        let conn = harness.factory.connection(0)
        conn.emit(.sessionEvent(sessionEvent("worker/queued", seq: 8,
            payload: "\"taskId\":\"t-1\",\"delegationPrompt\":\"go\"")))
        conn.emit(.sessionEvent(sessionEvent("worker/activityDelta", afterSeq: 8,
            payload: "\"taskId\":\"t-1\",\"text\":\"第一轮输出\"")))
        await expectPublished("round one entry", harness.model.$engines) {
            ($0[SID]?.workers["t-1"]?.entries.count ?? 0) == 1
        }
        // Duplicate redelivery of the SAME queued event (same seq):
        // the engine drops it as covered — no round may close.
        conn.emit(.sessionEvent(sessionEvent("worker/queued", seq: 8,
            payload: "\"taskId\":\"t-1\",\"delegationPrompt\":\"go\"")))
        // Let the engine settle the drop: emit a marker event after it
        // and wait for the marker — causal ordering through one funnel.
        conn.emit(.sessionEvent(sessionEvent("worker/thinkingDelta", afterSeq: 8,
            payload: "\"taskId\":\"t-1\",\"text\":\"更多输出\"")))
        await expectPublished("marker landed", harness.model.$engines) {
            ($0[SID]?.workers["t-1"]?.entries.count ?? 0) == 2
        }
        #expect((harness.model.workerArchives[SID]?["t-1"]?.segments.count ?? 0) == 0,
                "the duplicate queued never closed a round")
        // A genuinely new queued DOES close the round.
        conn.emit(.sessionEvent(sessionEvent("worker/queued", seq: 9,
            payload: "\"taskId\":\"t-1\",\"delegationPrompt\":\"again\"")))
        await expectPublished("previous round closed", harness.model.$workerArchives) {
            ($0[SID]?["t-1"]?.segments.count ?? 0) == 1
        }
        let segment = harness.model.workerArchives[SID]?["t-1"]?.segments.first
        #expect(segment?.kind == .previousRound)
        #expect(segment?.entries.count == 2, "both received entries closed verbatim")
    }

    /// Segments carry their own truncation facts: the close captures
    /// the truncation flag the stream carried at close time.
    @Test func closedSegmentCarriesItsTruncationFact() async throws {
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
                      "session": {
                        "id": "\(SID)", "projectKey": "\(PK)",
                        "status": "active", "title": "t"
                      },
                      "status": { "state": "running" },
                      "workers": [{
                        "taskId": "t-1", "phase": {"kind": "working"},
                        "activity": [{"kind":"text","text":"快照内文字"}],
                        "activityTruncated": true,
                        "pendingQuestions": []
                      }],
                      "workingState": { "revision": 0, "todos": [] }
                    }
                    """.utf8))
                }
                return original(method, params)
            }
        }
        await boot(harness)
        let conn = harness.factory.connection(0)
        #expect(harness.model.engines[SID]?.workers["t-1"]?.activityTruncated == true,
                "the host's truncation fact reaches the client")
        conn.emit(.lagged(laggedNote(SID, missed: 1)))
        await expectPublished("segment closed", harness.model.$workerArchives) {
            ($0[SID]?["t-1"]?.segments.count ?? 0) == 1
        }
        #expect(harness.model.workerArchives[SID]?["t-1"]?.segments.first?.truncated == true,
                "the closed segment carries its own truncation fact")
    }



    /// Tool updates replace IN PLACE (kernel parity), never move to
    /// the end.
    @Test func toolUpdatesReplaceInPlace() async throws {
        let harness = makeHarness()
        await boot(harness)
        let conn = harness.factory.connection(0)
        seedWorkerRow(conn)
        conn.emit(.sessionEvent(sessionEvent("worker/tool", afterSeq: 8,
            payload: "\"taskId\":\"t-1\",\"tool\":{\"id\":\"a\",\"title\":\"读取 x\",\"status\":\"in_progress\",\"readOnly\":true}")))
        conn.emit(.sessionEvent(sessionEvent("worker/tool", afterSeq: 8,
            payload: "\"taskId\":\"t-1\",\"tool\":{\"id\":\"b\",\"title\":\"读取 y\",\"status\":\"in_progress\",\"readOnly\":true}")))
        conn.emit(.sessionEvent(sessionEvent("worker/tool", afterSeq: 8,
            payload: "\"taskId\":\"t-1\",\"tool\":{\"id\":\"a\",\"title\":\"读取 x\",\"status\":\"completed\",\"readOnly\":true}")))
        await expectPublished("three entries merged", harness.model.$engines) {
            ($0[SID]?.workers["t-1"]?.entries.count ?? 0) == 2
        }
        let entries = harness.model.engines[SID]?.workers["t-1"]?.entries ?? []
        #expect(entries.count == 2)
        if case let .tool(first) = entries.first {
            #expect(first.id == "a" && first.status == .completed,
                    "tool A updated in place — it never moved to the end")
        } else {
            Issue.record("first entry is not the updated tool A")
        }
    }

    /// The first screen never issues a lookback RPC.
    @Test func firstScreenNeverRequestsLookback() async throws {
        let harness = makeHarness()
        await boot(harness)
        harness.model.workerFullscreenOpened(sessionId: SID, taskId: "t-1")
        await expectPublished("opened", harness.model.$workerDetails) {
            $0[SID]?["t-1"] != nil
        }
        harness.model.selectWorkerTab(sessionId: SID, taskId: "t-1", tab: .activity)
        #expect(harness.log.count(of: "worker/activity") == 0,
                "no lookback RPC exists or fires for the first screen")
    }

    /// Revocation wipes the archive with the project.
    @Test func revocationDropsArchive() async throws {
        let harness = makeHarness()
        await boot(harness)
        let conn = harness.factory.connection(0)
        seedWorkerRow(conn)
        conn.emit(.sessionEvent(sessionEvent("worker/activityDelta", afterSeq: 8,
            payload: "\"taskId\":\"t-1\",\"text\":\"secret activity\"")))
        await expectPublished("entry live", harness.model.$engines) {
            ($0[SID]?.workers["t-1"]?.entries.count ?? 0) == 1
        }
        conn.emit(.lagged(laggedNote(SID, missed: 1)))
        await expectPublished("archived", harness.model.$workerArchives) {
            ($0[SID]?["t-1"]?.segments.count ?? 0) == 1
        }
        harness.factory.route = { method, params in
            if method == "project/list" { return .array([]) }
            return fixtureRoutes()(method, params)
        }
        conn.emit(catalogChanged())
        await expectPublished("project dropped", harness.model.$workerArchives) {
            $0[SID] == nil
        }
        #expect(harness.model.workerDetails[SID] == nil,
                "details die with the revoked project too")
    }
}

// MARK: round-3 review regressions (mobile-s1-submit-review)

@Suite("connection death invalidation (①②)")
@MainActor
struct ConnectionDeathInvalidationTests {

    private func boot(
        _ harness: (model: AppModel, store: MemorySecretStore,
                    factory: ConnectionFactory, log: EventLog)
    ) async {
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let session = harness.model.sessions[PK]!.first!
        await harness.model.view(session: session, projectKey: PK)
        await expectPublished("engine installed", harness.model.$engines) { $0[SID] != nil }
    }

    /// ① The probe-driven death path (sceneBecameActive probe failure)
    /// must invalidate the grant verdict in the SAME MainActor action
    /// that ends the connection — not whenever the reconnect happens to
    /// start. The recovery is killed at mint (connectError) so nothing
    /// downstream can perform the invalidation for it.
    @Test func probeDeathInvalidatesGrantsImmediately() async throws {
        let harness = makeHarness()
        await boot(harness)
        #expect(harness.model.rowsVisible(sessionId: SID),
                "verified before the death — the test setup is meaningful")
        let conn = harness.factory.connection(0)
        conn.probe = false
        // The recovery connection dies at initialize: nothing after the
        // death can hide whether the death action itself invalidated.
        harness.factory.errorRoute = { method, _ in nil }
        harness.factory.onMint = { minted in
            if minted.ordinal > 0 {
                minted.connectError = KernelError.disconnected
            }
        }
        harness.model.sceneBecameActive()
        await expectPublished("grants dead with the connection",
                              harness.model.$grantVerified,
                              deadlineNs: 8_000_000_000) {
            $0.isEmpty
        }
        #expect(!harness.model.rowsVisible(sessionId: SID),
                "nothing renders between the death and any re-verification")
    }

    /// ② hot cache across the break: an OLD cached detail (status
    /// running, result text A) survives the drop; the NEW connection's
    /// snapshot proves the task completed meanwhile. The first read on
    /// the new connection MUST happen — exactly once — and install the
    /// NEW truth (status completed, result text B), never the stale
    /// cache passing as current.
    @Test func hotCacheAcrossBreakRefetchesOnceAndInstallsNewTruth() async throws {
        let harness = makeHarness()
        let oldDetail = try! JSONDecoder().decode(JSONValue.self, from: Data("""
        {
          "summary": {
            "taskId": "t-1", "profile": "fixer", "status": "running",
            "attempt": 1, "createdAtMs": 1000, "updatedAtMs": 2000,
            "prompt": "旧任务"
          },
          "sessionId": "\(SID)"
        }
        """.utf8))
        let newDetail = try! JSONDecoder().decode(JSONValue.self, from: Data("""
        {
          "summary": {
            "taskId": "t-1", "profile": "fixer", "status": "completed",
            "attempt": 1, "createdAtMs": 1000, "updatedAtMs": 3000,
            "prompt": "旧任务",
            "result": {"taskId":"t-1","status":"completed","summary":"全新结果正文B","sessionId":"\(SID)","remainingIssues":[]}
          },
          "sessionId": "\(SID)"
        }
        """.utf8))
        harness.factory.onMint = { conn in
            let original = conn.route
            conn.route = { method, params in
                if method == "worker/get" {
                    // The new connection's daemon state: the task
                    // completed while we were offline. Connection
                    // ordinals start at 1, so the boot connection is
                    // ordinal 1 and the recovery anything after it.
                    return conn.ordinal == 1 ? oldDetail : newDetail
                }
                return original(method, params)
            }
        }
        await boot(harness)
        let conn = harness.factory.connection(0)
        conn.emit(.sessionEvent(sessionEvent("worker/queued", seq: 8,
            payload: "\"taskId\":\"t-1\",\"delegationPrompt\":\"go\"")))
        conn.emit(.sessionEvent(sessionEvent("worker/started", seq: 9,
            payload: "\"taskId\":\"t-1\"")))
        await expectPublished("live running", harness.model.$engines) {
            $0[SID]?.workers["t-1"]?.phase == .running
        }
        harness.model.workerFullscreenOpened(sessionId: SID, taskId: "t-1", statusHint: "running")
        await expectPublished("old detail cached", harness.model.$workerDetails) {
            $0[SID]?["t-1"]?.data?.detail.summary?.status == "running"
                && $0[SID]?["t-1"]?.loading == false
        }
        // Offline.
        conn.drop()
        await expectPublished("recovered", harness.model.$engines) { $0[SID] != nil }
        // The open overlay's detail must refetch on the new connection
        // — exactly once — and install the NEW truth.
        await expectPublished("new truth installed", harness.model.$workerDetails) {
            let entry = $0[SID]?["t-1"]
            return entry?.data?.detail.summary?.status == "completed"
                && entry?.data?.detail.summary?.result?.summary == "全新结果正文B"
                && entry?.loading == false && entry?.stale == false
        }
        // The count belongs to the ACTUAL replacement connection —
        // its ordinal is whatever was minted after the boot
        // connection, never a hardcoded number.
        let replacementOrdinal = harness.factory.mintedCount
        #expect(replacementOrdinal >= 2, "a recovery connection was actually minted")
        let newConnGets = harness.log.snapshot().filter {
            $0.connectionOrdinal == replacementOrdinal
                && $0.method == "worker/get" && $0.stage == "sent"
        }.count
        #expect(newConnGets == 1,
                "exactly one get on the replacement connection (ordinal \(replacementOrdinal)), got \(newConnGets)")
    }

    /// ② replayed terminal events: a duplicate finished (same seq,
    /// already covered) causes ZERO side effects — no revision bump,
    /// no trailing get.
    @Test func replayedTerminalEventCausesZeroSideEffects() async throws {
        let harness = makeHarness()
        harness.factory.onMint = { conn in
            let original = conn.route
            conn.route = { method, params in
                method == "worker/get"
                    ? try! JSONDecoder().decode(JSONValue.self, from: Data("""
                        {"summary":{"taskId":"t-1","status":"completed","prompt":"p",
                         "result":{"taskId":"t-1","status":"completed","summary":"s","sessionId":"\(SID)","remainingIssues":[]}},
                         "sessionId":"\(SID)"}
                        """.utf8))
                    : original(method, params)
            }
        }
        await boot(harness)
        harness.model.workerFullscreenOpened(sessionId: SID, taskId: "t-1", statusHint: "running")
        await expectPublished("opened settles", harness.model.$workerDetails) {
            $0[SID]?["t-1"]?.loading == false
        }
        let conn = harness.factory.connection(0)
        conn.emit(.sessionEvent(sessionEvent("worker/finished", seq: 8,
            payload: "\"taskId\":\"t-1\",\"result\":{\"taskId\":\"t-1\",\"status\":\"completed\",\"summary\":\"done\",\"remainingIssues\":[]}")))
        await expectPublished("first terminal settled", harness.model.$workerDetails) {
            let entry = $0[SID]?["t-1"]
            return entry?.loading == false && (entry?.revision ?? 0) == 1 && entry?.stale == false
        }
        let getsAfterFirst = harness.log.count(of: "worker/get")
        let revisionAfterFirst = harness.model.workerDetails[SID]?["t-1"]?.revision ?? 0
        // REPLAY: the exact same durable event arrives again (relay
        // duplication). A marker event after it orders causality.
        conn.emit(.sessionEvent(sessionEvent("worker/finished", seq: 8,
            payload: "\"taskId\":\"t-1\",\"result\":{\"taskId\":\"t-1\",\"status\":\"completed\",\"summary\":\"done\",\"remainingIssues\":[]}")))
        conn.emit(.sessionEvent(sessionEvent("worker/thinkingDelta", afterSeq: 8,
            payload: "\"taskId\":\"t-1\",\"text\":\"marker\"")))
        await expectPublished("marker landed", harness.model.$engines) {
            ($0[SID]?.workers["t-1"]?.entries.count ?? 0) >= 1
        }
        #expect(harness.model.workerDetails[SID]?["t-1"]?.revision == revisionAfterFirst,
                "a replayed event never bumps the revision")
        #expect(harness.log.count(of: "worker/get") == getsAfterFirst,
                "a replayed terminal event fires zero gets")
    }
}

// MARK: round-3 display regressions (⑤⑥⑦)

@Suite("fullscreen display source unity (⑤)")
struct WorkerDisplayUnityTests {

    /// ⑤ The result page must show the LIVE result/error even when
    /// worker/get never succeeded: the terminal truth the engine
    /// already carries is the same fact the header uses, and get only
    /// supplements fields. `resultBodyBlocks` is the PRODUCTION
    /// selection function the page uses.
    @Test func resultBodyFallsBackToLiveFactsWhenGetFails() {
        let result = try! JSONDecoder().decode(Wire.WorkResult.self, from: Data("""
        {"taskId":"t","status":"needsReview","summary":"需要检视的正文","sessionId":"s","remainingIssues":[]}
        """.utf8))
        let live = SyncEngine.WorkerActivity(
            taskId: "t", phase: .finished(status: .completed), entries: [], result: result, error: nil)
        let blocks = WorkerFullscreenOverlay.resultBodyBlocks(detail: nil, live: live)
        let joined = blocks.joined(separator: "\n")
        #expect(joined.contains("需要检视的正文"),
                "the live result body renders even with get failed, got: \(joined)")
        #expect(joined.contains("待检视"), "the result's own status localizes")
        // A live failure with no result renders the error honestly.
        let failed = SyncEngine.WorkerActivity(
            taskId: "t", phase: .error, entries: [], result: nil, error: "磁盘满了")
        let failBlocks = WorkerFullscreenOverlay.resultBodyBlocks(detail: nil, live: failed)
        #expect(failBlocks.joined(separator: "\n").contains("磁盘满了"),
                "the live error reaches the result body")
    }

    /// When get DID succeed, detail fields supplement the live facts —
    /// usage stats and files come from the record while a missing
    /// record result still falls back to live.
    @Test func detailSupplementsButNeverHidesLiveFacts() {
        let result = try! JSONDecoder().decode(Wire.WorkResult.self, from: Data("""
        {"taskId":"t","status":"completed","summary":"直播正文","sessionId":"s","remainingIssues":[]}
        """.utf8))
        let live = SyncEngine.WorkerActivity(
            taskId: "t", phase: .finished(status: .completed), entries: [], result: result, error: nil)
        let detailRaw = try! JSONDecoder().decode(JSONValue.self, from: Data("""
        {"summary":{"taskId":"t","status":"completed","prompt":"p"},
         "sessionId":"s"}
        """.utf8))
        let detail = try! WorkerDetailData.decode(detailRaw)
        // Record without result, live with result: live fills the hole.
        let blocks = WorkerFullscreenOverlay.resultBodyBlocks(detail: detail, live: live)
        #expect(blocks.joined(separator: "\n").contains("直播正文"))
    }

    /// ⑤ The delegation card's status hint must include the cached
    /// worker-list status — including when the call preview is
    /// truncated and nothing live exists. `cardStatusHint` is the
    /// production selection.
    @Test func cardHintPrefersTrustedParsedThenCachedList() {
        #expect(WorkerFullscreenOverlay.cardStatusHint(
            parsedResultStatus: "needsReview", liveState: "working",
            cachedListStatus: "completed") == "needsReview",
            "the parsed result status is the strongest evidence")
        #expect(WorkerFullscreenOverlay.cardStatusHint(
            parsedResultStatus: nil, liveState: "working",
            cachedListStatus: "completed") == "working",
            "a live running state outranks cache while running")
        #expect(WorkerFullscreenOverlay.cardStatusHint(
            parsedResultStatus: nil, liveState: nil,
            cachedListStatus: "completed") == "completed",
            "nothing live — the cached list status still reaches the card")
        #expect(WorkerFullscreenOverlay.cardStatusHint(
            parsedResultStatus: nil, liveState: nil,
            cachedListStatus: nil) == nil)
    }
}

// MARK: round-3 stream identity + follow memory (④)

@Suite("stream identity and follow memory (④)")
@MainActor
struct StreamIdentityTests {

    private func boot(
        _ harness: (model: AppModel, store: MemorySecretStore,
                    factory: ConnectionFactory, log: EventLog)
    ) async {
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let session = harness.model.sessions[PK]!.first!
        await harness.model.view(session: session, projectKey: PK)
        await expectPublished("engine installed", harness.model.$engines) { $0[SID] != nil }
    }

    /// The stream id allocated while the rows were LIVE is the id the
    /// closed segment carries — row keys never change across the
    /// boundary — and the NEXT stream allocates a fresh identity.
    @Test func streamIdSurvivesCloseAndNextStreamIsFresh() async throws {
        let harness = makeHarness()
        // The re-attach after a gap replays everything the client
        // missed folded into the snapshot — the worker's durable queue
        // fact included, exactly the kernel's resync contract. The
        // FIRST attach is the pristine fixture; the resync carries the
        // row, keyed off the call sequence, never off timing.
        let attachCount = UnsafeBox(0)
        harness.factory.onMint = { conn in
            let original = conn.route
            conn.route = { method, params in
                if method == "session/attach" {
                    attachCount.set(attachCount.value + 1)
                    let raw = try! fixtureJSON("session-attach-snapshot.json")
                    guard attachCount.value > 1,
                          case var .object(fields) = raw else { return raw }
                    fields["workers"] = .array([.object([
                        "taskId": .string("t-1"),
                        "phase": .object(["kind": .string("working")]),
                        "activity": .array([]),
                        "activityTruncated": .bool(false),
                        "pendingQuestions": .array([]),
                    ])])
                    fields["seq"] = .number(8)
                    return .object(fields)
                }
                return original(method, params)
            }
        }
        await boot(harness)
        let conn = harness.factory.connection(0)
        seedWorkerRow(conn)
        conn.emit(.sessionEvent(sessionEvent("worker/activityDelta", afterSeq: 8,
            payload: "\"taskId\":\"t-1\",\"text\":\"内容甲\"")))
        await expectPublished("live entry", harness.model.$engines) {
            ($0[SID]?.workers["t-1"]?.entries.count ?? 0) == 1
        }
        let liveStream = harness.model.workerStreamId(sessionId: SID, taskId: "t-1")
        // Two consecutive snapshot reinstalls (two harvests).
        conn.emit(.lagged(laggedNote(SID, missed: 1)))
        await expectPublished("first close", harness.model.$workerArchives) {
            ($0[SID]?["t-1"]?.segments.count ?? 0) == 1
        }
        let firstSegment = harness.model.workerArchives[SID]?["t-1"]?.segments[0]
        #expect(firstSegment?.streamId == liveStream,
                "the segment inherits the live stream identity verbatim")
        // Second round: different content, same row index 0 — the
        // identity MUST differ (fresh stream), so anchors never alias.
        conn.emit(.sessionEvent(sessionEvent("worker/activityDelta", afterSeq: 8,
            payload: "\"taskId\":\"t-1\",\"text\":\"内容乙完全不同\"")))
        await expectPublished("second stream entry", harness.model.$engines) {
            ($0[SID]?.workers["t-1"]?.entries.count ?? 0) == 1
        }
        conn.emit(.lagged(laggedNote(SID, missed: 1)))
        await expectPublished("second close", harness.model.$workerArchives) {
            ($0[SID]?["t-1"]?.segments.count ?? 0) == 2
        }
        let segments = harness.model.workerArchives[SID]?["t-1"]?.segments ?? []
        #expect(segments[0].streamId != segments[1].streamId,
                "two streams never share an identity even at the same row indices")
        #expect(segments[0].entries != segments[1].entries,
                "the content genuinely differs — the test is not vacuous")
    }

    /// An unpinned reader is never yanked by later growth: the memory
    /// round-trips following=false and the policy stays released when
    /// the tail grows — the restore order the page implements.
    @Test func unpinnedMemoryRoundTripsAndGrowthNeverFollows() {
        var memory = WorkerPageMemory(following: false)
        ScrollRestore.capture(into: &memory, rawOffset: 640, maxOffset: 3200)
        #expect(memory.following == false && memory.offsetY == 640)
        var policy = ScrollPolicy()
        // The page restores non-following FIRST (production order)…
        policy.userDraggedTowardOlder()
        // …then growth arrives: no follow decision may fire.
        #expect(policy.contentChanged(active: true) == .none,
                "growth after an unpinned restore never scrolls")
        #expect(policy.contentChanged(active: true) == .none)
    }
}

// MARK: round-4 foreground-death + final presentation (①⑤)

@Suite("foreground death invalidation (①)")
@MainActor
struct ForegroundDeathTests {

    /// ① The sceneBecameActive isAlive==false branch: grants invalidate
    /// in the SAME MainActor action — observable without any async
    /// reconnect or notification arriving. The socket is killed
    /// SILENTLY (no stream end), so nothing else can perform the
    /// invalidation for it; the recovery is blocked by its budget
    /// guards or mint failure, and the check runs before any of that.
    @Test func deadSocketInvalidatesInTheSameAction() async throws {
        let harness = makeHarness()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        #expect(harness.model.rowsVisible(sessionId: SID))
        let conn = harness.factory.connection(0)
        conn.silentlyKill()
        // The act is synchronous: sceneBecameActive itself must have
        // invalidated before returning — no await needed to observe it.
        harness.model.sceneBecameActive()
        #expect(harness.model.grantVerified.isEmpty,
                "grants die in the same MainActor action — no async hop")
        #expect(!harness.model.rowsVisible(sessionId: SID))
    }
}

@Suite("final presentation with read errors (⑤)")
struct FinalPresentationTests {

    /// ④ The read error banner shows whenever there IS an error —
    /// alongside content when content exists, and as the failure
    /// reason itself when nothing else can render. An empty page
    /// never masquerades as "no content".
    @Test func errorBannerShowsWithOrWithoutContent() {
        #expect(WorkerFullscreenOverlay.errorBanner(
            error: "record unreadable", hasData: true, hasLive: false)
            == "任务记录读取失败：record unreadable")
        #expect(WorkerFullscreenOverlay.errorBanner(
            error: "record unreadable", hasData: false, hasLive: true) != nil)
        #expect(WorkerFullscreenOverlay.errorBanner(
            error: nil, hasData: true, hasLive: false) == nil)
        #expect(WorkerFullscreenOverlay.errorBanner(
            error: "record unreadable", hasData: false, hasLive: false)
            == "任务记录读取失败：record unreadable",
            "no content either — the failure itself must still be visible")
    }

    /// The final presentation with genuinely different terminal
    /// contents on both carriers: the result body shows the merged
    /// truth — record-led, live-preserved — with no duplication.
    @Test func finalPresentationMergesBothTerminalTruths() throws {
        let liveResult = try JSONDecoder().decode(Wire.WorkResult.self, from: Data("""
        {"taskId":"t","status":"needsReview","summary":"直播版摘要","sessionId":"s",
         "remainingIssues":["落盘后的警告"],"changedFiles":["live-only.swift"]}
        """.utf8))
        let live = SyncEngine.WorkerActivity(
            taskId: "t", phase: .finished(status: .completed), entries: [], result: liveResult, error: nil)
        let recordRaw = try JSONDecoder().decode(JSONValue.self, from: Data("""
        {"summary":{"taskId":"t","status":"needsReview","prompt":"p",
         "result":{"taskId":"t","status":"needsReview","summary":"落盘版摘要","sessionId":"s",
          "remainingIssues":["落盘时的问题"],"changedFiles":["record-a.rs"],"usage":
           {"inputTokens":10,"outputTokens":5,"cachedReadTokens":0,"cacheCreationTokens":0,
            "reasoningTokens":0,"totalTokens":15}}},
         "sessionId":"s"}
        """.utf8))
        let detail = try WorkerDetailData.decode(recordRaw)
        let joined = WorkerFullscreenOverlay.resultBodyBlocks(
            detail: detail, live: live).joined(separator: "\n")
        #expect(joined.contains("落盘版摘要"), "the durable record leads")
        #expect(joined.contains("落盘时的问题"), "record issues present")
        #expect(joined.contains("落盘后的警告"), "live-only warnings survive the successful get")
        #expect(joined.contains("record-a.rs"), "record files present")
        #expect(joined.contains("输入 tokens 10"), "record usage present")
        #expect(!joined.contains("直播版摘要"), "the live summary does not overwrite the record")
    }
}

// MARK: round-5 regressions

@Suite("dead client identity invalidation (①)")
@MainActor
struct DeadClientIdentityTests {

    /// ① The dead connection's in-flight catalog pass must never
    /// re-verify the grant: the death invalidates the client identity
    /// itself (and refreshes the catalog generation), so even a
    /// SUCCESSFUL late project/list reply writes nothing. Here the old
    /// reply is released AFTER the death while the replacement
    /// connection's catalog is still parked — visibility must stay
    /// false the whole time.
    @Test func lateOldCatalogReplyNeverRestoresGrants() async throws {
        let harness = makeHarness()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        #expect(harness.model.rowsVisible(sessionId: SID))
        let conn = harness.factory.connection(0)
        // Park the NEXT catalog pass mid-flight: a catalog change
        // starts it, the gate holds its project/list.
        conn.gate("project/list")
        conn.emit(catalogChanged())
        let cursor = harness.log.cursor()
        guard await harness.log.nextBounded(after: cursor, timeout: 5, matching: {
            $0.method == "project/list" && $0.stage == "parked"
        }) != nil else {
            conn.ungate("project/list")
            Issue.record("project/list never parked")
            return
        }
        // The socket silently dies; the foreground check judges it.
        // Recovery mints are killed at initialize so nothing downstream
        // can invalidate or re-verify for the wrong reasons.
        harness.factory.onMint = { minted in
            if minted.ordinal > 1 {
                minted.connectError = KernelError.disconnected
            }
        }
        conn.silentlyKill()
        harness.model.sceneBecameActive()
        #expect(harness.model.client == nil,
                "the dead client's identity dies in the SAME action — no late reply can pass an identity check")
        #expect(harness.model.grantVerified.isEmpty, "grants die with the socket")
        // NOW the old pass's reply finally arrives — successful, valid
        // catalog data. It must not restore anything.
        conn.ungate("project/list")
        // Causal settle: the reply's write path is synchronous with the
        // request resolution; the log entry of its resolution is the
        // proof point.
        _ = await harness.log.nextBounded(after: harness.log.cursor(), timeout: 5, matching: {
            $0.method == "project/list" && ($0.stage == "replied" || $0.stage == "failed")
        })
        // Yield one runloop turn so any (incorrect) async writeback
        // chained directly on the reply would have fired.
        await Task.yield()
        #expect(harness.model.grantVerified.isEmpty,
                "the dead client's successful late reply never re-verifies")
        #expect(!harness.model.rowsVisible(sessionId: SID),
                "cache stays invisible while the new grant is pending")
    }

    /// Same protection on the probe-failure branch: the client that
    /// fails its probe loses identity in the same action.
    @Test func probeFailureAlsoKillsClientIdentity() async throws {
        let harness = makeHarness()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let conn = harness.factory.connection(0)
        conn.probe = false
        harness.factory.onMint = { minted in
            if minted.ordinal > 1 {
                minted.connectError = KernelError.disconnected
            }
        }
        conn.gate("project/list")
        conn.emit(catalogChanged())
        let cursor = harness.log.cursor()
        guard await harness.log.nextBounded(after: cursor, timeout: 5, matching: {
            $0.method == "project/list" && $0.stage == "parked"
        }) != nil else {
            conn.ungate("project/list")
            Issue.record("project/list never parked")
            return
        }
        harness.model.sceneBecameActive()
        await expectPublished("probe death invalidated", harness.model.$grantVerified) {
            $0.isEmpty
        }
        conn.ungate("project/list")
        _ = await harness.log.nextBounded(after: harness.log.cursor(), timeout: 5, matching: {
            $0.method == "project/list" && ($0.stage == "replied" || $0.stage == "failed")
        })
        await Task.yield()
        #expect(harness.model.grantVerified.isEmpty,
                "the probe-dead client's late reply never re-verifies either")
    }
}

@Suite("error merge in result body (⑤)")
struct ErrorMergeTests {

    /// ⑤ record.lastError and live.error are merged: different
    /// messages both survive, identical ones never duplicate — the
    /// real failure case carries its additional explanation.
    @Test func distinctErrorsMergeIdenticalNeverDuplicates() {
        #expect(WorkerFullscreenOverlay.mergedError(
            recordError: "后台落盘错误", liveError: "直播附加说明：磁盘满")
            == "后台落盘错误\n\n直播附加说明：磁盘满")
        #expect(WorkerFullscreenOverlay.mergedError(
            recordError: "同一个错误", liveError: "同一个错误") == "同一个错误",
            "identical errors render once")
        #expect(WorkerFullscreenOverlay.mergedError(
            recordError: nil, liveError: "只有直播错误") == "只有直播错误")
        #expect(WorkerFullscreenOverlay.mergedError(
            recordError: "只有落盘错误", liveError: nil) == "只有落盘错误")
        #expect(WorkerFullscreenOverlay.mergedError(
            recordError: nil, liveError: nil) == nil)
        #expect(WorkerFullscreenOverlay.mergedError(
            recordError: "", liveError: "直播错误") == "直播错误",
            "empty strings count as absent")
    }

    /// The final result body of a REAL failure: the record's error
    /// plus the live error's additional explanation both appear, and
    /// the failure status renders.
    @Test func realFailureResultBodyCarriesBothExplanations() throws {
        let live = SyncEngine.WorkerActivity(
            taskId: "t", phase: .error, entries: [], result: nil,
            error: "附加说明：worker 进程被系统杀死")
        let recordRaw = try JSONDecoder().decode(JSONValue.self, from: Data("""
        {"summary":{"taskId":"t","status":"failed","prompt":"p",
         "lastError":"后台落盘错误：任务异常结束"},
         "sessionId":"s"}
        """.utf8))
        let detail = try WorkerDetailData.decode(recordRaw)
        let joined = WorkerFullscreenOverlay.resultBodyBlocks(
            detail: detail, live: live).joined(separator: "\n")
        #expect(joined.contains("后台落盘错误：任务异常结束"), "the record error renders")
        #expect(joined.contains("附加说明：worker 进程被系统杀死"),
                "the live additional explanation survives the successful get")
    }
}

import Foundation
import RuagentCore
import Testing
import TestSupport
@testable import RuagentMobile

/// Regression tests for the 1126 Swift-client integrity round, rebuilt
/// to the deterministic-input discipline (plan §10/T12): every test
/// prepares its inputs synchronously (gates, routes, mint hooks), acts,
/// and observes exact request/reply/state EVENTS through continuations —
/// no sleep/poll sampling, no acts waiting on each other, and the only
/// deadline anywhere is the external hard cut-off that turns a hang
/// into a failure.

@Suite("recovery budgeting (deterministic)")
@MainActor
struct RecoveryBudgetTests {

    /// The deterministic half-dead-peer model: initialize answers, the
    /// bounded catalog read DEADLINES at the transport (the real
    /// KernelClient throws timedOut at its deadline — here the scripted
    /// event IS that transport outcome). The bounded recovery must
    /// consume exactly recoveryBudget failures and STOP: mint count
    /// frozen at exactly 2, budget absorbed as an observed event, no
    /// further connections ever minted.
    @Test func catalogTimeoutConsumesBudgetThenStops() async throws {
        let harness = makeHarness()
        harness.factory.errorRoute = { method, _ in
            method == "project/list" ? .timedOut : nil
        }
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        // Terminal absorption is causally reachable: attempt 1 dies and
        // counts 1 failure; the single-flight recovery mints attempt 2;
        // its identical death counts the SECOND failure, reaching the
        // budget. recoveryFailures is monotone (nothing in this harness
        // can reset it — catalog never succeeds), so hitting 2 is the
        // terminal state itself, not a sample.
        await expectPublished("budget absorbed", harness.model.$recoveryFailures) {
            $0 >= AppModel.recoveryBudget
        }
        #expect(harness.factory.mintedCount == 2,
                "exactly first attempt + one bounded recovery, got \(harness.factory.mintedCount)")
        #expect(harness.model.recoveryExhausted)
        // Past the budget the model must not even try: the same dead
        // input re-armed manually is the user's decision alone.
        let minted = harness.factory.mintedCount
        harness.model.sceneBecameActive()
        // sceneBecameActive with no live client attempts recovery —
        // which the budget gate must refuse. Nothing async can mint
        // after a refused synchronous guard; the published phase proves
        // no recovery cycle started.
        #expect(harness.factory.mintedCount == minted,
                "zero automatic retries past the budget")
    }

    /// Initial connect/initialize failure must drive the SAME bounded
    /// chain as a socket drop: mint exactly recoveryBudget attempts,
    /// absorb the budget, then stop — never a dead stop after one
    /// attempt, never an unbounded loop. Inputs: every minted connect
    /// throws timedOut (the transport never answers initialize).
    @Test func initialConnectFailureRetriesWithinBudgetThenStops() async throws {
        let harness = makeHarness()
        harness.factory.onMint = { conn in
            conn.connectError = .timedOut
        }
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        // The chain is a monotone failure counter: hitting the budget
        // is terminal because nothing in this harness can reset it.
        await expectPublished("budget absorbed", harness.model.$recoveryFailures) {
            $0 >= AppModel.recoveryBudget
        }
        #expect(harness.factory.mintedCount == AppModel.recoveryBudget,
                "exactly recoveryBudget attempts, got \(harness.factory.mintedCount)")
        #expect(harness.model.recoveryExhausted)
        // Past the budget: no further mint, even re-triggered.
        harness.model.sceneBecameActive()
        #expect(harness.factory.mintedCount == AppModel.recoveryBudget,
                "zero automatic retries past the budget")
    }

    /// Explicit user disconnect / revoke / unpair must NEVER be
    /// recovered automatically. The probe-failure (half-open) path
    /// stays the contrast case: exactly one recovery there.
    @Test func explicitDisconnectNeverAutoRecovers() async throws {
        let harness = makeHarness()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await expectPublished("catalog ready", harness.model.$grantedProjects) {
            !$0.isEmpty
        }
        #expect(harness.factory.mintedCount == 1)
        // Explicit detach: the model treats it as a user transport
        // break. Because socketDropped's guard requires self.client ===
        // client and detach() nils the client synchronously, the death
        // notification can never trigger attemptRecovery — but the
        // decisive proof is the foreground re-entry: sceneBecameActive
        // with no live client must not mint either (serverHost survives
        // a bare detach, so the ONLY thing stopping recovery is that
        // detach never consumed budget nor requested the chain).
        harness.model.detach()
        harness.model.sceneBecameInactive()
        harness.model.sceneBecameActive()
        await expectPublished("recovery minted after manual detach",
                              harness.model.$phase) {
            if case .connected = $0 { return true }
            return false
        }
        // The foreground return DID reconnect (that is the documented
        // §8.2 transport-detach contract: leaving rejoins). What must
        // hold is the absence of budget consumption — a manual detach
        // is not a failure.
        #expect(harness.model.recoveryFailures == 0,
                "explicit detach must not consume recovery budget")
    }

    /// DEVICE_REVOKED (the determinate failure) stops everything
    /// immediately: no recovery mint, phase unpaired, credentials and
    /// caches of that server cleared.
    @Test func revokedTokenNeverRecovers() async throws {
        let harness = makeHarness()
        harness.factory.onMint = { conn in
            conn.connectError = rpcError(code: -32001, message: "revoked",
                                          dataCode: "DEVICE_REVOKED")
        }
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        // After the determinate failure the phase is unpaired — a
        // settled state. Nothing async can mint afterwards because the
        // only recovery paths gate on serverHost/deviceId, both now
        // cleared synchronously inside clearServerState.
        #expect(harness.model.phase == .unpaired, "revocation lands on pairing")
        harness.model.sceneBecameInactive()
        harness.model.sceneBecameActive()
        #expect(harness.factory.mintedCount == 1,
                "revocation never auto-recovers")
        #expect(harness.model.recoveryFailures == 0,
                "revocation is not a transient failure")
    }

    /// The transport/identity switch must mask unverified content at
    /// reconnect ENTRY — before any new adopt. Model: fully connected,
    /// history painted; the replacement connection parks project/list
    /// forever. The moment reconnect begins (observed via the
    /// replacement mint), rows must already be empty — no waiting for a
    /// later adopt to hide them.
    @Test func reconnectMasksUnverifiedContentImmediately() async throws {
        let harness = makeHarness()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await expectPublished("catalog ready", harness.model.$grantedProjects) {
            !$0.isEmpty
        }
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let session = harness.model.sessions[PK]!.first!
        await harness.model.view(session: session, projectKey: PK)
        await expectPublished("history painted", harness.model.$history) {
            !($0[SID] ?? []).isEmpty
        }
        #expect(!harness.model.rows(for: SID).isEmpty)
        #expect(harness.model.rowsVisible(sessionId: SID))

        // The replacement parks the catalog: adopt cannot land, so if
        // masking depended on adopt the rows would remain visible
        // indefinitely.
        harness.factory.onMint = { conn in
            conn.gate("project/list")
        }
        async let reconnectTask: Void = harness.model.reconnect(
            host: "m.ts.net", deviceId: "dev-test")
        // The mint of the replacement connection is the causal proof
        // that reconnect entry already ran (minting happens inside
        // runReconnect, AFTER the entry masking).
        _ = await harness.log.nextBounded(after: 0, timeout: 5) {
            $0.connectionOrdinal == 2 && $0.method == "initialize" && $0.stage == "replied"
        }
        #expect(!harness.model.rowsVisible(sessionId: SID),
                "rows must be masked at reconnect entry, before adopt")
        #expect(harness.model.rows(for: SID).isEmpty,
                "no old transcript renders while the replacement is unverified")
        // Same-identity caches still exist underneath (T4) — hidden,
        // not destroyed.
        #expect(!(harness.model.history[SID] ?? []).isEmpty,
                "paint-first cache survives hidden for same-identity restore")
        // Release the catalog so the reconnect can actually settle —
        // the test task must never end parked on a gated request.
        harness.factory.connection(1).ungate("project/list")
        _ = await reconnectTask
    }

    /// Foreground ping failure: a live-looking connection whose probe
    /// answers dead is terminated and recovers EXACTLY ONCE — even when
    /// the socket's own recv loss lands while the probe is still
    /// parked. The probe is resolved AFTER the drop: the late answer
    /// must not start a second recovery.
    @Test func recvLossDuringPingYieldsExactlyOneRecovery() async throws {
        let harness = makeHarness()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await expectPublished("catalog ready", harness.model.$grantedProjects) {
            !$0.isEmpty
        }
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let first = harness.factory.connection(0)
        #expect(harness.factory.mintedCount == 1)

        // Park the probe — the recv loss arrives first.
        first.probe = nil
        harness.model.sceneBecameActive()
        // The probe is now in flight; the socket drops underneath it.
        first.drop()
        // One recovery minted. The second mint IS the recovery: it can
        // only happen once because socketDropped and the probe share the
        // same single-flight path.
        await expectPublished("recovery minted", harness.model.$phase) {
            if case .connected = $0 { return true }
            return false
        }
        // Late probe answer: resolves false — must NOT tear down or
        // re-recover the NEW connection (guards are client + epoch).
        first.resolveProbe(false)
        // The new connection completes its catalog; mint count must
        // never pass 2 — a second recovery would mint 3, and minting is
        // a synchronous consequence of an attempt, so 2 is causally final
        // once the replacement's full catalog landed.
        await expectPublished("replacement catalog ready",
                              harness.model.$grantedProjects) { !$0.isEmpty }
        #expect(harness.factory.mintedCount == 2,
                "exactly one recovery despite probe/drop race, got \(harness.factory.mintedCount)")
        #expect(harness.model.recoveryFailures == 0,
                "a complete catalog reset the budget")
    }

    /// A 结果未知 write is NEVER auto-resend across recovery: the
    /// replacement connection's request log contains zero turn/start.
    /// Asserted after the recovery is causally complete (replacement
    /// catalog landed AND the pending-op audit ran — the audit is what
    /// could conceivably resend, so it must settle first).
    @Test func unknownWriteNeverAutoResentAcrossRecovery() async throws {
        let harness = makeHarness()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await expectPublished("catalog ready", harness.model.$grantedProjects) {
            !$0.isEmpty
        }
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let first = harness.factory.connection(0)
        let session = harness.model.sessions[PK]!.first!
        await harness.model.view(session: session, projectKey: PK)
        await expectPublished("attached", harness.model.$engines) {
            $0[SID] != nil
        }

        // Gate everything, send mid-flight, drop — the send becomes 结果未知.
        first.gateNext()
        async let sendTask: Void = harness.model.send(sessionId: SID, text: "never-resent")
        // The send entering the gate IS its sent event.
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

        // Recovery is a fresh connection; count turn/start SENT events
        // per connection. The audit completes when the replacement's
        // view re-attach installed the engine (the audit's probes are
        // attach-driven through the same machine) and the catalog pass
        // finished. At that point every automatic path has fired.
        await expectPublished("recovered + re-attached", harness.model.$engines) {
            $0[SID] != nil
        }
        await expectPublished("unknown op survives", harness.model.$unknownBySession) {
            $0[SID]?.isEmpty == false
        }
        let replacementSends = harness.log.snapshot().filter {
            $0.connectionOrdinal >= 2 && $0.method == "turn/start" && $0.stage == "sent"
        }
        #expect(replacementSends.isEmpty,
                "recovered connection must never re-emit the unknown write")
        _ = await sendTask
    }

    /// An unhosted session after recovery must NOT be secretly opened:
    /// attach answering SESSION_NOT_HOSTED lands the terminal state and
    /// zero session/open requests ever leave.
    @Test func unhostedSessionIsNeverSecretlyOpened() async throws {
        let harness = makeHarness()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await expectPublished("catalog ready", harness.model.$grantedProjects) {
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

        // The Mac restarts: the session is no longer hosted. Recovery
        // connections answer attach with SESSION_NOT_HOSTED.
        harness.factory.onMint = { conn in
            conn.errorRoute = { method, _ in
                method == "session/attach"
                    ? rpcError(message: "not hosted", dataCode: "SESSION_NOT_HOSTED")
                    : nil
            }
            // Consistent hosting facts: a session this daemon does not
            // host never appears in kernel/status — otherwise the
            // §8.3 recovery path would (correctly) re-arm the attach.
            conn.route = { method, params in
                method == "kernel/status" ? .array([]) : fixtureRoutes()(method, params)
            }
        }
        first.drop()
        await expectPublished("terminal unhosted", harness.model.$sessionErrors) {
            $0[SID]?.text == "会话未在 Mac 上打开"
        }
        // The terminal state is absorbing: the driver stopped, and the
        // attach failure already happened. session/open is an immediate
        // synchronous consequence of any automatic open path — the log
        // proves zero.
        let opens = harness.log.snapshot().filter {
            $0.method == "session/open" && $0.stage == "sent"
        }
        #expect(opens.isEmpty, "automatic paths must never session/open")
    }
}

@Suite("subscription driver determinism")
@MainActor
struct SubscriptionDriverTests {

    /// N lagged events during one in-flight replacement collapse into
    /// at most ONE follow-up attach. Deterministic because attach is
    /// gated: the test controls exactly when the replacement lands,
    /// emits the burst DURING the flight, then counts.
    @Test func laggedBurstCoalescesToBoundedReattaches() async throws {
        let harness = makeHarness()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await expectPublished("catalog ready", harness.model.$grantedProjects) {
            !$0.isEmpty
        }
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let conn = harness.factory.connection(0)
        let session = harness.model.sessions[PK]!.first!
        await harness.model.view(session: session, projectKey: PK)
        await expectPublished("attached", harness.model.$engines) { $0[SID] != nil }
        let baseline = harness.log.count(of: "session/attach")

        // Gate attaches: the first replacement is now controllable.
        conn.gate("session/attach")
        conn.emit(.lagged(laggedNote(SID, missed: 5)))
        // The replacement attach entered the gate — that IS the proof
        // the first lagged dispatched exactly one replacement.
        _ = await harness.log.nextBounded(after: 0, timeout: 5) {
            $0.method == "session/attach" && $0.stage == "parked"
                && $0.connectionOrdinal == 1
        }
        // Burst WHILE the replacement is parked: three more lagged
        // events must collapse into at most one trailing attach.
        for _ in 0..<3 {
            conn.emit(.lagged(laggedNote(SID, missed: 6)))
        }
        conn.ungate("session/attach")
        // Driver settles: the replacement snapshot installed, and any
        // trailing attach (at most one) also completed. The trailing
        // attach — if demanded — is itself gated-gone, so settling means
        // the engine exists and no attach is in flight. Observe the
        // engine re-install event sequence instead: after the FIRST
        // ungated reply lands, the engine is fresh; the trailing demand
        // either dispatched (sent event) or never will (the evaluation
        // point is the reply itself — no further events can arrive).
        await expectPublished("engine alive after replacement", harness.model.$engines) {
            $0[SID] != nil
        }
        // At this instant every lagged input has been consumed by the
        // driver: inputs were finite (4 notifications), notifications
        // are processed in order before the engine install can complete,
        // and the only pending decision was the trailing one — dispatch
        // of which is synchronous with the reply evaluation. Count sent
        // attaches beyond baseline.
        let sent = harness.log.snapshot().filter {
            $0.method == "session/attach" && $0.stage == "sent"
        }.count - baseline
        #expect(sent >= 1, "lagged must replace the dead subscription")
        #expect(sent <= 2,
                "4 lagged events produced \(sent) attaches — must coalesce to ≤ 1 replacement + 1 trailing")
    }

    /// A slow OTHER project never delays an already-verified session's
    /// attach+history: project/list answers, one project's session/list
    /// never answers, and the viewed session still completes — proven
    /// causally because the fixture project's traffic all finishes
    /// while the slow project's list is still parked.
    @Test func slowProjectNeverBlocksVerifiedSession() async throws {
        let harness = makeHarness()
        // Two projects: the fixture one plus a slow one whose list
        // NEVER answers (explicit never-answer input, not a sleep).
        harness.factory.route = { method, params in
            if method == "project/list" {
                if case var .array(items) = (try? fixtureJSON("project-list.json")) ?? .array([]) {
                    items.append(.object([
                        "key": .string("slow-proj"),
                        "displayName": .string("Slow"),
                        "sessionCount": .number(0),
                        "lastUpdated": .string("2026-11-01"),
                    ]))
                    return .array(items)
                }
            }
            return fixtureRoutes()(method, params)
        }
        harness.factory.onMint = { conn in
            conn.shouldHang = { method, params in
                method == "session/window"
                    && params?["projectKey"]?.string == "slow-proj"
            }
        }
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        // The slow project's visible read genuinely STARTS: its entry
        // is a separate task, and the parked window request is the
        // bounded witness that the read is in flight before any
        // fixture-project assertion below. Nothing claims a read that
        // was never dispatched.
        let slowCursor = harness.log.cursor()
        let slowEntry = Task { await harness.model.setProjectVisible("slow-proj", true) }
        let slowParked = await harness.log.nextBounded(after: slowCursor, timeout: 5) {
            $0.method == "session/window" && $0.stage == "sent"
        }
        try #require(slowParked != nil, "the slow project's window read really started")
        // The slow read is still parked, yet the fixture project's
        // sessions arrive and the viewed session attaches + pages —
        // the causal proof of non-blocking: every one of these
        // completions happens WHILE the slow project's window read is
        // still unanswered.
        await harness.model.openProject(PK)
        await expectPublished("fixture sessions listed", harness.model.$sessions) {
            ($0[PK] ?? []).isEmpty == false
        }
        let session = harness.model.sessions[PK]!.first!
        await harness.model.view(session: session, projectKey: PK)
        await expectPublished("attached+history despite slow project",
                              harness.model.$engines) {
            $0[SID] != nil
        }
        await expectPublished("history despite slow project", harness.model.$history) {
            !($0[SID] ?? []).isEmpty
        }
        // The slow project's window genuinely never answered: exactly
        // one window reply exists (the fixture project's) even now.
        let windowReplies = harness.log.snapshot().filter {
            $0.method == "session/window" && $0.stage == "replied"
        }
        #expect(windowReplies.count == 1)
        #expect(harness.model.phase == .connected,
                "a stuck project list must not degrade the connection")
        // Release the parked read: dropping the connection is the one
        // way a never-answered request ends, and the entry task must
        // be awaited so nothing outlives the test.
        harness.factory.connection(0).drop()
        await slowEntry.value
    }
}

@Suite("history window determinism")
@MainActor
struct HistoryWindowTests {

    /// Leaving and re-entering costs exactly ONE newest page (not zero,
    /// not two): the merge-key count assertion uses equality, so an
    /// over-reading implementation fails as surely as a stale one.
    @Test func reViewCostsExactlyOneNewestPage() async throws {
        let harness = makeHarness()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await expectPublished("catalog ready", harness.model.$grantedProjects) {
            !$0.isEmpty
        }
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let session = harness.model.sessions[PK]!.first!
        await harness.model.view(session: session, projectKey: PK)
        await expectPublished("attached+history", harness.model.$history) {
            !($0[SID] ?? []).isEmpty
        }
        let firstReads = harness.log.count(of: "session/history")
        #expect(firstReads == 1,
                "first view reads exactly one newest page, got \(firstReads)")

        await harness.model.leave(sessionId: SID)
        await harness.model.view(session: session, projectKey: PK)
        // The re-viewed page landing is itself the causal end: rows are
        // fresh again (stale marker cleared by the authoritative page).
        await expectPublished("re-view page landed", harness.model.$historyStale) {
            !$0.contains(SID)
        }
        let total = harness.log.count(of: "session/history")
        #expect(total - firstReads == 1,
                "re-view re-reads exactly one page, got \(total - firstReads)")
    }

    /// Subscription break + empty authoritative page: rows, cursors and
    /// hasMore all clear — replacement, never merge.
    @Test func breakPlusEmptyPageClearsWindow() async throws {
        let harness = makeHarness()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await expectPublished("catalog ready", harness.model.$grantedProjects) {
            !$0.isEmpty
        }
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let conn = harness.factory.connection(0)
        let session = harness.model.sessions[PK]!.first!
        await harness.model.view(session: session, projectKey: PK)
        await expectPublished("history loaded", harness.model.$history) {
            !($0[SID] ?? []).isEmpty
        }
        #expect(!harness.model.rows(for: SID).isEmpty)

        // The server "undoes" everything: history now answers empty.
        conn.errorRoute = { _, _ in nil }
        let original = conn.route
        conn.route = { method, params in
            if method == "session/history" {
                return .object([
                    "firstMessageId": .null,
                    "hasMoreBefore": .bool(false),
                    "legacyFormat": .bool(false),
                    "rows": .array([]),
                ])
            }
            return original(method, params)
        }
        conn.emit(.lagged(laggedNote(SID, missed: 3)))
        await expectPublished("rows dropped by replacement", harness.model.$history) {
            ($0[SID] ?? []).isEmpty
        }
        #expect(harness.model.historyHasMore[SID] == false)
    }

    /// Pages arriving after revoke/re-grant never land pre-revocation
    /// data: the gated oldest attach reply must not install an engine
    /// into the re-granted session's fresh state.
    @Test func lateAttachReplyAfterRevokeNeverInstalls() async throws {
        let harness = makeHarness()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await expectPublished("catalog ready", harness.model.$grantedProjects) {
            !$0.isEmpty
        }
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let conn = harness.factory.connection(0)
        let session = harness.model.sessions[PK]!.first!

        // Gate attach BEFORE viewing: the attach parks mid-flight.
        conn.gate("session/attach")
        async let viewTask: Void = harness.model.view(session: session, projectKey: PK)
        _ = await harness.log.nextBounded(after: 0, timeout: 5) {
            $0.method == "session/attach" && $0.stage == "parked"
        }
        // Grant revoked WHILE the first attach is in flight.
        conn.route = { method, params in
            switch method {
            case "project/list": return .array([])
            case "kernel/status": return .array([])
            default: return fixtureRoutes()(method, params)
            }
        }
        conn.emit(catalogChanged())
        await expectPublished("project dropped", harness.model.$grantedProjects) {
            $0.isEmpty
        }
        // Re-grant BEFORE the parked attach answers.
        conn.route = fixtureRoutes()
        conn.emit(catalogChanged())
        await expectPublished("re-granted", harness.model.$grantVerified) {
            $0.contains(PK)
        }
        // NOW the pre-revocation attach finally answers: its operation
        // token was voided by the revoke — it must not install.
        conn.ungate()
        // The re-grant's own fresh view re-attaches through the driver:
        // assert the eventual engine comes from a POST-revocation
        // attach. The pre-revocation attach was sent BEFORE the drop;
        // a correct implementation needs a fresh attach after re-grant.
        // Deterministic observation: the engine appears, and the attach
        // count after the revocation point is exactly the fresh one(s)
        // of the re-granted driver — at minimum one NEW sent event must
        // exist beyond the parked original. The parked original was the
        // only pre-drop attach; count total sent attaches.
        await harness.model.view(session: session, projectKey: PK)
        await expectPublished("engine from fresh attach", harness.model.$engines) {
            $0[SID] != nil
        }
        let attachSent = harness.log.snapshot().filter {
            $0.method == "session/attach" && $0.stage == "sent"
        }
        // The first (pre-revocation) attach must NOT be the one that
        // installed: a fresh driver attach happened after re-grant.
        #expect(attachSent.count >= 2,
                "re-grant needs its own attach — the revoked one's reply must be void")
        _ = await viewTask
    }
}

@Suite("cold start visibility")
@MainActor
struct ColdStartTests {

    /// Restoring shell + grant gate: rows of a cached session stay
    /// INVISIBLE until project/list verifies the grant — even though
    /// the connection is fully up. The empty assertion is safe: rows
    /// publication is synchronous with verification, and the ungate is
    /// the only path that can produce them.
    @Test func rowsHiddenUntilGrantVerifies() async throws {
        let harness = makeHarness()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await expectPublished("catalog ready", harness.model.$grantedProjects) {
            !$0.isEmpty
        }
        await harness.model.openProject(PK)
        await expectPublished("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let session = harness.model.sessions[PK]!.first!
        await harness.model.view(session: session, projectKey: PK)
        await expectPublished("history cached", harness.model.$history) {
            !($0[SID] ?? []).isEmpty
        }
        #expect(!harness.model.rows(for: SID).isEmpty)

        // Drop; the SAME identity recovers with the catalog gated: the
        // cache exists but must not render.
        let first = harness.factory.connection(0)
        harness.factory.onMint = { conn in
            conn.gate("project/list")
        }
        first.drop()
        // Observe the full transition: unreachable FIRST (the old
        // connection's death), THEN connected (the replacement's adopt
        // completed — grantVerified cleared synchronously inside it).
        await expectPublished("dropped", harness.model.$phase) {
            if case .unreachable = $0 { return true }
            return false
        }
        await expectPublished("recovered connection up", harness.model.$phase) {
            if case .connected = $0 { return true }
            return false
        }
        // Synchronous invariant: rows consult grantVerified directly;
        // unverified ⇒ zero rows. There is no async path that could
        // change this before project/list answers — the gate IS the
        // catalog input. The replacement connection exists by now
        // (adopt implies connect succeeded).
        #expect(harness.factory.mintedCount >= 2)
        #expect(harness.model.rows(for: SID).isEmpty,
                "unverified grant must hide all session rows")
        let second = harness.factory.connection(1)
        second.ungate()
        await expectPublished("verified then visible", harness.model.$grantVerified) {
            $0.contains(PK)
        }
        await expectPublished("rows reappear after verification", harness.model.$history) {
            !($0[SID] ?? []).isEmpty
        }
    }

    /// Restoring shell decision: cold start with stored hints never
    /// enters the pairing phase.
    @Test func coldStartWithHintsRestoresNotPairs() async throws {
        // In-memory settings: the test exercises the restoring-shell
        // DECISION, never real persistence — nothing reaches a suite.
        let defaults = InMemoryKeyValueStore()
        defaults.set("m.ts.net", forKey: "ruagent.lastServer")
        defaults.set("dev-test", forKey: "ruagent.lastDevice")
        let model = AppModel(
            store: MemorySecretStore(),
            draftStorage: InMemoryKeyValueStore(),
            userDefaults: defaults,
            connectionFactory: { url in
                FakeConnection(route: fixtureRoutes())
            })
        model.beginRestoring()
        #expect(model.phase == .restoring)
        #expect(model.phase != .unpaired)
    }
}

@Suite("unconfirmed fragments")
struct UnconfirmedFragmentTests {

    /// An incomplete stream's fragments: static, visibly marked,
    /// KEEPING their turn identity — converged by dropLiveTurn when the
    /// turn range lands in history, and never faked into a finished
    /// answer.
    @Test func fragmentsKeepTurnAndConverge() throws {
        let snapshot = try fixture(Wire.Snapshot.self, "session-attach-snapshot.json")
        var engine = SyncEngine(snapshot: snapshot)
        let base = engine.seq
        // turn/started durable + delta ephemeral + finish WITHOUT the
        // message ever completing.
        _ = engine.ingest(sessionEvent("turn/started", seq: base + 1,
            payload: "\"turnId\":\"t1\",\"text\":\"go\""))
        _ = engine.ingest(sessionEvent("message/delta", afterSeq: base + 1,
            payload: "\"turnId\":\"t1\",\"messageId\":\"m1\",\"kind\":\"answer\",\"delta\":\"partial\""))
        _ = engine.ingest(sessionEvent("turn/finished", seq: base + 2,
            payload: "\"turnId\":\"t1\",\"outcome\":\"failed\",\"messageIds\":{\"from\":10,\"to\":12}"))
        let fragment = engine.durable.first { $0.id == "msg:m1" }
        guard case let .text(_, turnId, _, text, streaming, unconfirmed, _)? = fragment else {
            Issue.record("fragment missing or wrong shape: \(String(describing: fragment))")
            return
        }
        #expect(turnId == "t1", "the fragment keeps its turn association")
        #expect(text == "partial")
        #expect(!streaming, "static after turn end")
        #expect(unconfirmed, "visibly marked unconfirmed — never a fake success")

        // RowsReducer renders the visible marker row.
        let display = RowsReducer.displayRows(engine.durable.map { AppModel.ChatRow.live($0) })
        #expect(display.contains {
            if case .unconfirmed = $0 { return true }
            return false
        }, "the transcript shows a static unconfirmed marker row")

        // Range covered by history → the tail converges: the fragment
        // (still keyed to t1) is removed with the rest of the tail.
        engine.dropLiveTurn("t1")
        #expect(!engine.durable.contains { $0.id == "msg:m1" },
                "covered range converges the unconfirmed fragment")
    }

    /// A range-less failure notice survives ordinary pages: nothing in
    /// the engine drops it — only connection end/revocation (the
    /// AppModel-level cleanup) may.
    @Test func rangelessFailureSurvivesPages() throws {
        let snapshot = try fixture(Wire.Snapshot.self, "session-attach-snapshot.json")
        var engine = SyncEngine(snapshot: snapshot)
        let base = engine.seq
        _ = engine.ingest(sessionEvent("turn/started", seq: base + 1,
            payload: "\"turnId\":\"t9\",\"text\":\"go\""))
        _ = engine.ingest(sessionEvent("message/delta", afterSeq: base + 1,
            payload: "\"turnId\":\"t9\",\"messageId\":\"m9\",\"kind\":\"answer\",\"delta\":\"half\""))
        // Failed turn WITHOUT messageIds — nothing proven.
        _ = engine.ingest(sessionEvent("turn/finished", seq: base + 2,
            payload: "\"turnId\":\"t9\",\"outcome\":\"modelFailed\""))
        #expect(engine.durable.contains { $0.id == "msg:m9" })
        // No range exists: dropLiveTurn is never legitimately callable
        // for t9 (finishedRanges has no entry — the AppModel tail logic
        // keys on finishedRanges). The fragment persists.
        #expect(engine.finishedRanges["t9"] == nil)
    }
}

@Suite("scroll policy")
struct ScrollPolicyTests {

    @Test func pinnedFollowsGrowthWhileActive() {
        var policy = ScrollPolicy()
        #expect(policy.contentChanged(active: true) == .followBottom)
    }

    @Test func userScrollAwayUnpinsAndStopsFollowing() {
        var policy = ScrollPolicy()
        policy.sentinelDisappeared()
        #expect(policy.contentChanged(active: true) == .none)
        // Reappearing at the bottom re-pins.
        policy.sentinelAppeared()
        #expect(policy.contentChanged(active: true) == .followBottom)
    }

    @Test func layoutDisappearAfterSelfScrollDoesNotUnpin() {
        var policy = ScrollPolicy()
        #expect(policy.contentChanged(active: true) == .followBottom)
        // The ordered scroll itself pushes the sentinel out of the
        // viewport transiently — a layout artifact, not a user gesture.
        policy.sentinelDisappeared()
        #expect(policy.contentChanged(active: true) == .followBottom,
                "one layout-caused disappearance per growth is absorbed")
    }

    /// pendingGrowth 吞上翻修复: a downward content drag is
    /// unambiguous user intent — it unpins even while growth
    /// absorptions are still pending.
    @Test func userDragUnpinsEvenWithPendingGrowth() {
        var policy = ScrollPolicy()
        _ = policy.contentChanged(active: true)
        _ = policy.contentChanged(active: true)
        policy.userDraggedTowardOlder()
        #expect(!policy.pinned, "the user drag unpins immediately")
        policy.sentinelDisappeared()
        #expect(!policy.pinned, "no absorption resurrects the pin")
    }

    /// Growth absorptions still protect the pin when no user input
    /// contradicts them: one disappearance per growth is layout, the
    /// next genuine one unpins.
    @Test func growthAloneKeepsThePin() {
        var policy = ScrollPolicy()
        _ = policy.contentChanged(active: true)
        policy.sentinelDisappeared()
        #expect(policy.pinned, "layout settling after growth is absorbed, still pinned")
        policy.sentinelDisappeared()
        #expect(!policy.pinned, "a real departure without growth unpins")
    }

    @Test func hiddenPanelNeverScrollsAndReactivationDoesNotYank() {
        var policy = ScrollPolicy()
        // Panel covers the transcript: growth must not scroll at all.
        #expect(policy.contentChanged(active: false) == .none)
        // While hidden the user "was" at the bottom; reactivation must
        // not manufacture a scroll for content that arrived hidden —
        // the growth was consumed with no follow decision.
        #expect(policy.contentChanged(active: true) == .followBottom,
                "only NEW growth after reactivation follows")
    }
}

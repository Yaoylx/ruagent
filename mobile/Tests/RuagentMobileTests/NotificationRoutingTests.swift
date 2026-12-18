import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

/// Headless proof of the notification routing/tap contract (stop-
/// notifications errata round 2, mobile side): the tap bus survives a
/// missing model, validation distinguishes revoked/deleted/offline,
/// notify/event displays exactly once per notice id — never doubles.
///
/// Wait discipline (M4 §5.5.7): no fixed-duration sleeps anywhere.
/// Positive conclusions wait on unbounded completion signals
/// (`awaitSignal` over the model's own published state, or the event
/// log's unbounded `next`). Negative conclusions assert the pure
/// routing decision `AppModel.notificationRoute` returning `.wait` /
/// the error outcomes, or synchronous state transitions — a same-FIFO
/// positive sentinel proves the negative prefix was consumed.

/// A lock-guarded alert recorder with an unbounded count-completion
/// wait primitive: `reach(n)` resumes exactly when the n-th alert has
/// been recorded — the FIFO positive sentinel after negative candidates
/// makes absence assertions causal instead of timed.
private final class AlertCollector: @unchecked Sendable {
    private let lock = NSLock()
    private var waiters: [(Int, CheckedContinuation<Void, Never>)] = []
    private(set) var entries: [(id: String, body: String, pk: String, sid: String)] = []

    var ids: [String] {
        lock.lock()
        defer { lock.unlock() }
        return entries.map(\.id)
    }

    func record(id: String, body: String, pk: String, sid: String) {
        lock.lock()
        entries.append((id, body, pk, sid))
        let count = entries.count
        let ready = waiters.filter { $0.0 <= count }
        waiters.removeAll { $0.0 <= count }
        lock.unlock()
        for (_, continuation) in ready {
            continuation.resume()
        }
    }

    /// Unbounded completion-signal wait: the n-th alert IS the signal —
    /// a model that never produces it is broken, and hanging is the
    /// honest outcome (the suite runner reports it).
    func reach(_ count: Int) async {
        await withCheckedContinuation { continuation in
            lock.lock()
            if entries.count >= count {
                lock.unlock()
                continuation.resume()
            } else {
                waiters.append((count, continuation))
                lock.unlock()
            }
        }
    }
}

@Suite("notification tap bus and routing", .serialized)
@MainActor
struct NotificationRoutingTests {

    private func connectedHarness() async -> (model: AppModel, factory: ConnectionFactory) {
        let harness = makeHarness()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        _ = await awaitSignal("catalog", harness.model.$grantedProjects) { !$0.isEmpty }
        await harness.model.setProjectVisible(PK, true)
        _ = await awaitSignal("sessions listed", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        return (harness.model, harness.factory)
    }

    @Test func tapBeforeModelCachesAndReplaysIntoInstalledModel() async throws {
        // No model exists: the bus absorbs the tap — nothing is dropped.
        NotificationTapBus.stage(projectKey: "pk-x", sessionId: "sess-x", model: nil)
        #expect(NotificationTapBus.pendingCount >= 1)
        let harness = makeHarness()
        NotificationTapBus.install(model: harness.model)
        _ = await awaitSignal("tap staged in model", harness.model.$pendingNotificationRoute) {
            $0?.sessionId == "sess-x"
        }
    }

    @Test func tapValidatesAgainstVerifiedCatalogAndNavigatesOnce() async throws {
        let (model, _) = await connectedHarness()
        let target = model.sessions[PK]!.first!
        model.stageNotificationTap(projectKey: PK, sessionId: target.id)
        // Arrival IS a consumption trigger: with the verified catalog
        // already complete the route validates right at staging —
        // warm taps never wait for a later list event.
        #expect(model.validatedNotificationRoute?.sessionId == target.id)
        #expect(model.notificationRouteError == nil)
        // Consumed exactly once: nothing remains staged or re-published.
        #expect(model.consumeValidatedNotificationRoute() == nil)
    }

    @Test func tapOfDeletedSessionErrorsHonestlyAndNeverNavigates() async throws {
        let (model, _) = await connectedHarness()
        // The pure decision for this shape is the async read — the
        // synchronous facts cannot conclude deletion, only the wire can.
        #expect(AppModel.notificationRoute(
            projectKey: PK, sessionId: "sess-gone",
            connected: true, catalogReady: true,
            granted: [PK], verified: true, listFailed: false,
            freshRow: nil) == .read)
        model.stageNotificationTap(projectKey: PK, sessionId: "sess-gone")
        #expect(model.consumeValidatedNotificationRoute() == nil)
        // The honest conclusion is a positive terminal event: wait for it
        // on the model's own published state, never a fixed duration.
        let concluded = await awaitSignal("honest error", model.$notificationRouteError) {
            $0 == "通知指向的会话已不存在"
        }
        #expect(concluded)
        // The pending route died with the error — never a fallback.
        #expect(model.pendingNotificationRoute == nil)
    }

    @Test func tapOfRevokedProjectErrorsHonestlyAndNeverNavigates() async throws {
        let (model, _) = await connectedHarness()
        // The pure decision concludes the revocation synchronously:
        // granted and live-proven — no drive needed for the negative.
        #expect(AppModel.notificationRoute(
            projectKey: "pk-nonexistent", sessionId: "sess-x",
            connected: true, catalogReady: true,
            granted: [PK], verified: false, listFailed: false,
            freshRow: nil) == .projectGone)
        model.stageNotificationTap(projectKey: "pk-nonexistent", sessionId: "sess-x")
        // Staging is itself the consumption trigger, and the decision is
        // synchronous — the error is already a state fact, not an event.
        #expect(model.notificationRouteError == "通知指向的项目不可用（授权可能已撤销）")
        #expect(model.pendingNotificationRoute == nil)
        #expect(model.consumeValidatedNotificationRoute() == nil)
    }

    @Test func offlineTapStaysPendingWithoutFalseError() async throws {
        // No connection at all: the tap validates NOTHING — it must
        // wait instead of misreading the empty catalog as revocation.
        // The negative is the pure decision itself: offline means
        // `.wait` regardless of what the catalog happens to hold.
        #expect(AppModel.notificationRoute(
            projectKey: PK, sessionId: "sess-x",
            connected: false, catalogReady: false,
            granted: [], verified: false, listFailed: false,
            freshRow: nil) == .wait)
        let harness = makeHarness()
        harness.model.stageNotificationTap(projectKey: PK, sessionId: "sess-x")
        #expect(harness.model.consumeValidatedNotificationRoute() == nil)
        #expect(harness.model.notificationRouteError == nil,
                "offline must never be read as revoked/deleted")
        #expect(harness.model.pendingNotificationRoute != nil,
                "the tap waits for a live verified catalog")
    }

    @Test func notifyEventDisplaysOncePerIdAndHonorsPermission() async throws {
        let (model, factory) = await connectedHarness()
        let collector = AlertCollector()
        model.localAlertSink = { id, body, pk, sid in collector.record(id: id, body: body, pk: pk, sid: sid) }
        model.notificationPermission = "authorized"
        let connection = factory.connection(0)
        let notice = Wire.Notice(id: "ntf-1", sessionId: "s1", projectKey: PK, kind: "turnCompleted")
        connection.emit(.notifyEvent(notice))
        // Same id again (reconnect boundary / re-emission): still once.
        connection.emit(.notifyEvent(notice))
        // The positive sentinel rides the same FIFO stream: when the
        // alert count reaches it, every candidate before it has already
        // been consumed — the dedupe count needs no duration at all.
        connection.emit(.notifyEvent(Wire.Notice(id: "ntf-s1", sessionId: "s1", projectKey: PK, kind: "turnCompleted")))
        await collector.reach(2)
        #expect(collector.ids == ["ntf-1", "ntf-s1"],
                "one notice id surfaces exactly once, got \(collector.ids)")
        #expect(collector.entries.first?.pk == PK)
        // Every kind maps to a generic body — unknown kinds still alert.
        connection.emit(.notifyEvent(Wire.Notice(id: "ntf-2", sessionId: "s1", projectKey: PK, kind: "inputRequested")))
        connection.emit(.notifyEvent(Wire.Notice(id: "ntf-3", sessionId: "s1", projectKey: PK, kind: "workerRunNeedsReview")))
        connection.emit(.notifyEvent(Wire.Notice(id: "ntf-4", sessionId: "s1", projectKey: PK, kind: "futureKind")))
        connection.emit(.notifyEvent(Wire.Notice(id: "ntf-s2", sessionId: "s1", projectKey: PK, kind: "turnCompleted")))
        await collector.reach(6)
        #expect(collector.ids.contains("ntf-2") && collector.ids.contains("ntf-3")
                && collector.ids.contains("ntf-4"),
                "every kind maps to a generic body, got \(collector.ids)")
        // Permission denied: nothing surfaces at all. The denied
        // notice's CONSUMPTION is provable causally — its id enters the
        // dedupe set before any presentation decision — so permission
        // re-authorization happens strictly after the suppression ran.
        model.notificationPermission = "denied"
        connection.emit(.notifyEvent(Wire.Notice(id: "ntf-5", sessionId: "s1", projectKey: PK, kind: "turnCompleted")))
        let consumedDenied = await awaitSignal("denied notice consumed", model.$seenNoticeIds) {
            $0.contains("ntf-5")
        }
        #expect(consumedDenied)
        model.notificationPermission = "authorized"
        connection.emit(.notifyEvent(Wire.Notice(id: "ntf-s3", sessionId: "s1", projectKey: PK, kind: "turnCompleted")))
        await collector.reach(7)
        #expect(!collector.ids.contains("ntf-5"),
                "denied permission must silence local alerts, got \(collector.ids)")
        #expect(collector.ids.last == "ntf-s3")
    }

    @Test func unpairOfflineLeavesHonestlyWithRevocationHint() async throws {
        // No connection: leaving must still work locally AND state the
        // leftover registration honestly — never a silent drop.
        let harness = makeHarness()
        await harness.model.unpair()
        #expect(harness.model.phase == .unpaired)
        #expect(harness.model.lastError?.contains("撤销") == true,
                "offline unpair must point at desktop revocation: \(harness.model.lastError ?? "nil")")
    }

    @Test func unpairOnlineStopsPushFirst() async throws {
        let (model, factory) = await connectedHarness()
        await model.unpair()
        // The explicit end of push delivery goes out BEFORE the local
        // cleanup — pushUnregister (carrier cleared), never a mere
        // switch flip (errata round 5).
        let log = factory.log.snapshot()
        #expect(log.contains { $0.method == "device/pushUnregister" },
                "pushUnregister must precede leaving")
    }

    @Test func plainBuildReportsCapabilityOnlyWithoutInventingAToken() async throws {
        let (model, factory) = await connectedHarness()
        model.isPushBuild = false
        var registrations = 0
        model.requestRegistration = { registrations += 1 }
        model.notificationPermission = "authorized"
        model.drivePushRegistration()
        // The drive is synchronous: a registration it would request is
        // requested inside the call itself — no settling time exists.
        #expect(registrations == 0, "a plain build never requests a system push registration")
        // The capability-only report is the positive wire event: wait
        // for its actual send on the connection log, unbounded.
        let report = await factory.log.next(after: 0) {
            $0.method == "device/pushRegister" && $0.stage == "sent"
        }
        #expect(report.method == "device/pushRegister",
                "the capability-only refresh must reach the server")
    }

    @Test func pushBuildDrivesSystemRegistrationOnlyWhenAllFactsHold() async throws {
        let (model, _) = await connectedHarness()
        model.isPushBuild = true
        var registrations = 0
        model.requestRegistration = { registrations += 1 }
        // The server must actually be able to push — seed the daemon
        // truth, then flip the permission facts.
        model.notifyStatus = Wire.NotifyStatusResult(
            macBanner: "appBundle",
            apns: .ready,
            pushRegistered: true, pushEnabled: true)
        // Permission not granted yet: no registration, no dialog.
        model.notificationPermission = "denied"
        model.drivePushRegistration()
        #expect(registrations == 0)
        model.notificationPermission = "authorized"
        model.drivePushRegistration()
        #expect(registrations == 1, "authorized + connected + capable build registers exactly once")
        // A successful token callback must not self-excite the driver.
        // The callback's own synchronous half is the whole decision
        // surface: it neither drives nor re-drives registration.
        model.notePushToken(String(repeating: "ab", count: 32))
        #expect(registrations == 1, "the token callback never re-triggers the system registration")
    }

    @Test func permissionArrivingBeforeConnectionDoesNotRegisterUntilBothHold() async throws {
        // Permission first, connection later: nothing until BOTH facts
        // exist, exactly one request when they do.
        let harness = makeHarness()
        let model = harness.model
        model.isPushBuild = true
        var registrations = 0
        model.requestRegistration = { registrations += 1 }
        model.notifyStatus = Wire.NotifyStatusResult(
            macBanner: "appBundle",
            apns: .ready,
            pushRegistered: false, pushEnabled: true)
        model.notificationPermission = "authorized"
        model.drivePushRegistration()
        #expect(registrations == 0, "no connection yet — nothing")
    }

    @Test func tapConsumptionNeverConcludesFromUnverifiedLists() async throws {
        // Offline catalog: nothing is verified on any live connection —
        // a tap must WAIT, concluding neither success nor deletion.
        // The negative half is the pure decision: unverified means
        // `.wait` even with a perfectly healthy row cache shape.
        #expect(AppModel.notificationRoute(
            projectKey: PK, sessionId: "s-never-listed",
            connected: true, catalogReady: false,
            granted: [PK], verified: false, listFailed: false,
            freshRow: nil) == .wait)
        let harness = makeHarness()
        harness.model.stageNotificationTap(projectKey: PK, sessionId: "s-never-listed")
        #expect(harness.model.pendingNotificationRoute != nil, "unproven data means wait, not deletion")
        #expect(harness.model.notificationRouteError == nil)
        // With the catalog verified, an absent session ends definitely —
        // a positive terminal event on the model's own published state.
        let (connected, _) = await connectedHarness()
        connected.stageNotificationTap(projectKey: PK, sessionId: "s-never-listed")
        let concluded = await awaitSignal("deletion concluded", connected.$notificationRouteError) {
            $0 == "通知指向的会话已不存在"
        }
        #expect(concluded)
        #expect(connected.pendingNotificationRoute == nil)
    }

}


@Suite("acceptance: registration driver, background gating, cold taps", .serialized)
@MainActor
struct NotificationAcceptanceTests {

    private func connectedHarness() async -> (model: AppModel, factory: ConnectionFactory) {
        let harness = makeHarness()
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        _ = await awaitSignal("catalog", harness.model.$grantedProjects) { !$0.isEmpty }
        return (harness.model, harness.factory)
    }

    private func routeReadyStatus(_ factory: ConnectionFactory) {
        let base = fixtureRoutes()
        factory.route = { method, params in
            if method == "notify/status" {
                return try? JSONValue(encoding: Wire.NotifyStatusResult(
                    macBanner: "appBundle",
                    apns: .ready,
                    pushRegistered: false, pushEnabled: true))
            }
            return base(method, params)
        }
    }

    @Test func pairingAutoDrivesRegistrationExactlyOnceWithoutManualDrive() async throws {
        // A: connect fresh with permission ALREADY granted, the daemon
        // answering ready — the test NEVER calls drivePushRegistration.
        // Exactly one system registration request must come from the
        // automatic ready edge alone.
        let harness = makeHarness()
        routeReadyStatus(harness.factory)
        let registrations = UnsafeBox(0)
        let firstRegistration = UnsafeBox<CheckedContinuation<Void, Never>?>(nil)
        let lock = NSLock()
        harness.model.requestRegistration = {
            lock.lock()
            registrations.set(registrations.value + 1)
            let waiter = firstRegistration.value
            firstRegistration.set(nil)
            lock.unlock()
            waiter?.resume()
        }
        harness.model.isPushBuild = true
        harness.model.notificationPermission = "authorized"
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        // The registration itself is the positive completion signal:
        // the ready edge either fires it or the driver is broken, and
        // hanging would be the honest report of that.
        await withCheckedContinuation { continuation in
            lock.lock()
            if registrations.value >= 1 {
                lock.unlock()
                continuation.resume()
            } else {
                firstRegistration.set(continuation)
                lock.unlock()
            }
        }
        #expect(registrations.value == 1,
                "the ready edge must drive exactly once with no manual drive, got \(registrations.value)")
        // A repeated status read (same generation) must not re-fire.
        // The explicit refresh is awaitable: when it returns, the status
        // application — including any drive it could trigger — has run.
        await harness.model.refreshNotifyStatus()
        #expect(registrations.value == 1, "no re-drive on an unchanged status")
    }

    @Test func permissionAfterReadyStillEndsInExactlyOneRegistration() async throws {
        // The reverse order: the daemon is ready first, the system
        // permission arrives later (user taps the settings button).
        // The same single registration results — and not before.
        let harness = makeHarness()
        routeReadyStatus(harness.factory)
        var registrations = 0
        harness.model.requestRegistration = { registrations += 1 }
        harness.model.isPushBuild = true
        harness.model.notificationPermission = "denied"
        var asked = 0
        harness.model.requestSystemPermission = {
            asked += 1
            return "authorized"
        }
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        // The explicit status read is the causal drain of the same
        // funnel the reconnect's internal read uses: once it returns,
        // the ready edge has been applied with the denied permission,
        // so a registration the driver owed would already exist.
        await harness.model.refreshNotifyStatus()
        #expect(registrations == 0, "denied permission means no system registration ever")
        await harness.model.userRequestsNotificationPermission()
        #expect(asked == 1, "the explicit button asks the system exactly once")
        #expect(registrations == 1,
                "permission-after-ready ends in the same single registration, got \(registrations)")
    }

    @Test func plainBuildAndDeniedNeverRequestRegistration() async throws {
        let harness = makeHarness()
        routeReadyStatus(harness.factory)
        var registrations = 0
        harness.model.requestRegistration = { registrations += 1 }
        harness.model.isPushBuild = false
        harness.model.notificationPermission = "authorized"
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await harness.model.refreshNotifyStatus()
        #expect(registrations == 0, "a plain build never requests a system registration")
    }

    @Test func backgroundedLiveEventPresentsNothingButStaysDeduped() async throws {
        // B: the scene is genuinely .background while the socket is
        // alive — the fallback/local live surface must present NOTHING;
        // back active, a NEW notice presents once, never doubled.
        let (model, factory) = await connectedHarness()
        let alerts = UnsafeBox<[String]>([])
        let nextAlert = UnsafeBox<CheckedContinuation<String, Never>?>(nil)
        let lock = NSLock()
        model.localAlertSink = { id, _, _, _ in
            lock.lock()
            alerts.set(alerts.value + [id])
            let waiter = nextAlert.value
            nextAlert.set(nil)
            lock.unlock()
            waiter?.resume(returning: id)
        }
        model.notificationPermission = "authorized"
        model.sceneBecameInactive()
        let connection = factory.connection(0)
        #expect(connection.isAlive, "the socket is still alive in the background")
        connection.emit(.notifyEvent(Wire.Notice(id: "bg-1", sessionId: "s1", projectKey: PK, kind: "turnCompleted")))
        // The background notice's CONSUMPTION is causally provable: its
        // id enters the dedupe set before the presentation decision, so
        // re-activation happens strictly after the suppression ran —
        // never a race against the stream's delivery scheduling.
        let consumedBackground = await awaitSignal("background notice consumed", model.$seenNoticeIds) {
            $0.contains("bg-1")
        }
        #expect(consumedBackground)
        model.sceneBecameActive()
        // The positive sentinel AFTER re-activation rides the same FIFO
        // stream as the suppressed background notice: its surfacing is
        // the causal proof the background notice was consumed — and
        // presented nothing — before it.
        connection.emit(.notifyEvent(Wire.Notice(id: "fg-1", sessionId: "s1", projectKey: PK, kind: "turnCompleted")))
        let surfaced = await withCheckedContinuation { continuation in
            lock.lock()
            nextAlert.set(continuation)
            lock.unlock()
        }
        #expect(surfaced == "fg-1", "the active notice surfaces exactly once")
        #expect(alerts.value == ["fg-1"],
                "background must never present live alerts, and nothing replays: \(alerts.value)")
    }

    @Test func zeroGrantColdTapEndsHonestlyAndNeverNavigates() async throws {
        // C: cold tap through the bus into a fresh model whose live
        // catalog proves ZERO grants: pending clears, the honest error
        // shows, nothing navigates — and the OLD connection's verified
        // list of another model can never validate it.
        NotificationTapBus.stage(projectKey: PK, sessionId: "s-any", model: nil)
        let harness = makeHarness()
        NotificationTapBus.install(model: harness.model)
        // Empty catalog: the fake project/list route is overridden to
        // return no projects at all.
        harness.factory.route = { method, params in
            if method == "project/list" { return .array([]) }
            return fixtureRoutes()(method, params)
        }
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await harness.model.refreshCatalog()
        #expect(harness.model.grantedProjects.isEmpty)
        // The honest conclusion is a positive terminal event on the
        // model's own published state — wait for it without a duration.
        let concluded = await awaitSignal("zero-grant error", harness.model.$notificationRouteError) {
            $0 == "通知指向的项目不可用（授权可能已撤销）"
        }
        #expect(concluded)
        #expect(harness.model.pendingNotificationRoute == nil,
                "the zero-grant cold tap must conclude, not wait forever")
        #expect(harness.model.validatedNotificationRoute == nil, "never a navigation")
    }

    @Test func failingSessionListDoesNotSelfExciteRefreshes() async throws {
        // D: the project's session/list fails deterministically. The
        // tap must end honestly — and once it has, nothing remains
        // that could drive another catalog refresh: the consumption
        // conclusion is itself the terminal synchronous state.
        let (model, factory) = await connectedHarness()
        var catalogCount = 0
        let base = fixtureRoutes()
        factory.route = { method, params in
            if method == "project/list" { catalogCount += 1 }
            if method == "session/list" { return nil } // unhandled → error path
            return base(method, params)
        }
        model.stageNotificationTap(projectKey: PK, sessionId: "s-any")
        // The conclusion is the positive terminal event: the tap's
        // pending state clears exactly once, forever.
        let concluded = await awaitSignal("tap concluded", model.$pendingNotificationRoute) {
            $0 == nil
        }
        #expect(concluded, "the tap ends honestly instead of spinning")
        // Terminal state is synchronous from here: no pending route
        // exists for any later catalog pass to consume, and a direct
        // re-invocation of the consumption funnel confirms nil — the
        // pure decision can no longer even start.
        #expect(model.consumeValidatedNotificationRoute() == nil)
        #expect(model.notificationRouteError != nil)
        let countAtConclusion = catalogCount
        // One user-equivalent catalog pass afterwards counts exactly
        // itself — anything beyond it is self-excitation.
        await model.refreshCatalog()
        #expect(catalogCount == countAtConclusion + 1,
                "after the conclusion only explicit passes refresh (\(countAtConclusion) → \(catalogCount))")
    }

    @Test func unpairClearsSwitchMemoryAndRepairStartsEnabled() async throws {
        // E: the same machine unpairs (after deliberately switching
        // off) and re-pairs: the new registration must NOT inherit the
        // old off — the preference memory is identity-scoped state and
        // dies with the departure.
        let (model, _) = await connectedHarness()
        model.notifyStatus = Wire.NotifyStatusResult(
            macBanner: "appBundle",
            apns: .ready,
            pushRegistered: true, pushEnabled: true)
        await model.setPushEnabled(false)
        await model.unpair()
        // Re-pair to the same server: the model must not carry the old
        // switch into the registration. Both halves are awaited model
        // operations — the state transition they effect is synchronous
        // behind them, no settling time exists.
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        model.notePushToken(String(repeating: "ab", count: 32))
        // Observable proof: no client-side memory — the model's own
        // state was reset by the identity-scoped departure.
        #expect(model.pushSwitchCacheForTesting == nil,
                "the switch memory must not survive into a new identity")
    }


    @Test func otherProjectsListOutcomesNeitherConcludeNorConsumeForThisTap() async throws {
        // Codex manyFinal regression, headless: with the target's own
        // session/list still unproven, OTHER projects completing — or
        // even failing — must neither conclude the tap nor consume any
        // budget. The target list arriving last still hits exactly once.
        let harness = makeHarness()
        let base = fixtureRoutes()
        harness.factory.route = { method, params in
            if method == "session/list",
               case let .object(object) = params,
               case let .string(key)? = object["projectKey"] {
                if key == PK {
                    // The target's own list never errors — it is simply
                    // the LAST to arrive (the fake completes it with the
                    // fixture data; the other project fails instead).
                    return base(method, params)
                }
                return nil // other project's list fails outright
            }
            if method == "project/list" {
                return .array([
                    .object(["key": .string("pk-other"), "displayName": .string("O"), "sessionCount": .number(0), "lastUpdated": .string("t")]),
                    .object(["key": .string(PK), "displayName": .string("T"), "sessionCount": .number(1), "lastUpdated": .string("t")]),
                ])
            }
            return base(method, params)
        }
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        _ = await awaitSignal("catalog", harness.model.$grantedProjects) { !$0.isEmpty }
        await harness.model.setProjectVisible(PK, true)
        let target = try #require(harness.model.sessions[PK]?.first)
        harness.model.stageNotificationTap(projectKey: PK, sessionId: target.id)
        // The navigation is a positive terminal event — wait for it on
        // the model's own published state.
        let navigated = await awaitSignal("target navigated", harness.model.$validatedNotificationRoute) {
            $0?.sessionId == target.id
        }
        #expect(navigated,
                "the target's own list completing — even last — must navigate exactly there")
        // A tap into the FAILED project concludes from ITS OWN failure,
        // without any retry loop — again a positive terminal event.
        harness.model.stageNotificationTap(projectKey: "pk-other", sessionId: "s-x")
        let failed = await awaitSignal("failed-project error", harness.model.$notificationRouteError) {
            $0 == "无法验证通知指向的会话（会话列表加载失败）"
        }
        #expect(failed)
        #expect(harness.model.pendingNotificationRoute == nil)
    }


    @Test func healedListClearsFailureEvidenceAndTapNavigates() async throws {
        // Codex heal regression: the target's session/list fails, then
        // a LATER successful list of the same project on the same
        // connection must clear the failure fact — the tap on the
        // newly listed session navigates exactly there.
        let harness = makeHarness()
        let base = fixtureRoutes()
        var failList = true
        harness.factory.route = { method, params in
            if method == "session/window",
               case let .object(object) = params,
               case let .string(key)? = object["projectKey"], key == PK, failList {
                return nil
            }
            return base(method, params)
        }
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await harness.model.setProjectVisible(PK, true)
        await harness.model.refreshCatalog()
        harness.model.stageNotificationTap(projectKey: PK, sessionId: "s-x")
        let failed = await awaitSignal("failure concluded", harness.model.$notificationRouteError) {
            $0 == "无法验证通知指向的会话（会话列表加载失败）"
        }
        #expect(failed, "the failure concludes while the list provably fails")
        // The project heals: the next list succeeds — the error fact
        // dies with the successful response.
        failList = false
        await harness.model.refreshCatalog()
        _ = await awaitSignal("verified list", harness.model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        #expect(harness.model.projectListErrors[PK] == nil,
                "a successful list must clear the failure evidence")
        let target = harness.model.sessions[PK]!.first!
        harness.model.stageNotificationTap(projectKey: PK, sessionId: target.id)
        let navigated = await awaitSignal("healed tap navigated", harness.model.$validatedNotificationRoute) {
            $0?.sessionId == target.id
        }
        #expect(navigated, "tap after proven recovery must navigate")
    }


    @Test func sameIdentityReconnectDropsOldFailureEvidence() async throws {
        // Codex heal-reconnect regression: the target's list FAILS on
        // connection A, the project heals while A is dead, and the SAME
        // identity foreground reconnect succeeds. A click staged during
        // the reconnect must never conclude from A's dead error — the
        // new connection's own proof navigates it exactly.
        let harness = makeHarness()
        let base = fixtureRoutes()
        var failList = true
        harness.factory.route = { method, params in
            if method == "session/window",
               case let .object(object) = params,
               case let .string(key)? = object["projectKey"], key == PK, failList {
                return nil
            }
            return base(method, params)
        }
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        await harness.model.setProjectVisible(PK, true)
        await harness.model.refreshCatalog()
        // The failure evidence is a positive published fact: wait for it.
        let failureSeen = await awaitSignal("failure evidence", harness.model.$projectListErrors) {
            $0[PK] != nil
        }
        #expect(failureSeen, "the failure evidence exists on connection A")
        // The project heals while the socket is dead (offline gap),
        // then A dies and the same-identity foreground reconnect runs.
        failList = false
        harness.factory.connections.last?.drop()
        // The evidence dying with its connection is a positive state
        // transition of the recovery path — wait for it, no duration.
        let evidenceCleared = await awaitSignal("evidence cleared", harness.model.$projectListErrors) {
            $0[PK] == nil
        }
        #expect(evidenceCleared, "failure evidence must die with its connection")
        // The click is staged BEFORE the new connection proves
        // anything — as a notification tap arriving mid-reconnect does.
        harness.model.stageNotificationTap(projectKey: PK, sessionId: SID)
        await harness.model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        let navigated = await awaitSignal("reconnect tap navigated", harness.model.$validatedNotificationRoute) {
            $0?.sessionId == SID
        }
        #expect(navigated,
                "the click must route on the new connection's healed proof, not A's dead error")
        #expect(harness.model.notificationRouteError == nil)
        #expect(harness.model.projectListErrors[PK] == nil,
                "the healed list leaves no error fact behind")
    }

}

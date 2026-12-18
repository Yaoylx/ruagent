import Combine
import Foundation
import RuagentCore
import Testing
import TestSupport
@testable import RuagentMobile

/// Deterministic observation helpers for the AppModel test suites.
///
/// Discipline (plan §10/T12): every wait is a CONTINUATION fed by the
/// model's own published state or by connection-side request/notification
/// events — never a sleep/poll sampling loop, never two acts waiting on
/// each other. The only sleeping task anywhere is the external hard
/// cut-off: it fires once, fails the test, and never decides success.

/// A lock-guarded recording subscription. `sink` subscribes
/// SYNCHRONOUSLY at initialization — on the constructing test's own
/// thread, which for a @MainActor suite is the main thread — so:
///   1. the subscription is ordered against the model's own MainActor
///      publishes exactly the way the test code is ordered: no event
///      published after the recorder exists can be missed, and no
///      subscription races a send across threads (the original
///      signal-11 class of defect);
///   2. recording runs inside Combine's own callback on the publishing
///      thread, never as an enqueued Swift-concurrency job — so the
///      recorder does not depend on ANY actor's scheduling to observe.
/// Consumers scan recorded copies and wait on cancellation-aware
/// continuations from any executor without occupying an actor — the
/// exact inverse of a MainActor-confined `for await` child, which only
/// starts when the main actor's job queue reaches it and can therefore
/// deadlock parallel suites (jobs queued behind each other's waits).
final class PublishedValueRecorder<V>: @unchecked Sendable {
    /// One waiter's atomic decision state (audit M4 final-review round-2
    /// blocker 1). Registration and cancellation race arbitrarily — the
    /// task may already be cancelled BEFORE the cancellation handler is
    /// even installed, in which case `onCancel` runs BEFORE the
    /// operation body — so the two closures decide inside ONE lock:
    ///   - `.pending` — the cancel won the race: registration must
    ///     NEVER install a continuation and resumes immediately instead;
    ///   - `.registered` — the continuation is installed; cancel or a
    ///     record resolves it exactly once;
    ///   - `.resolved` — exactly one owner resumed it; every later
    ///     arrival (a late cancel, a late registration check) is a no-op.
    /// Keyed by object identity so cancel/remove are exact and no
    /// cancelled-ids set can ever leak entries.
    private final class WaiterRef {
        enum State {
            case pending
            case registered(CheckedContinuation<Void, Never>)
            case resolved
        }
        var state: State = .pending
    }

    private let lock = NSLock()
    private var recorded: [V] = []
    private var waiters: [ObjectIdentifier: WaiterRef] = [:]
    private var cancellable: AnyCancellable?

    init(_ publisher: some Publisher<V, Never>) {
        cancellable = publisher.sink { [weak self] value in
            self?.record(value)
        }
    }

    private func record(_ value: V) {
        let continuations: [CheckedContinuation<Void, Never>] = lock.withLock {
            recorded.append(value)
            let refs = waiters.values
            waiters.removeAll()
            var continuations: [CheckedContinuation<Void, Never>] = []
            for ref in refs {
                if case let .registered(continuation) = ref.state {
                    ref.state = .resolved
                    continuations.append(continuation)
                }
            }
            return continuations
        }
        continuations.forEach { $0.resume() }
    }

    /// Copy of every recorded value strictly after `cursor`, plus the
    /// cursor advanced past them — copy-out under the lock, consume
    /// outside it.
    func values(after cursor: Int) -> (values: [V], cursor: Int) {
        lock.withLock {
            guard recorded.count > cursor else { return ([], cursor) }
            return (Array(recorded[cursor...]), recorded.count)
        }
    }

    /// Test-visible count of live waiters — the deterministic regression
    /// asserts a cancelled waiter leaves ZERO residue without any value
    /// ever being published.
    var debugWaiterCount: Int {
        lock.withLock { waiters.count }
    }

    /// Cancellation-aware one-shot wakeup: resumes `true` once ANY new
    /// value has been recorded at or past `cursor` — or immediately when
    /// the waiting task is cancelled, EVEN IF the cancellation was
    /// delivered before the registration ran. The three facts — already
    /// recorded, already cancelled, registration — are one atomic
    /// decision inside the same lock, so cancel-before-registration,
    /// cancel-after-registration and cancel-vs-record each resolve the
    /// continuation exactly once and never depend on a later publish.
    func waitForChange(after cursor: Int) async -> Bool {
        if lock.withLock({ recorded.count > cursor }) { return true }
        let ref = WaiterRef()
        let key = ObjectIdentifier(ref)
        await withTaskCancellationHandler {
            await withCheckedContinuation { continuation in
                let immediate = lock.withLock { () -> Bool in
                    if recorded.count > cursor {
                        ref.state = .resolved
                        return true
                    }
                    switch ref.state {
                    case .pending:
                        if Task.isCancelled {
                            // The cancellation landed before or during
                            // registration: never install the waiter —
                            // resume at once, registered nowhere, so no
                            // future publish is ever needed.
                            ref.state = .resolved
                            return true
                        }
                        ref.state = .registered(continuation)
                        waiters[key] = ref
                        return false
                    case .registered, .resolved:
                        // Impossible by construction — one registration
                        // runs at most once — but never install twice.
                        return true
                    }
                }
                if immediate { continuation.resume() }
            }
        } onCancel: {
            let continuation = lock.withLock { () -> CheckedContinuation<Void, Never>? in
                switch ref.state {
                case let .registered(continuation):
                    ref.state = .resolved
                    waiters.removeValue(forKey: key)
                    return continuation
                case .pending:
                    // The cancel arrived BEFORE the registration: mark
                    // the decision inside the same lock the registration
                    // consults — when it runs it must not install.
                    ref.state = .resolved
                    return nil
                case .resolved:
                    return nil
                }
            }
            continuation?.resume()
        }
        return true
    }
}

/// Observe a @Published property until `predicate` holds. The recorder
/// subscribes synchronously on the caller's own thread, so a state that
/// ALREADY holds — or lands before the watcher child first runs — can
/// never be missed; a state that never arrives hits the external hard
/// cut-off and fails. The watcher child is deliberately NOT confined to
/// any actor: confining it to the main actor makes its start depend on
/// the main actor's job queue, which parallel @MainActor suites can
/// starve indefinitely. Only the per-value predicate evaluation hops
/// onto the main actor — a bounded, non-blocking hand-off that can
/// never hold the queue.
@MainActor
func awaitPublished<V>(
    _ description: String,
    _ publisher: some Publisher<V, Never>,
    deadlineNs: UInt64 = 10_000_000_000,
    where predicate: @escaping @MainActor (V) -> Bool
) async -> Bool {
    let recorder = PublishedValueRecorder(publisher)
    return await withTaskGroup(of: Bool.self) { group in
        group.addTask {
            var cursor = 0
            while !Task.isCancelled {
                let batch = recorder.values(after: cursor)
                cursor = batch.cursor
                for value in batch.values {
                    if await predicate(value) { return true }
                }
                guard await recorder.waitForChange(after: cursor) else {
                    return false
                }
            }
            return false
        }
        group.addTask {
            try? await Task.sleep(nanoseconds: deadlineNs)
            return false
        }
        let first = await group.next() ?? false
        group.cancelAll()
        return first
    }
}

@MainActor
func expectPublished<V>(
    _ description: String,
    _ publisher: some Publisher<V, Never>,
    deadlineNs: UInt64 = 10_000_000_000,
    where predicate: @escaping @MainActor (V) -> Bool
) async {
    let ok = await awaitPublished(description, publisher,
                                  deadlineNs: deadlineNs, where: predicate)
    #expect(ok, Comment(rawValue: "unmet: \(description)"))
}

/// Unbounded completion-signal wait on a published stream: resumes true
/// with the first value satisfying the predicate. There is deliberately
/// NO cutoff here — the signal IS the completion of the driven work;
/// a state that never arrives means the production path is broken, and
/// hanging is the honest outcome (the suite runner reports it), never
/// a silent pass bought with a fixed duration.
@MainActor
func awaitSignal<V>(
    _ description: String,
    _ publisher: some Publisher<V, Never>,
    where predicate: @escaping @MainActor (V) -> Bool
) async -> Bool {
    for await value in publisher.values where predicate(value) {
        return true
    }
    return false
}

/// An ordered, lock-guarded event log tests can subscribe to: entries
/// appended by a scripted connection (request methods, emissions) are
/// observable through continuations — the assertion consumes the EVENT
/// of the request being sent/replied, never a timing guess.
final class EventLog: @unchecked Sendable {
    struct Entry: Equatable, Sendable {
        var connectionOrdinal: Int
        var method: String
        /// `sent` when the request was issued, `replied` when the route
        /// answered it, `failed` when it ended in an error.
        var stage: String
    }

    private let lock = NSLock()
    private var entries: [Entry] = []
    /// (continuation, cursor, predicate) — resumed by the first entry
    /// at index >= cursor matching the predicate.
    private var waiters: [(CheckedContinuation<Entry, Never>, Int, (Entry) -> Bool)] = []
    /// Bounded waiters: same matching, plus a self-owned resolution
    /// guard so the timer-vs-event race resolves the continuation
    /// exactly once. Keyed by id so timeout removal is exact.
    private var boundedWaiters: [UUID: (CheckedContinuation<Entry?, Never>, Int, (Entry) -> Bool)] = [:]
    /// Count waiters: resume when `sent` entries of `method` reach a
    /// target — the observation primitive for "exactly N requests".
    /// The UUID keys them for exact timeout removal.
    private var countWaiters: [(UUID, String, Int, CheckedContinuation<Bool, Never>)] = []

    func append(_ entry: Entry) {
        lock.lock()
        entries.append(entry)
        let index = entries.count - 1
        let matching = waiters.filter { index >= $0.1 && $0.2(entry) }
        waiters.removeAll { index >= $0.1 && $0.2(entry) }
        let matchingBounded = boundedWaiters.filter { index >= $0.value.1 && $0.value.2(entry) }
        for id in matchingBounded.keys { boundedWaiters.removeValue(forKey: id) }
        var countResumed: [CheckedContinuation<Bool, Never>] = []
        if entry.stage == "sent" {
            countWaiters.removeAll { _, method, target, continuation in
                let count = entries.filter {
                    $0.method == method && $0.stage == "sent"
                }.count
                if count >= target {
                    countResumed.append(continuation)
                    return true
                }
                return false
            }
        }
        lock.unlock()
        for (continuation, _, _) in matching {
            continuation.resume(returning: entry)
        }
        for (_, (continuation, _, _)) in matchingBounded {
            continuation.resume(returning: entry)
        }
        countResumed.forEach { $0.resume(returning: true) }
    }

    func snapshot() -> [Entry] {
        lock.lock()
        defer { lock.unlock() }
        return entries
    }

    func count(of method: String) -> Int {
        lock.lock()
        defer { lock.unlock() }
        return entries.filter { $0.method == method && $0.stage == "sent" }.count
    }

    /// Resolve true when `sent` entries of `method` reach `target` —
    /// false at the observer's OWN hard timeout (a test failure input,
    /// never a hang). Exactly one of (count reached, timeout) resumes
    /// the continuation: the loser path finds the waiter already gone.
    @discardableResult
    func awaitCount(of method: String, reaching target: Int,
                    timeout: TimeInterval = 10) async -> Bool {
        if count(of: method) >= target { return true }
        let id = UUID()
        let timer = Task { [weak self] in
            try? await Task.sleep(nanoseconds: UInt64(timeout * 1_000_000_000))
            guard !Task.isCancelled, let self else { return }
            let timedOut = self.lock.withLock { () -> CheckedContinuation<Bool, Never>? in
                guard let index = self.countWaiters.firstIndex(where: { $0.0 == id })
                else { return nil }
                let continuation = self.countWaiters[index].3
                self.countWaiters.remove(at: index)
                return continuation
            }
            timedOut?.resume(returning: false)
        }
        defer { timer.cancel() }
        return await withCheckedContinuation { continuation in
            self.lock.withLock {
                // Re-check inside the lock: the reaching append may have
                // landed between the outer count and the registration.
                let current = self.entries.filter {
                    $0.method == method && $0.stage == "sent"
                }.count
                if current >= target {
                    continuation.resume(returning: true)
                } else {
                    self.countWaiters.append((id, method, target, continuation))
                }
            }
        }
    }

    /// Position marker: entries strictly after it are the ones a test
    /// ACT produced — pre-existing traffic can never satisfy the wait.
    func cursor() -> Int {
        lock.withLock { entries.count }
    }

    /// Unbounded continuation wait: resumes with the first entry at or
    /// after `cursor` matching the predicate — the completion signal of
    /// the scripted work itself. No cutoff by design: if the input the
    /// test drives never produces the entry, the production path is
    /// broken and hanging is the honest outcome. The registration
    /// happens inside the SAME lock as the re-scan, so an entry landing
    /// between the first check and the registration can never be missed.
    func next(after cursor: Int,
              matching predicate: @escaping (Entry) -> Bool) async -> Entry {
        await withCheckedContinuation { continuation in
            lock.withLock {
                if let existing = entries.enumerated().first(
                    where: { $0.offset >= cursor && predicate($0.element) })?.element {
                    continuation.resume(returning: existing)
                } else {
                    waiters.append((continuation, cursor, predicate))
                }
            }
        }
    }

    /// Bounded variant: nil after `timeout` — the OBSERVER's hard
    /// cut-off, implemented INSIDE the log: exactly one of (matching
    /// event, timeout) resolves the continuation, and the loser path
    /// finds the waiter already gone. Never a task-group race whose
    /// loser continuation could hang the group scope. A nil is a test
    /// failure, never a hang; the caller must still release whatever
    /// input it was waiting on (ungate/drop).
    func nextBounded(after cursor: Int, timeout: TimeInterval = 10,
                     matching predicate: @escaping @Sendable (Entry) -> Bool) async -> Entry? {
        if let existing = lock.withLock({
            entries.enumerated().first { $0.offset >= cursor && predicate($0.element) }?.element
        }) {
            return existing
        }
        let id = UUID()
        let timer = Task { [weak self] in
            try? await Task.sleep(nanoseconds: UInt64(timeout * 1_000_000_000))
            guard !Task.isCancelled, let self else { return }
            let continuation = self.lock.withLock {
                self.boundedWaiters.removeValue(forKey: id)?.0
            }
            // nil continuation here means the event won — correct.
            continuation?.resume(returning: nil)
        }
        defer { timer.cancel() }
        return await withCheckedContinuation { continuation in
            lock.withLock {
                // Re-scan inside the SAME lock as the registration: an
                // entry landing between the outer check and here must
                // resolve the waiter — otherwise the wakeup is missed
                // forever (the classic check-then-register race).
                if let existing = entries.enumerated().first(
                    where: { $0.offset >= cursor && predicate($0.element) })?.element {
                    continuation.resume(returning: existing)
                } else {
                    boundedWaiters[id] = (continuation, cursor, predicate)
                }
            }
        }
    }
}

private extension NSLock {
    func withLock<T>(_ body: () throws -> T) rethrows -> T {
        self.lock()
        defer { self.unlock() }
        return try body()
    }
}

// MARK: fixtures

func fixtureDir() -> URL {
    if let env = ProcessInfo.processInfo.environment["RUAGENT_WIRE_FIXTURES"] {
        return URL(fileURLWithPath: env)
    }
    return URL(fileURLWithPath: #filePath)
        .deletingLastPathComponent()
        .deletingLastPathComponent()
        .deletingLastPathComponent()
        .appendingPathComponent("fixtures/wire")
}

func fixtureJSON(_ name: String) throws -> JSONValue {
    try JSONDecoder().decode(
        JSONValue.self,
        from: Data(contentsOf: fixtureDir().appendingPathComponent(name)))
}

func fixture<T: Decodable>(_ type: T.Type, _ name: String) throws -> T {
    try JSONDecoder().decode(
        T.self, from: Data(contentsOf: fixtureDir().appendingPathComponent(name)))
}

// Fixture ids read back from the committed files (a regenerated dump
// needs no edits).
let PK = (try? JSONDecoder().decode(
    [Wire.ProjectSummary].self,
    from: Data(contentsOf: fixtureDir().appendingPathComponent("project-list.json"))))?
    .first?.key ?? ""
let SID = (try? JSONDecoder().decode(
    Wire.Snapshot.self,
    from: Data(contentsOf: fixtureDir().appendingPathComponent("session-attach-snapshot.json"))))?
    .session.id ?? ""
let EPOCH = (try? JSONDecoder().decode(
    Wire.Snapshot.self,
    from: Data(contentsOf: fixtureDir().appendingPathComponent("session-attach-snapshot.json"))))?
    .epoch ?? ""
let SNAPSEQ = (try? JSONDecoder().decode(
    Wire.Snapshot.self,
    from: Data(contentsOf: fixtureDir().appendingPathComponent("session-attach-snapshot.json"))))?
    .seq ?? 0

/// An rpc error body decoded from a literal — RpcErrorData has no public
/// memberwise init, and tests never hand-assemble protocol objects.
func rpcError(code: Int = -32000, message: String,
              dataCode: String) -> KernelError {
    let data = try! JSONDecoder().decode(
        Wire.RpcErrorData.self,
        from: Data(#"{"code":"\#(dataCode)"}"#.utf8))
    return .rpc(code: code, message: message, data: data)
}

/// Same with explicit impact counts — the ConfirmationRequired wire
/// shape the remote projection must carry verbatim. Absent counts stay
/// absent (the wire never invents zeros).
func rpcErrorWithCounts(code: Int = -32000, message: String,
                        dataCode: String, hiddenThinking: Int? = nil,
                        hiddenReasoning: Int? = nil) -> KernelError {
    var fields = #""code":"\#(dataCode)""#
    if let hiddenThinking { fields += #","hiddenThinking":\#(hiddenThinking)"# }
    if let hiddenReasoning { fields += #","hiddenReasoning":\#(hiddenReasoning)"# }
    let data = try! JSONDecoder().decode(
        Wire.RpcErrorData.self,
        from: Data("{\(fields)}".utf8))
    return .rpc(code: code, message: message, data: data)
}

func sessionEvent(_ kind: String, seq: UInt64? = nil, afterSeq: UInt64? = nil,
                  sessionId: String = SID, epoch: String = EPOCH,
                  payload: String? = nil) -> Wire.SessionEventNotification {
    var parts = "\"sessionId\":\"\(sessionId)\",\"epoch\":\"\(epoch)\",\"kind\":\"\(kind)\""
    if let seq { parts += ",\"seq\":\(seq)" }
    if let afterSeq { parts += ",\"afterSeq\":\(afterSeq)" }
    if let payload { parts += ",\"payload\":{\(payload)}" }
    return try! JSONDecoder().decode(
        Wire.SessionEventNotification.self,
        from: Data("{\(parts)}".utf8))
}

func laggedNote(_ sessionId: String, missed: UInt64) -> Wire.SessionLagged {
    try! JSONDecoder().decode(
        Wire.SessionLagged.self,
        from: Data("{\"sessionId\":\"\(sessionId)\",\"missed\":\(missed)}".utf8))
}

func catalogChanged(_ projectKeys: [String] = [], hostedRows: [[String: Any]] = []) -> KernelClient.Notification {
    let object: [String: Any] = [
        "projectKeys": projectKeys,
        "sessions": hostedRows,
    ]
    let data = try! JSONSerialization.data(withJSONObject: object)
    return .catalogChanged(try! JSONDecoder().decode(Wire.CatalogChanged.self, from: data))
}

// MARK: scripted connection

/// Scripted connection driving the REAL production call paths. `route`
/// maps method→result; `errorRoute` maps method→a thrown error (the
/// deterministic half-dead-peer model: a bounded catalog read DEADLINES
/// at the transport — the deadline event itself is the input, never a
/// sleep). Requests and replies land in the shared `EventLog` so tests
/// assert on ordered EVENTS, and `gate`/`drop`/`emit` expose exactly the
/// acts a live socket could perform. `probe` controls the liveness
/// probe outcome.
final class FakeConnection: ServerConnection, @unchecked Sendable {
    private let lock = NSLock()
    private var sink: AsyncStream<KernelClient.Notification>.Continuation
    private var live = false
    var route: (String, JSONValue?) -> JSONValue?
    var errorRoute: (String, JSONValue?) -> KernelError?
    /// When set, `connect` itself fails with this error — the transport
    /// never even answers initialize (the initial-connect failure input).
    var connectError: KernelError?
    /// Deterministic never-answer model: matching requests park until
    /// `drop()` (a peer that accepted but never replies — the input is
    /// explicit, not a sleep).
    var shouldHang: ((String, JSONValue?) -> Bool)?
    /// The probe outcome: `true` answers alive, `false` dead, `nil`
    /// parks the probe until `resolveProbe` (the recv-lost model).
    var probe: Bool? = true
    let log: EventLog?
    let ordinal: Int

    init(route: @escaping (String, JSONValue?) -> JSONValue?,
         errorRoute: ((String, JSONValue?) -> KernelError?)? = nil,
         log: EventLog? = nil, ordinal: Int = 0) {
        self.route = route
        self.errorRoute = errorRoute ?? { _, _ in nil }
        self.log = log
        self.ordinal = ordinal
        var c: AsyncStream<KernelClient.Notification>.Continuation!
        notifications = AsyncStream { c = $0 }
        sink = c
    }

    let notifications: AsyncStream<KernelClient.Notification>
    var isAlive: Bool { lock.withLock { live } }

    private func note(_ method: String, _ stage: String) {
        log?.append(.init(connectionOrdinal: ordinal, method: method, stage: stage))
    }

    func connect(clientInfo: Wire.ClientInfo,
                 deviceToken: String?,
                 redeem: Wire.InitializeRedeem?) async throws -> Wire.InitializeResult {
        if let connectError {
            note("initialize", "failed")
            sink.finish()
            throw connectError
        }
        lock.withLock { live = true }
        note("initialize", "replied")
        return try fixture(Wire.InitializeResult.self, "initialize-result.json")
    }

    func request(method: String, params: JSONValue?) async throws -> JSONValue {
        note(method, "sent")
        if shouldHang?(method, params) == true {
            // A hanging request never completes successfully — the
            // parked suspension is its only lifetime; any release
            // ends disconnected.
            try? await parkIfLive(method)
            note(method, "failed")
            throw KernelError.disconnected
        }
        let gated = lock.withLock { gateAll || gatedMethods.contains(method) }
        if gated {
            // Parked requests end ONE way: ungate resumes them onto the
            // route; drop() already failed them. Whether this request
            // parks at all is decided atomically with the registration
            // — a drop landing between a check and a registration can
            // never strand a waiter nobody will wake.
            try await parkIfLive(method)
        }
        guard lock.withLock({ live }) else {
            note(method, "failed")
            throw KernelError.disconnected
        }
        if let error = errorRoute(method, params) {
            note(method, "failed")
            throw error
        }
        if let result = route(method, params) {
            let replyKey = "reply/" + method + (params?["rows"]?.number.map { "/" + String(Int($0)) } ?? "")
            if lock.withLock({ gatedMethods.contains(replyKey) }) {
                try await parkIfLive(replyKey)
            }
            note(method, "replied")
            return result
        }
        note(method, "failed")
        throw KernelError.rpc(code: -32601, message: "no route \(method)", data: nil)
    }

    func probeLiveness() async -> Bool {
        if let outcome = lock.withLock({ probe }) { return outcome }
        // Parked probe: resumes only when the test resolves it (the
        // recv-lost / late-pong model — never a timeout guess).
        return await withCheckedContinuation { continuation in
            lock.withLock { probeWaiters.append(continuation) }
        }
    }

    private var probeWaiters: [CheckedContinuation<Bool, Never>] = []

    /// Resolve a parked probe (late pong or never-arriving recv loss —
    /// the test picks the boolean).
    func resolveProbe(_ outcome: Bool) {
        let waiters = lock.withLock { () -> [CheckedContinuation<Bool, Never>] in
            let list = probeWaiters
            probeWaiters = []
            return list
        }
        waiters.forEach { $0.resume(returning: outcome) }
    }

    func detach() {
        lock.withLock { live = false }
        sink.finish()
    }

    /// The socket silently died: `isAlive` reports false but the
    /// notification stream does NOT end — the only observer is a
    /// foreground check. Nothing else can react, so assertions after
    /// `sceneBecameActive` isolate exactly that branch.
    func silentlyKill() {
        lock.withLock { live = false }
    }

    /// Socket died: pending gated requests fail, the stream finishes.
    func drop() {
        lock.withLock { live = false }
        let gates = lock.withLock { () -> [(String, CheckedContinuation<Void, Never>)] in
            let list = methodGates
            methodGates = []
            return list
        }
        gates.forEach { $0.1.resume() }
        resolveProbe(false)
        sink.finish()
    }

    func emit(_ note: KernelClient.Notification) {
        sink.yield(note)
    }

    /// Gate control: `gate(method)` parks matching requests; `ungate`
    /// releases every parked request. `gateAll` parks ALL requests.
    private var gateAll = false
    private var gatedMethods: Set<String> = []
    private var methodGates: [(String, CheckedContinuation<Void, Never>)] = []

    func gateNext() { lock.withLock { gateAll = true } }

    func gate(_ method: String) {
        lock.withLock { _ = gatedMethods.insert(method) }
    }

    /// Stop gating FUTURE calls of `method` while leaving every
    /// already-parked request of it parked — the parked batch keeps
    /// its suspension until the normal `ungate` release; only the
    /// gate membership for new arrivals is removed.
    func ungateFutureOnly(_ method: String) {
        lock.withLock { _ = gatedMethods.remove(method) }
    }

    func ungate(_ method: String? = nil) {
        let released = lock.withLock { () -> [(String, CheckedContinuation<Void, Never>)] in
            if let method {
                gatedMethods.remove(method)
                let hits = methodGates.filter { $0.0 == method }
                methodGates.removeAll { $0.0 == method }
                return hits
            }
            gateAll = false
            gatedMethods = []
            let all = methodGates
            methodGates = []
            return all
        }
        released.forEach { $0.1.resume() }
    }

    /// Gate parking, atomic: the continuation registers in the SAME
    /// lock that proves the connection live and still gated. A dead or
    /// ungated connection never registers — the request fails right
    /// here instead of stranding a waiter drop() already passed. The
    /// `parked` log entry lands inside the registration closure, so
    /// observing it proves the waiter exists (drop/ungate can never
    /// hit zero parked requests after it).
    private func parkIfLive(_ method: String) async throws {
        // Registration itself is the proof of parking: under one lock
        // the connection must be live AND the gate still set, else the
        // request fails at once (drop() already passed or never
        // existed). Registered continuations are released exactly once
        // by ungate/drop; after release the live check decides whether
        // the request continues (ungate) or failed with the socket.
        var registered = false
        await withCheckedContinuation { (c: CheckedContinuation<Void, Never>) in
            let parkedNow = lock.withLock { () -> Bool in
                guard live else { return false }
                methodGates.append((method, c))
                return true
            }
            if parkedNow {
                registered = true
                // Parked evidence strictly after registration: whoever
                // observes this entry holds proof the waiter exists, so
                // drop/ungate can never hit zero parked requests.
                note(method, "parked")
            } else {
                c.resume()
            }
        }
        guard registered, lock.withLock({ live }) else {
            note(method, "failed")
            throw KernelError.disconnected
        }
    }

    /// Requests currently parked in gates.
    func parkedCount() -> Int { lock.withLock { methodGates.count } }

    func sentMethods() -> [String] {
        log?.snapshot().filter {
            $0.connectionOrdinal == ordinal && $0.stage == "sent"
        }.map(\.method) ?? []
    }
}

/// Read the real fixture session rows. Test routing derives ids and
/// window rows from these objects instead of inventing hardcoded fake
/// identities.
private func fixtureSessionRows() -> [JSONValue] {
    guard let value = try? fixtureJSON("session-list.json"),
          case let .array(rows) = value else { return [] }
    return rows
}

private func fixtureObjectString(_ object: [String: JSONValue], _ key: String) -> String? {
    guard let value = object[key], case let .string(text) = value else { return nil }
    return text
}

private func fixtureRequestedIds(_ params: JSONValue?) -> [String]? {
    guard let params, case let .object(object) = params,
          let value = object["sessionIds"], case let .array(items) = value else { return nil }
    return items.compactMap { item in
        if case let .string(id) = item { return id }
        return nil
    }
}

/// Routing for the standard fixture catalog.
func fixtureRoutes() -> (String, JSONValue?) -> JSONValue? {
    { method, params in
        switch method {
        case "project/list": return try? fixtureJSON("project-list.json")
        case "kernel/status": return try? fixtureJSON("kernel-status.json")
        case "session/list":
            let rows = fixtureSessionRows()
            guard let requested = fixtureRequestedIds(params) else { return .array(rows) }
            var byId: [String: JSONValue] = [:]
            for row in rows {
                guard case let .object(object) = row,
                      let id = fixtureObjectString(object, "id") else { continue }
                byId[id] = row
            }
            return .array(requested.compactMap { byId[$0] })
        case "session/window":
            let rows = fixtureSessionRows()
            var ids: [JSONValue] = []
            for row in rows {
                guard case let .object(object) = row,
                      let id = fixtureObjectString(object, "id") else { continue }
                ids.append(.string(id))
            }
            var count = 0
            if let params, case let .object(object) = params,
               let rowsValue = object["rows"], case let .number(number) = rowsValue {
                count = Int(number)
            }
            return .object([
                "ids": .array(ids),
                "rows": .array(Array(rows.prefix(max(0, min(count, rows.count))))),
            ])
        case "session/history": return try? fixtureJSON("session-history.json")
        case "session/attach": return try? fixtureJSON("session-attach-snapshot.json")
        case "session/open":
            return (try? fixtureJSON("session-open.json"))?["result"]
        case "session/create": return try? fixtureJSON("session-create.json")
        case "model/list": return .array([
            .object([
                "providerId": .string("local"), "modelId": .string("first"),
                "name": .string("First"), "current": .bool(true),
                "efforts": .array([.null, .string("high")]),
            ]),
            .object([
                "providerId": .string("local"), "modelId": .string("second"),
                "name": .string("Second"), "current": .bool(false),
                "efforts": .array([.null]),
            ]),
        ])
        case "model/switch":
            return .object(["identity": .object([
                "providerId": .string("local"), "modelId": .string("second"),
            ])])
        case "turn/start": return .object(["turnId": .string("t-new")])
        case "turn/stop": return .object([:])
        case "worker/answer": return .object([:])
        case "project/config": return try? fixtureJSON("project-config.json")
        case "memory/list": return try? fixtureJSON("memory-list.json")
        case "memory/search": return try? fixtureJSON("memory-search.json")
        case "memory/show": return .object(["body": .string("entry body"), "updated": .string("2026-11-01")])
        case "worker/list": return try? fixtureJSON("worker-list.json")
        case "worker/get": return .object([:])
        case "plans/list": return try? fixtureJSON("plans-list.json")
        case "plans/read": return try? fixtureJSON("plans-read.json")
        case "context/summary": return try? fixtureJSON("context-report.json")
        default: return nil
        }
    }
}

/// Mints scripted connections in order, all sharing one EventLog. Tests
/// customize the first connection up-front and use `onMint` to script
/// later recovery connections — deterministic INPUT preparation, never
/// post-hoc timing.
final class ConnectionFactory: @unchecked Sendable {
    let log = EventLog()
    private let lock = NSLock()
    private var ordinal = 0
    private(set) var connections: [FakeConnection] = []
    var route: (String, JSONValue?) -> JSONValue? = fixtureRoutes()
    var errorRoute: ((String, JSONValue?) -> KernelError?)?
    /// Called synchronously when a connection is minted — the test
    /// installs gates/routes before the model ever uses it.
    var onMint: (@MainActor (FakeConnection) -> Void)?

    @MainActor
    func make(_ url: String) throws -> any ServerConnection {
        let connection = lock.withLock { () -> FakeConnection in
            ordinal += 1
            return FakeConnection(route: { [self] method, params in
                route(method, params)
            }, errorRoute: { [self] method, params in
                errorRoute?(method, params)
            }, log: log, ordinal: ordinal)
        }
        lock.withLock { connections.append(connection) }
        onMint?(connection)
        return connection
    }

    func connection(_ index: Int) -> FakeConnection {
        lock.withLock { connections[index] }
    }

    var mintedCount: Int { lock.withLock { connections.count } }
}

@MainActor
func makeHarness() -> (model: AppModel, store: MemorySecretStore,
                       factory: ConnectionFactory, log: EventLog) {
    let store = MemorySecretStore()
    let factory = ConnectionFactory()
    let model = AppModel(
        store: store,
        draftStorage: InMemoryKeyValueStore(),
        userDefaults: InMemoryKeyValueStore(),
        connectionFactory: { url in try factory.make(url) })
    try! store.save("token.m.ts.net.dev-test", value: "tok")
    return (model, store, factory, factory.log)
}

/// Same harness shape with a caller-controlled REAL draft suite — the
/// special persistence wiring: cold-start enumeration tests pre-seed a
/// real temporary DraftStore before the model ever reads it, and the
/// enumeration is what must find the record (§8.3 r5). These tests are
/// the persistence category — out of the ordinary harness scope.
@MainActor
func makeHarness(draftSuite: String) -> (model: AppModel, store: MemorySecretStore,
                                         factory: ConnectionFactory, log: EventLog) {
    let store = MemorySecretStore()
    let factory = ConnectionFactory()
    let model = AppModel(
        store: store,
        draftSuite: draftSuite,
        userDefaults: UserDefaults(suiteName: "ruagent.test.\(UUID().uuidString).defaults")!,
        connectionFactory: { url in try factory.make(url) })
    try! store.save("token.m.ts.net.dev-test", value: "tok")
    return (model, store, factory, factory.log)
}

/// A lock-guarded mutable box for test scripting: the connection route
/// closure reads it at request time, the test writes it at act time —
/// dynamic replies (post-event truth) without data races.
final class UnsafeBox<T>: @unchecked Sendable {
    private let lock = NSLock()
    private var storage: T
    init(_ value: T) { storage = value }
    var value: T {
        lock.lock()
        defer { lock.unlock() }
        return storage
    }
    func set(_ newValue: T) {
        lock.lock()
        storage = newValue
        lock.unlock()
    }
}

/// A single-use deterministic interleaving gate for test hooks (audit
/// M4 final-review round-2 blocker 3): tasks passing `park()` suspend
/// until `open()`; `awaitEntry(count:)` resumes when exactly that many
/// tasks have ARRIVED at the gate. Every wait is a continuation fed by
/// the counterpart act itself — no timer anywhere, and a test that
/// never opens the gate hangs honestly instead of passing on a guess.
final class TestGate: @unchecked Sendable {
    private let lock = NSLock()
    private var entries = 0
    private var entryWaiters: [(Int, CheckedContinuation<Void, Never>)] = []
    private var openWaiters: [CheckedContinuation<Void, Never>] = []
    private var opened = false

    /// Park the caller at the gate. Cancellation is deliberately NOT
    /// observed: the test controls the release through `open()`, and a
    /// production cancellation mid-teardown must not smuggle the task
    /// past the interleaving point early.
    func park() async {
        let (releaseNow, hit) = lock.withLock { () -> (Bool, [CheckedContinuation<Void, Never>]) in
            entries += 1
            let matching = entryWaiters.filter { entries >= $0.0 }
            entryWaiters.removeAll { entries >= $0.0 }
            return (opened, matching.map(\.1))
        }
        // Resumed strictly OUTSIDE the lock — continuations never run
        // under a lock they do not own.
        hit.forEach { $0.resume() }
        if releaseNow { return }
        await withCheckedContinuation { continuation in
            let resumeNow = lock.withLock { () -> Bool in
                if opened { return true }
                openWaiters.append(continuation)
                return false
            }
            if resumeNow { continuation.resume() }
        }
    }

    /// Resume when at least `count` tasks have arrived at `park()` —
    /// checked and registered inside the same lock, so an arrival
    /// landing between the first check and the registration is never
    /// missed.
    func awaitEntry(count: Int = 1) async {
        await withCheckedContinuation { continuation in
            lock.withLock {
                if entries >= count {
                    continuation.resume()
                } else {
                    entryWaiters.append((count, continuation))
                }
            }
        }
    }

    /// Number of tasks that have arrived at the gate so far.
    var entryCount: Int {
        lock.withLock { entries }
    }

    /// Release every parked and future task. Idempotent: the gate is
    /// single-purpose, so re-opening is a no-op.
    func open() {
        let waiters = lock.withLock { () -> [CheckedContinuation<Void, Never>] in
            opened = true
            let all = openWaiters
            openWaiters = []
            return all
        }
        waiters.forEach { $0.resume() }
    }
}

// MARK: unbounded rig helpers (M4 final-review round-2 blocker 5)
//
// The teardown and projection suites must never reach a fixed-duration
// timer through ANY path: their connection preparation and event
// consumption wait exclusively on the model's own published completion
// signals through `awaitSignal` — unbounded by design, since the signal
// IS the driven work's completion. The bounded `connect()` helpers of
// the base suites keep their existing contract for their own tests;
// these variants exist so no NEW test path ever passes through the
// 10 s `awaitPublished` timer.
extension SessionWindowRig {
    /// Same connection preparation as `connect()` with every wait on the
    /// unbounded completion signal of the fact itself: the grant
    /// verification publish and nothing else.
    func connectUnbounded() async throws {
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        _ = await awaitSignal("verified", model.$grantVerified) { $0.contains(PK) }
        await model.refreshCatalog()
    }
}

extension WorkerWindowRig {
    /// Same connection preparation as `connect()` with every wait on
    /// unbounded completion signals: grant verification, the session
    /// list landing and the engine attach — each is the exact fact the
    /// driven traffic must produce, never a duration.
    func connectUnbounded() async throws {
        await model.reconnect(host: "m.ts.net", deviceId: "dev-test")
        _ = await awaitSignal("verified", model.$grantVerified) { $0.contains(PK) }
        await model.openProject(PK)
        _ = await awaitSignal("sessions listed", model.$sessions) {
            !($0[PK] ?? []).isEmpty
        }
        let session = try #require(model.sessions[PK]?.first)
        await model.view(session: session, projectKey: PK)
        _ = await awaitSignal("attached", model.$engines) { $0[SID] != nil }
    }

    /// The engine consuming exactly seq `seq` — observed on the engine's
    /// own published seq, unbounded: the consumption is a fact the
    /// production pipeline owes, not a duration to guess.
    func awaitEventConsumedUnbounded(_ seq: UInt64) async {
        _ = await awaitSignal("event \(seq) consumed", model.$engines) {
            ($0[SID]?.seq ?? 0) >= seq
        }
    }
}

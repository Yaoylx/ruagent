import Foundation

/// Async JSON-RPC client over `URLSessionWebSocketTask` for the daemon's
/// remote listener (`wss://<host>/ruagent` behind Tailscale Serve).
///
/// **Single-use**: `connect` may be called once. Reconnecting means a
/// NEW `KernelClient` — this is what actually removes the cross-
/// connection races (a dead receive loop can never see a newer pending
/// map, because there is none in this object). `connect` on an already
/// opened client throws `.disconnected`.
///
/// Request semantics (plan §8.3): one request per id; replies matched by
/// `id`; in-flight requests NEVER retry — a drop rejects all pending
/// The connection surface AppModel (and tests) need. `KernelClient` is
/// the real implementation; tests substitute a scripted fake so
/// AppModel's reconnect/hold/pending semantics are exercised for real.
/// Class-bound so the model's generation check (`self.client === c`)
/// compares identities, not values.
public protocol ServerConnection: AnyObject, Sendable {
    var notifications: AsyncStream<KernelClient.Notification> { get }
    var isAlive: Bool { get }
    @discardableResult
    func connect(clientInfo: Wire.ClientInfo,
                 deviceToken: String?,
                 redeem: Wire.InitializeRedeem?) async throws -> Wire.InitializeResult
    func request(method: String, params: JSONValue?) async throws -> JSONValue
    /// The same request with an explicit client-side deadline: the
    /// pending continuation is removed and resumed by the timeout path
    /// itself. Implementations without per-request deadlines fall back
    /// to the unbounded form — but KernelClient implements it truly.
    func request(method: String, params: JSONValue?, deadlineNs: UInt64) async throws -> JSONValue
    /// One bounded liveness probe (foreground half-open detection):
    /// `true` only when the peer provably answered. Implementations
    /// must bound themselves — a dead network fails fast, never hangs.
    func probeLiveness() async -> Bool
    func detach()
}

extension ServerConnection {
    /// Default probe: any bounded read proves the socket; the 15s
    /// client deadline of read methods bounds it (KernelClient probes
    /// with a WebSocket-level ping instead).
    public func probeLiveness() async -> Bool {
        (try? await request(method: "kernel/status", params: nil)) != nil
    }

    public func request(method: String, params: JSONValue?, deadlineNs: UInt64) async throws -> JSONValue {
        try await request(method: method, params: params)
    }
}

extension ServerConnection {
    /// Typed request with no params (read methods take `NoParams`).
    public func request<R: Decodable>(method: String, as type: R.Type) async throws -> R {
        try await request(method: method, params: nil).decode(R.self)
    }

    /// Convenience typed request.
    public func request<P: Encodable, R: Decodable>(
        method: String,
        params: P?,
        as type: R.Type,
        deadlineNs: UInt64? = nil
    ) async throws -> R {
        let raw: JSONValue? = try params.map { try JSONValue(encoding: $0) }
        if let deadlineNs {
            return try await request(method: method, params: raw, deadlineNs: deadlineNs).decode(R.self)
        }
        return try await request(method: method, params: raw).decode(R.self)
    }
}

/// Client-side failure of one `worker/rows` batch, distinct from any
/// wire error so the caller can always tell whose fault it was. Both
/// cases leave the connection itself untouched — the caller may retry
/// with a corrected batch.
public enum WorkerActivityError: Error, Sendable, Equatable {
    /// The paging cursor exceeds the IEEE-754 safe integer ceiling
    /// (2^53 − 1): beyond it JSON pipelines that re-encode through a
    /// Double silently corrupt the value, and the lookback merge
    /// compares byte positions by exact equality. NOTHING was sent.
    case cursorBeyondSafeInteger
}

extension WorkerActivityError: LocalizedError {
    public var errorDescription: String? {
        switch self {
        case .cursorBeyondSafeInteger:
            return "回看分页游标超出安全整数范围"
        }
    }
}

public enum WorkerRowsError: Error, Sendable, Equatable {
    /// More unique ids than the server's hard cap of 50. NOTHING was
    /// sent: the caller must split the batch itself — silently reading
    /// a prefix would drop the tail ids unobserved.
    case tooManyIds(count: Int)
    /// The reply is not a valid batch: not strict `[Wire.WorkerRow]`
    /// (the required fields are part of the schema), a duplicate task
    /// id, or an id the batch never asked for. A malformed reply never
    /// masquerades as proven absence.
    case invalidReply
}

extension WorkerRowsError: LocalizedError {
    public var errorDescription: String? {
        switch self {
        case let .tooManyIds(count):
            return "worker/rows 一批最多 50 个任务 ID，收到 \(count) 个"
        case .invalidReply:
            return "worker/rows 的回包与请求不符，未采用"
        }
    }
}

extension ServerConnection {
    /// The typed `worker/activity` read: one backwards page of a task's
    /// derived lookback file (iphone-loading-design-20261203 §6). This
    /// is a plain bounded request — the paging cursor, single-flight
    /// and merge discipline all belong to the caller; a decode failure
    /// surfaces as `KernelError` like every other typed read, and the
    /// server's typed parameter verdicts (INVALID_PARAMS with the typed
    /// bounds) pass through unmodified so the caller can restart the
    /// paging walk honestly. Do not confuse this RPC method with the
    /// ephemeral `worker/activity` PUSH event of `SyncEngine` — they
    /// share nothing but the method-name string.
    public func workerActivity(sessionId: String, taskId: String,
                               before: UInt64? = nil,
                               maxBytes: Int? = nil) async throws -> Wire.WorkerActivityResult {
        // Wire boundary: a paging cursor beyond the IEEE-754 safe
        // integer ceiling never leaves the phone — a Double round-trip
        // would silently corrupt it and the merge compares positions
        // by exact equality.
        guard Wire.WorkerActivityParams.validBefore(before) else {
            throw WorkerActivityError.cursorBeyondSafeInteger
        }
        return try await request(
            method: "worker/activity",
            params: Wire.WorkerActivityParams(
                sessionId: sessionId, taskId: taskId,
                before: before, maxBytes: maxBytes),
            as: Wire.WorkerActivityResult.self)
    }

    /// The typed `worker/rows` read: light rows of exactly these task
    /// ids, in the request order of first occurrences, absent for
    /// non-members. Input normalization mirrors the server's own
    /// contract before anything leaves the phone: an EMPTY id list
    /// answers empty without a request; repeated ids dedupe by first
    /// occurrence; MORE than 50 unique ids fail with
    /// `WorkerRowsError.tooManyIds` before the wire — the caller owns
    /// batching. The reply must be a valid subset of the request: any
    /// decode failure of the strict row shape, a duplicate or an
    /// unasked id fails the WHOLE batch with `invalidReply` — partial
    /// content never installs silently. Ordinary business errors (rpc,
    /// disconnected, timedOut) pass through unmodified for the caller's
    /// own recovery. Nothing here knows cards, caches or demand — the
    /// integration layer owns connections, authorization and what the
    /// rows mean.
    public func workerRows(sessionId: String, taskIds: [String]) async throws -> [Wire.WorkerRow] {
        var unique: [String] = []
        var seen = Set<String>()
        for taskId in taskIds where seen.insert(taskId).inserted {
            unique.append(taskId)
        }
        if unique.isEmpty { return [] }
        guard unique.count <= 50 else {
            throw WorkerRowsError.tooManyIds(count: unique.count)
        }
        let value = try await request(
            method: "worker/rows",
            params: JSONValue(encoding: Wire.WorkerRowsParams(
                sessionId: sessionId, taskIds: unique)))
        let rows: [Wire.WorkerRow]
        do {
            rows = try value.decode([Wire.WorkerRow].self)
        } catch {
            throw WorkerRowsError.invalidReply
        }
        var returned = Set<String>()
        for row in rows {
            guard seen.contains(row.taskId), returned.insert(row.taskId).inserted else {
                throw WorkerRowsError.invalidReply
            }
        }
        return rows
    }
}

/// Pure frame-coalescing state machine (plan §8): contiguous
/// `message/delta` notifications of the SAME (sessionId, messageId,
/// kind, epoch) with contiguous `afterSeq` merge into one frame
/// carrying the joined delta — anything else (other kind, non-delta
/// event, epoch change, seq discontinuity) is a flush boundary and
/// lands as its own frame. Merging only reduces frequency;
/// first-appearance order is never altered, and no state-carrying
/// notification is ever dropped. Extracted as a pure value type so the
/// merge/split rules are directly testable without any transport.
public struct DeltaCoalescer: Sendable {
    /// One buffered mergeable frame.
    public struct PendingDelta: Sendable {
        public var sessionId: String
        /// Merge key: `msg:<messageId>` for model text, `act:<taskId>`
        /// for worker activity fragments.
        public var mergeKey: String
        public var kind: String
        public var epoch: String
        public var afterSeq: UInt64?
        public var text: String
        /// Raw notification template; the merged frame reuses every
        /// other field verbatim, only the text field is replaced.
        public var template: Wire.SessionEventNotification

        public func render() -> Wire.SessionEventNotification {
            var event = template
            if case var .object(payload) = event.payload ?? .object([:]) {
                let field = template.kind == "message/delta" ? "delta" : "text"
                payload[field] = .string(text)
                event.payload = .object(payload)
            }
            return event
        }
    }

    public private(set) var pending: PendingDelta?

    public init() {}

    /// Mergeable fragment key: model `message/delta` by messageId+kind;
    /// worker `worker/activityDelta`/`worker/thinkingDelta` by taskId.
    public static func deltaKey(_ event: Wire.SessionEventNotification)
        -> (mergeKey: String, kind: String, delta: String)? {
        switch event.kind {
        case "message/delta":
            guard let messageId = event.payload?["messageId"]?.string else { return nil }
            return ("msg:" + messageId,
                    event.payload?["kind"]?.string ?? "answer",
                    event.payload?["delta"]?.string ?? "")
        case "worker/activityDelta", "worker/thinkingDelta":
            guard let taskId = event.payload?["taskId"]?.string else { return nil }
            return ("act:" + event.kind + ":" + taskId,
                    event.kind,
                    event.payload?["text"]?.string ?? "")
        default:
            return nil
        }
    }

    /// Feed one event; returns the frames to emit IN ORDER (zero or
    /// more flushed frames, never the new pending one). `merged`
    /// reports whether this event folded into the buffer.
    public mutating func ingest(_ event: Wire.SessionEventNotification)
        -> (emitted: [Wire.SessionEventNotification], merged: Bool) {
        guard let (mergeKey, kind, delta) = Self.deltaKey(event) else {
            // Every non-delta event is a flush boundary and lands itself.
            var out: [Wire.SessionEventNotification] = []
            if let flushed = flush() { out.append(flushed) }
            out.append(event)
            return (out, false)
        }
        if let current = pending,
           current.sessionId == event.sessionId,
           current.mergeKey == mergeKey,
           current.kind == kind,
           current.epoch == event.epoch,
           current.afterSeq == event.afterSeq {
            pending?.text += delta
            pending?.afterSeq = event.afterSeq
            return ([], true)
        }
        var out: [Wire.SessionEventNotification] = []
        if let flushed = flush() { out.append(flushed) }
        pending = PendingDelta(
            sessionId: event.sessionId,
            mergeKey: mergeKey,
            kind: kind,
            epoch: event.epoch,
            afterSeq: event.afterSeq,
            text: delta,
            template: event)
        return (out, false)
    }

    /// Emit and clear the buffered frame (tail flush / teardown).
    public mutating func flush() -> Wire.SessionEventNotification? {
        guard let current = pending else { return nil }
        pending = nil
        return current.render()
    }

    /// Whether the buffered frame is still exactly this one (the tail
    /// timer's identity check: same key+epoch means nobody else flushed).
    public func pendingIs(mergeKey: String, epoch: String) -> Bool {
        pending?.mergeKey == mergeKey && pending?.epoch == epoch
    }
}

/// continuations with `.disconnected`. Registration and liveness share
/// one lock; a continuation is resumed only when its entry was the one
/// removed (no double-resume).
public final class KernelClient: ServerConnection, @unchecked Sendable {

    public enum Notification {
        case sessionEvent(Wire.SessionEventNotification)
        case lagged(Wire.SessionLagged)
        case catalogChanged(Wire.CatalogChanged)
        /// `notify/event` — the daemon's live foreground channel
        /// (protocol v7): one terminal notice, locator-only, exactly
        /// once per connected authorized device. It is NOT a session
        /// subscription: it arrives for every granted project whether
        /// or not any session of it is open.
        case notifyEvent(Wire.Notice)
        /// A notification kind the phone does not model.
        case other(String, JSONValue?)
    }

    /// The whole connection, held and released under `lock`. Taking it
    /// out is the one atomic teardown: pending map, notify continuation,
    /// socket and session go together.
    private struct Live {
        var task: URLSessionWebSocketTask
        var session: URLSession
        var notify: AsyncStream<Notification>.Continuation
    }

    private let url: URL
    private var live: Live?
    /// Single-use latch: once `connect` has been attempted, this object
    /// is permanently spent — even after teardown (which nils `live`).
    /// A reconnect is always a NEW `KernelClient`; a closed object can
    /// never be reused.
    private var everOpened = false
    private var nextId: UInt64 = 0
    /// One in-flight request: its continuation plus the deadline task
    /// (nil for write commands, which are never client-timed-out — they
    /// are also never retried, so only a socket drop ends them). The
    /// timer removes the entry by id and resumes exactly once, so a
    /// late reply finds no entry and is dropped (plan §6.5 discipline).
    private struct PendingEntry {
        var continuation: CheckedContinuation<JSONValue, Error>
        var deadline: Task<Void, Never>?
    }
    private var pending: [UInt64: PendingEntry] = [:]
    private let lock = NSLock()

    /// Read-only methods, subscription commands and the plain
    /// deviceToken `initialize` get a bounded client deadline: a
    /// half-open socket fails them instead of hanging forever. Their
    /// outcome on timeout is UNKNOWN, so the whole connection is torn
    /// down — a bounded request never overlaps itself on one socket.
    /// Business writes carry no client deadline: they are never retried
    /// anyway (§8.3). **The redeem initialize is explicitly unbounded**:
    /// the daemon parks the reply until a Local user approves/denies on
    /// the Mac, and the invite's own TTL is the real lifetime — a
    /// client deadline would kill a legitimately pending approval.
    /// internal for direct wire-verification tests; the table is a
    /// pure method→deadline predicate with no behavior of its own.
    static func bounded(_ method: String) -> Bool {
        if method == "initialize" { return true }
        if method.hasPrefix("session/attach") || method.hasPrefix("session/detach") { return true }
        let reads = [
            "session/history", "session/list", "session/window",
            "project/list", "kernel/status",
            "worker/list", "worker/get", "worker/rows", "worker/window",
            "worker/activity",
            "plans/list", "plans/read",
            "memory/list", "memory/search", "memory/show", "context/summary",
            "project/config", "model/list", "kernel/sessions",
        ]
        return reads.contains(method)
    }
    /// Client deadline for bounded requests/probes. A UI-facing product
    /// constant, not a network measurement.
    static let requestDeadlineNs: UInt64 = 15_000_000_000

    /// Notifications of this connection; finishes exactly once, when the
    /// socket dies or `detach()` runs.
    public let notifications: AsyncStream<Notification>
    private let notifySink: AsyncStream<Notification>.Continuation

    public init(url: URL) {
        self.url = url
        var continuation: AsyncStream<Notification>.Continuation!
        notifications = AsyncStream { continuation = $0 }
        notifySink = continuation
    }

    /// The request deadline override in nanoseconds: `nil` uses the
    /// product constant. Real deployments never pass this; scripted
    /// loopback verification needs a short but real deadline to prove
    /// the timeout path itself rather than a fake one.
    public convenience init(url: URL, requestDeadlineOverrideNs: UInt64) {
        self.init(url: url)
        deadlineOverride = requestDeadlineOverrideNs
    }

    private var deadlineOverride: UInt64?
    private var effectiveDeadlineNs: UInt64 {
        deadlineOverride ?? Self.requestDeadlineNs
    }

    /// Open the socket and send `initialize`. Callable once.
    /// `deviceToken` reconnects a paired device; `redeem` claims an
    /// invite (the server defers the reply until a Local approve/deny —
    /// P2 pending-oneshot; a drop cancels it).
    @discardableResult
    public func connect(
        clientInfo: Wire.ClientInfo,
        deviceToken: String? = nil,
        redeem: Wire.InitializeRedeem? = nil
    ) async throws -> Wire.InitializeResult {
        let session = URLSession(configuration: .default)
        let task = session.webSocketTask(with: url)
        let fresh = lock.withLock { () -> Bool in
            guard live == nil, !everOpened else { return false }
            everOpened = true
            live = Live(task: task, session: session, notify: notifySink)
            return true
        }
        guard fresh else {
            session.invalidateAndCancel()
            throw KernelError.disconnected
        }
        task.resume()
        Task { [weak self] in await self?.receiveLoop(task: task) }
        let params = Wire.InitializeParams(
            clientInfo: clientInfo,
            protocolVersion: ruagentProtocolVersion,
            deviceToken: deviceToken,
            redeem: redeem
        )
        do {
            let result = try await request(
                method: "initialize",
                params: JSONValue(encoding: params),
                boundedOverride: redeem == nil)
            return try result.decode(Wire.InitializeResult.self)
        } catch {
            // A failed initialize leaves a half-open client; tear it down
            // fully so the caller's next attempt is a clean new client.
            teardown()
            throw error
        }
    }

    /// Send one request, await its matched reply. Registration and the
    /// liveness check share the lock — a request can never register on a
    /// dead socket, and a reply or failure only resumes the entry it
    /// actually removed. `boundedOverride` replaces the method-table
    /// decision where the CALLER knows better than the method name (the
    /// redeem initialize: the same method is bounded on reconnect but
    /// must outlast manual approval while pairing).
    public func request(method: String, params: JSONValue?) async throws -> JSONValue {
        try await request(method: method, params: params, boundedOverride: nil)
    }

    public func request(method: String, params: JSONValue?, deadlineNs: UInt64) async throws -> JSONValue {
        try await request(method: method, params: params, boundedOverride: nil, deadlineNs: deadlineNs)
    }

    public func request(method: String, params: JSONValue?,
                        boundedOverride: Bool?,
                        deadlineNs: UInt64? = nil) async throws -> JSONValue {
        try await withCheckedThrowingContinuation {
            (continuation: CheckedContinuation<JSONValue, Error>) in
            // An explicit per-request deadline implies boundedness —
            // otherwise the timeout task would never exist and the
            // caller's deadline silently meant nothing (Codex
            // reproduction: unpair hung past its 5s bound on a
            // half-open socket because pushUnregister is a write
            // method, not in the read table).
            let bounded = deadlineNs != nil || (boundedOverride ?? Self.bounded(method))
            let setup = lock.withLock { () -> (UInt64, URLSessionWebSocketTask)? in
                guard let live else { return nil }
                nextId += 1
                let id = nextId
                let deadline: Task<Void, Never>? = bounded ? Task { [weak self] in
                    try? await Task.sleep(nanoseconds: deadlineNs ?? self?.effectiveDeadlineNs ?? KernelClient.requestDeadlineNs)
                    guard !Task.isCancelled, let self else { return }
                    // Atomic single removal: whoever takes the entry
                    // resumes it — reply, timeout and teardown can never
                    // double-resume.
                    let entry = self.lock.withLock { self.pending.removeValue(forKey: id) }
                    entry?.continuation.resume(throwing: KernelError.timedOut)
                } : nil
                pending[id] = PendingEntry(continuation: continuation, deadline: deadline)
                return (id, live.task)
            }
            guard let (id, task) = setup else {
                continuation.resume(throwing: KernelError.disconnected)
                return
            }
            var object: [String: JSONValue] = [
                "jsonrpc": .string("2.0"),
                "id": .number(Double(id)),
                "method": .string(method),
            ]
            if let params { object["params"] = params }
            do {
                let text = try JSONValue.object(object).serialized()
                task.send(.string(text)) { [weak self] error in
                    guard error != nil, let self else { return }
                    // Only resume when the entry was still ours — a reply
                    // may have raced ahead and already resumed it.
                    let entry = self.lock.withLock { self.pending.removeValue(forKey: id) }
                    entry?.deadline?.cancel()
                    entry?.continuation.resume(throwing: KernelError.disconnected)
                }
            } catch {
                // Encoding failed or the socket was already dead: pull
                // the registration out; resume only if the entry was
                // still ours (teardown may have beaten us to it).
                let ours = lock.withLock { pending.removeValue(forKey: id) }
                ours?.deadline?.cancel()
                ours?.continuation.resume(throwing: error)
            }
        }
    }

    /// Whether the socket is believed live (cheap, for foreground checks).
    public var isAlive: Bool { lock.withLock { live != nil } }

    public func probeLiveness() async -> Bool {
        await sendPing()
    }

    /// One bounded WebSocket-level ping: the continuation resumes when
    /// the protocol pong returns (URLSession completes the handler) or
    /// the bounded deadline fails it. Half-open sockets fail the
    /// deadline — the caller tears the connection down rather than
    /// trusting `isAlive` (plan §5.2; pong behavior verified over the
    /// private loopback driver before any reliance).
    public func sendPing(deadlineNs: UInt64 = 10_000_000_000) async -> Bool {
        guard let task = lock.withLock({ live?.task }) else { return false }
        return await withTaskGroup(of: Bool.self) { group in
            group.addTask {
                await withCheckedContinuation { continuation in
                    task.sendPing { error in
                        continuation.resume(returning: error == nil)
                    }
                }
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

    /// Detach: the server keeps the session; in-flight commands become
    /// 结果未知, never retried. Idempotent.
    public func detach() {
        teardown()
    }

    /// Atomically take everything of this connection and close it —
    /// pending entries, socket, session, stream — in one lock section,
    /// so a teardown can never interleave a new registration.
    private func teardown() {
        let taken = lock.withLock { () -> (Live?, [PendingEntry]) in
            // The tail fragment flushes while the stream is still open
            // and inside the same atomic section — never lost, never
            // reordered behind events of the dying socket.
            flushDeltaLocked()
            let live = self.live
            self.live = nil
            let entries = Array(pending.values)
            pending.removeAll()
            return (live, entries)
        }
        for entry in taken.1 {
            entry.deadline?.cancel()
            entry.continuation.resume(throwing: KernelError.disconnected)
        }
        taken.0?.task.cancel(with: .normalClosure, reason: nil)
        taken.0?.session.invalidateAndCancel()
        taken.0?.notify.finish()
    }

    private func receiveLoop(task: URLSessionWebSocketTask) async {
        while true {
            do {
                let message = try await task.receive()
                switch message {
                case let .string(text): handle(text)
                case let .data(data):
                    if let text = String(data: data, encoding: .utf8) {
                        handle(text)
                    }
                @unknown default: break
                }
            } catch {
                break
            }
        }
        teardown()
    }

    /// The pure merge machine — all state transitions happen inside the
    /// client lock, so emission order is exact (see `handle`).
    private var coalescer = DeltaCoalescer()

    /// Must be called with `lock` held: emit a frame inline so ordering
    /// relative to the merge state is exact. `yield` itself is cheap
    /// (an AsyncStream continuation append), never blocking.
    private func emitLocked(_ note: Notification) {
        live?.notify.yield(note)
    }

    /// Take and emit the buffered coalesced frame INSIDE the lock: the
    /// emission and the state mutation are one atomic step, so no other
    /// thread can emit a later event ahead of these fragments.
    private func flushDeltaLocked() {
        guard let frame = coalescer.flush() else { return }
        emitLocked(.sessionEvent(frame))
    }

    private func handle(_ text: String) {
        guard let data = text.data(using: .utf8),
              let value = try? JSONDecoder().decode(JSONValue.self, from: data),
              case let .object(object) = value
        else { return }
        if let id = object["id"]?.number.map(UInt64.init),
           let entry = lock.withLock({ pending.removeValue(forKey: id) }) {
            entry.deadline?.cancel()
            let continuation = entry.continuation
            if let error = object["error"],
               let body = try? error.decode(Wire.RpcErrorBody.self) {
                continuation.resume(
                    throwing: KernelError.rpc(
                        code: body.code,
                        message: body.message,
                        data: body.data
                    )
                )
            } else if let result = object["result"] {
                continuation.resume(returning: result)
            } else {
                continuation.resume(throwing: KernelError.invalidResponse)
            }
            return
        }
        // Notification: `{method, params}`.
        guard let method = object["method"]?.string else { return }
        let params = object["params"]
        let note: Notification?
        switch method {
        case "session/event":
            note = (try? params?.decode(Wire.SessionEventNotification.self))
                .map(Notification.sessionEvent)
        case "session/lagged":
            note = (try? params?.decode(Wire.SessionLagged.self)).map(Notification.lagged)
        case "catalog/changed":
            note = (try? params?.decode(Wire.CatalogChanged.self))
                .map(Notification.catalogChanged)
        case "notify/event":
            note = (try? params?.decode(Wire.Notice.self))
                .map(Notification.notifyEvent)
        default:
            note = .other(method, params)
        }
        guard let note else { return }
        if case let .sessionEvent(event) = note {
            // Everything — merge decision, flush of the previous frame,
            // emission — inside one critical section: frames of
            // different streams can interleave, but fragments of ONE
            // stream can never be overtaken by a later event of the
            // same stream.
            let outcome: (emitted: [Wire.SessionEventNotification], merged: Bool) = lock.withLock {
                let result = coalescer.ingest(event)
                for frame in result.emitted {
                    emitLocked(.sessionEvent(frame))
                }
                return result
            }
            if outcome.merged { return }
            guard let key = DeltaCoalescer.deltaKey(event) else { return }
            let keyForTimer = key.mergeKey
            // A silent tail must not wait for the next event: the flush
            // timer emits only if the SAME frame is still pending — its
            // emission is the same atomic flush, so ordering is
            // identical no matter who wins the race.
            let epochAtQueue = event.epoch
            Task { [weak self] in
                try? await Task.sleep(nanoseconds: 30_000_000)
                guard let self else { return }
                self.lock.withLock {
                    if self.coalescer.pendingIs(mergeKey: keyForTimer, epoch: epochAtQueue) {
                        self.flushDeltaLocked()
                    }
                }
            }
            return
        }
        lock.withLock { emitLocked(note) }
    }
}

private extension NSLock {
    func withLock<T>(_ body: () throws -> T) rethrows -> T {
        lock()
        defer { unlock() }
        return try body()
    }
}

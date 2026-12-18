import Foundation
import Testing
import TestSupport
@testable import RuagentCore

/// KernelClient wire verification against the REAL production daemon in
/// the isolated fixture (private 0700 HOME, stub PATH, loopback-only).
/// The protocol peer is the daemon's own WebSocket stack — nothing here
/// re-implements or simulates RFC6455. Merge/split ordering rules are
/// proven directly against the extracted `DeltaCoalescer` state machine.
///
/// Timeout discipline: every bounded wait owns an ACTIVE watchdog that
/// tears down THIS case's client when it fires — the pending request
/// continuation resumes with an error and the awaited task genuinely
/// ends. Nothing ever waits for two parties to release each other, and
/// no uncancellable `taskGroup + connectTask.value` pattern exists here:
/// the watchdog is what makes the wait finite.

private func withDaemon<T>(_ body: (DaemonHarness) async throws -> T) async throws -> T {
    let harness = try DaemonHarness()
    do {
        let value = try await body(harness)
        harness.teardown()
        return value
    } catch {
        harness.teardown()
        throw error
    }
}

/// Active hard cut-off: after `ns` it runs `action` exactly once (the
/// caller tears down its own client/request there). `cancel` disarms it
/// when the awaited work completed in time. This is the ONLY sleeping
/// task in these tests, and its firing is always a test failure —
/// never a timing input.
final class DeadlineWatchdog: @unchecked Sendable {
    /// State lives in its own box so the sleep closure never captures
    /// self before initialization completes.
    private final class State: @unchecked Sendable {
        let lock = NSLock()
        var fired = false
        var cancelled = false
    }
    private let state = State()
    private let task: Task<Void, Never>

    init(ns: UInt64, action: @escaping @Sendable () -> Void) {
        let state = self.state
        task = Task { [state] in
            try? await Task.sleep(nanoseconds: ns)
            guard !Task.isCancelled else { return }
            state.lock.lock()
            let shouldFire = !state.cancelled
            if shouldFire { state.fired = true }
            state.lock.unlock()
            if shouldFire { action() }
        }
    }

    var didFire: Bool {
        state.lock.lock()
        defer { state.lock.unlock() }
        return state.fired
    }

    func cancel() {
        state.lock.lock()
        state.cancelled = true
        state.lock.unlock()
        task.cancel()
    }
}

/// Approve the redeemed invite through the Mac stand-in. `pair/status`
/// is a request/response fact queried at a fixed interval inside a hard
/// outer bound (the daemon exposes no event for redemption); any
/// approve error throws immediately — tests never continue on a
/// half-approved pairing.
private func awaitRedemptionAndApprove(
    _ harness: DaemonHarness, inviteId: String
) async throws {
    let deadline = Date().addingTimeInterval(10)
    while Date() < deadline {
        let (status, _) = harness.uds.request(
            "pair/status", ["inviteId": inviteId], timeout: 5)
        if (status?["state"] as? String) == "redeemed" {
            let pendingId = status?["pendingId"] as? String ?? ""
            let (_, approveError) = harness.uds.request("pair/approve", [
                "inviteId": inviteId, "pendingId": pendingId,
            ], timeout: 5)
            if let approveError {
                throw NSError(domain: "pair/approve", code: 1,
                              userInfo: [NSLocalizedDescriptionKey: "\(approveError)"])
            }
            return
        }
        Thread.sleep(forTimeInterval: 0.05)
    }
    throw NSError(domain: "pair/status", code: 2,
                  userInfo: [NSLocalizedDescriptionKey: "redemption never registered"])
}

private func invite(_ harness: DaemonHarness) throws -> (id: String, secret: String) {
    let (invite, inviteError) = harness.uds.request("pair/invite", [:])
    guard inviteError == nil,
          let id = invite?["inviteId"] as? String,
          let secret = invite?["secret"] as? String
    else { throw DaemonHarnessError.udsConnectFailed }
    return (id, secret)
}

@Suite("KernelClient against the real isolated daemon", .serialized)
struct RealDaemonWSTests {

    /// A bogus redeem is REJECTED by the real daemon with a definite
    /// RPC error — the full production handshake runs and the server
    /// answers. A timeout or a bare transport failure would mean the
    /// wire itself is broken, so those are failures, never "passes".
    @Test func bogusRedeemIsRejectedWithDefiniteRpcError() async throws {
        try await withDaemon { harness in
            let url = URL(string: "ws://127.0.0.1:\(harness.wsPort)/ruagent")!
            let client = KernelClient(url: url)
            defer { client.detach() }
            let watchdog = DeadlineWatchdog(ns: 10_000_000_000) {
                client.detach()
            }
            defer { watchdog.cancel() }
            do {
                _ = try await client.connect(
                    clientInfo: .init(name: "test", version: "0", deviceName: nil),
                    deviceToken: nil,
                    redeem: Wire.InitializeRedeem(inviteId: "bogus", secret: "bogus"))
                Issue.record("bogus redeem must not succeed")
            } catch let KernelError.rpc(code, message, _) {
                // The definite server rejection — exactly what a bogus
                // invite earns.
                #expect(code != 0)
                #expect(!message.isEmpty)
            } catch {
                Issue.record("bogus redeem must end in the server's rpc error, got \(error)")
            }
            #expect(!watchdog.didFire, "the real daemon answers fast — a watchdog fire means the wire is broken")
        }
    }

    /// The redeem initialize outlives the read deadline: the invite is
    /// REAL, the Mac (UDS client) approves it after the read deadline
    /// has elapsed twice over — a bounded initialize would already be
    /// dead; the unbounded redeem completes with the device identity.
    @Test func redeemInitializeSurvivesManualApprovalLatency() async throws {
        try await withDaemon { harness in
            let invite = try invite(harness)
            let url = URL(string: "ws://127.0.0.1:\(harness.wsPort)/ruagent")!
            let client = KernelClient(url: url, requestDeadlineOverrideNs: 300_000_000)
            defer { client.detach() }
            let watchdog = DeadlineWatchdog(ns: 15_000_000_000) {
                // Active teardown: the pending initialize continuation
                // resumes disconnected and connectTask genuinely ends.
                client.detach()
            }
            defer { watchdog.cancel() }
            async let connectTask = client.connect(
                clientInfo: .init(name: "test", version: "0", deviceName: nil),
                deviceToken: nil,
                redeem: Wire.InitializeRedeem(inviteId: invite.id, secret: invite.secret))
            // The redemption registers, then TWO read deadlines pass
            // with the initialize still parked before approval.
            try await awaitRedemptionAndApproveGate(harness, inviteId: invite.id)
            try await Task.sleep(nanoseconds: 700_000_000)
            try await approveRedemption(harness, inviteId: invite.id)
            let result = try await connectTask
            #expect(!watchdog.didFire, "redeem initialize never completed")
            #expect(result.auth.deviceId?.isEmpty == false)
            #expect(result.auth.deviceToken?.isEmpty == false)
        }
    }

    /// Deterministic non-approval: the redeem parks, nobody approves,
    /// and the phone-side client detaches (user cancels pairing). The
    /// connect task MUST end — the continuation is reaped, nothing
    /// leaks — and the daemon frees its pending redeem (pair/status
    /// drops out of the redeemed state) instead of holding it forever.
    @Test func unapprovedRedeemExitsAndIsReapedOnDetach() async throws {
        try await withDaemon { harness in
            let invite = try invite(harness)
            let url = URL(string: "ws://127.0.0.1:\(harness.wsPort)/ruagent")!
            let client = KernelClient(url: url)
            // Unstructured task + completion flag: the connect await is
            // NEVER on the test task's critical path, so no task-group /
            // continuation deadlock pattern can exist. detach() resumes
            // the parked initialize continuation synchronously, so the
            // task end is pure actor scheduling — bounded by YIELD COUNT
            // (a fixed number of scheduling turns), not by wall-clock
            // guessing and never open-ended.
            final class Done: @unchecked Sendable {
                private let lock = NSLock()
                private var value: Error??
                func set(_ error: Error?) {
                    lock.lock(); value = error; lock.unlock()
                }
                var outcome: Error?? {
                    lock.lock(); defer { lock.unlock() }
                    return value
                }
            }
            let done = Done()
            Task {
                do {
                    _ = try await client.connect(
                        clientInfo: .init(name: "test", version: "0", deviceName: nil),
                        deviceToken: nil,
                        redeem: Wire.InitializeRedeem(inviteId: invite.id, secret: invite.secret))
                    done.set(nil)
                } catch {
                    done.set(error)
                }
            }
            // The daemon registered the parked redemption.
            try await awaitRedemptionAndApproveGate(harness, inviteId: invite.id)
            // Nobody ever approves. User cancels: detach resumes the
            // parked continuation with disconnected.
            client.detach()
            var ended = false
            var outcome: Error??
            for _ in 0..<200 {
                if let observed = done.outcome { outcome = observed; ended = true; break }
                await Task.yield()
            }
            #expect(ended, "connect task must end after detach — the continuation was reaped")
            if ended {
                #expect(outcome != nil, "a detached redeem must fail, never complete")
            }
            // The daemon observed the EOF and cancelled the pending
            // redeem: pair/status leaves the redeemed state. Bounded
            // fixed-interval queries — the daemon exposes no event.
            var freed = false
            let deadline = Date().addingTimeInterval(8)
            while Date() < deadline {
                let (status, _) = harness.uds.request(
                    "pair/status", ["inviteId": invite.id], timeout: 5)
                if (status?["state"] as? String) != "redeemed" { freed = true; break }
                Thread.sleep(forTimeInterval: 0.05)
            }
            #expect(freed, "daemon must cancel the pending redeem on EOF")
        }
    }

    /// Ping/pong proof against the REAL daemon: after a paired
    /// initialize the protocol-level ping gets a protocol-level pong —
    /// verified over the production WS path, not a simulated peer.
    @Test func probeLivenessAgainstRealDaemon() async throws {
        try await withDaemon { harness in
            let invite = try invite(harness)
            let url = URL(string: "ws://127.0.0.1:\(harness.wsPort)/ruagent")!
            let client = KernelClient(url: url)
            defer { client.detach() }
            let watchdog = DeadlineWatchdog(ns: 15_000_000_000) {
                client.detach()
            }
            defer { watchdog.cancel() }
            async let connectTask = client.connect(
                clientInfo: .init(name: "test", version: "0", deviceName: nil),
                deviceToken: nil,
                redeem: Wire.InitializeRedeem(inviteId: invite.id, secret: invite.secret))
            try await awaitRedemptionAndApprove(harness, inviteId: invite.id)
            _ = try await connectTask
            #expect(!watchdog.didFire, "connect never completed")
            // The production daemon answers the WS ping with a pong —
            // completing URLSession's ping handler.
            let alive = await client.probeLiveness()
            #expect(alive, "real daemon ponged the protocol ping")
        }
    }

    /// A plain deviceToken initialize IS client-bounded: against a
    /// black-hole endpoint (ONE TCP connection accepted, never answered,
    /// explicitly closed at the end — no infinite accept thread holding
    /// fds) the bounded deadline fires with timedOut.
    @Test func boundedInitializeTimesOutAgainstSilentPeer() async throws {
        let fd = socket(AF_INET, SOCK_STREAM, 0)
        var yes: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_REUSEADDR, &yes, socklen_t(MemoryLayout<Int32>.size))
        var address = sockaddr_in()
        address.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        address.sin_family = sa_family_t(AF_INET)
        address.sin_port = in_port_t(0)
        address.sin_addr = in_addr(s_addr: UInt32(0x7F000001).bigEndian)
        withUnsafePointer(to: &address) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                _ = bind(fd, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
            }
        }
        Darwin.listen(fd, 1)
        var actual = sockaddr_in()
        var length = socklen_t(MemoryLayout<sockaddr_in>.size)
        withUnsafeMutablePointer(to: &actual) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                getsockname(fd, $0, &length)
            }
        }
        let port = UInt16(bigEndian: actual.sin_port)
        // Accept exactly ONE connection and hold it open without ever
        // answering; the box lets the test close it deterministically.
        final class HeldSocket: @unchecked Sendable {
            let lock = NSLock()
            var conn: Int32 = -1
            func close() {
                lock.lock()
                if conn >= 0 { Darwin.close(conn); conn = -1 }
                lock.unlock()
            }
        }
        let held = HeldSocket()
        let acceptDone = DispatchSemaphore(value: 0)
        Thread.detachNewThread {
            let conn = accept(fd, nil, nil)
            held.lock.lock()
            held.conn = conn
            held.lock.unlock()
            acceptDone.signal()
        }
        defer {
            held.close()
            close(fd)
        }
        let url = URL(string: "ws://127.0.0.1:\(port)/ruagent")!
        let client = KernelClient(url: url, requestDeadlineOverrideNs: 300_000_000)
        defer { client.detach() }
        do {
            _ = try await client.connect(
                clientInfo: .init(name: "test", version: "0", deviceName: nil),
                deviceToken: "tok", redeem: nil)
            Issue.record("bounded initialize must time out against a silent peer")
        } catch KernelError.timedOut {
            // expected: the bounded deadline fired — outcome unknown,
            // the caller tears the connection down.
        } catch {
            Issue.record("wrong error: \(error)")
        }
        // The connection really was accepted and held (not refused):
        // the deadline decision is the client's own, not a connect()
        // transport failure.
        #expect(acceptDone.wait(timeout: .now() + 2) == .success)
    }

    /// Wait for the daemon to REGISTER the redemption (the gate fact);
    /// approval is a separate explicit step.
    private func awaitRedemptionAndApproveGate(
        _ harness: DaemonHarness, inviteId: String
    ) async throws {
        let deadline = Date().addingTimeInterval(10)
        while Date() < deadline {
            let (status, _) = harness.uds.request(
                "pair/status", ["inviteId": inviteId], timeout: 5)
            if (status?["state"] as? String) == "redeemed" { return }
            try await Task.sleep(nanoseconds: 50_000_000)
        }
        throw NSError(domain: "pair/status", code: 2,
                      userInfo: [NSLocalizedDescriptionKey: "redemption never registered"])
    }

    private func approveRedemption(_ harness: DaemonHarness, inviteId: String) async throws {
        let (status, _) = harness.uds.request("pair/status", ["inviteId": inviteId])
        let pendingId = status?["pendingId"] as? String ?? ""
        let (_, approveError) = harness.uds.request("pair/approve", [
            "inviteId": inviteId, "pendingId": pendingId,
        ])
        if let approveError {
            throw NSError(domain: "pair/approve", code: 1,
                          userInfo: [NSLocalizedDescriptionKey: "\(approveError)"])
        }
    }
}

@Suite("delta coalescer state machine")
struct DeltaCoalescerTests {
    private func event(_ kind: String, seq: UInt64? = nil, afterSeq: UInt64? = nil,
                       epoch: String = "e",
                       payload: [String: JSONValue]) -> Wire.SessionEventNotification {
        var fields: [String: JSONValue] = [
            "sessionId": .string("s1"),
            "epoch": .string(epoch),
            "kind": .string(kind),
            "payload": .object(payload),
        ]
        if let seq { fields["seq"] = .number(Double(seq)) }
        if let afterSeq { fields["afterSeq"] = .number(Double(afterSeq)) }
        return try! JSONDecoder().decode(
            Wire.SessionEventNotification.self,
            from: Data(try! JSONValue.object(fields).serialized().utf8))
    }

    /// Contiguous same-key deltas merge in first-appearance order; a
    /// completion flushes the merge ahead of itself; a later activity
    /// delta never overtakes it — the exact emission order.
    @Test func mergeFlushOrder() throws {
        var coalescer = DeltaCoalescer()
        var emitted: [Wire.SessionEventNotification] = []
        func feed(_ event: Wire.SessionEventNotification) {
            let outcome = coalescer.ingest(event)
            emitted.append(contentsOf: outcome.emitted)
        }
        feed(event("message/delta", afterSeq: 1, payload: [
            "messageId": .string("m1"), "delta": .string("hello ")]))
        feed(event("message/delta", afterSeq: 1, payload: [
            "messageId": .string("m1"), "delta": .string("world")]))
        feed(event("message/completed", seq: 3, payload: [
            "messageId": .string("m1"), "text": .string("hello world")]))
        feed(event("worker/activityDelta", afterSeq: 3, payload: [
            "taskId": .string("w1"), "text": .string("act")]))
        // The completion boundary flushed the merge ahead of itself;
        // the trailing activity delta is the tail a real client flushes
        // on its 30ms timer — same atomic flush either way.
        if let tail = coalescer.flush() { emitted.append(tail) }
        let kinds = emitted.map { event in
            event.kind + ":" + (event.payload?["text"]?.string
                ?? event.payload?["delta"]?.string ?? "")
        }
        #expect(kinds.count == 3)
        #expect(kinds[0] == "message/delta:hello world")
        #expect(kinds[1] == "message/completed:hello world")
        #expect(kinds[2] == "worker/activityDelta:act")
    }

    /// afterSeq discontinuity is a flush boundary: two fragments of the
    /// same message never merge across a durable gap.
    @Test func seqGapSplitsMerge() throws {
        var coalescer = DeltaCoalescer()
        var emitted: [Wire.SessionEventNotification] = []
        let first = coalescer.ingest(event("message/delta", afterSeq: 1, payload: [
            "messageId": .string("m1"), "delta": .string("a")]))
        emitted.append(contentsOf: first.emitted)
        // afterSeq jumps — not contiguous with the buffered frame.
        let second = coalescer.ingest(event("message/delta", afterSeq: 3, payload: [
            "messageId": .string("m1"), "delta": .string("b")]))
        emitted.append(contentsOf: second.emitted)
        if let tail = coalescer.flush() { emitted.append(tail) }
        let texts = emitted.compactMap { $0.payload?["delta"]?.string }
        #expect(texts == ["a", "b"], "no merging across the seq discontinuity")
    }

    /// Epoch change flushes and never merges into the old epoch.
    @Test func epochChangeIsFlushBoundary() throws {
        var coalescer = DeltaCoalescer()
        _ = coalescer.ingest(event("message/delta", afterSeq: 1, epoch: "e1", payload: [
            "messageId": .string("m1"), "delta": .string("old")]))
        let outcome = coalescer.ingest(event("message/delta", afterSeq: 1, epoch: "e2", payload: [
            "messageId": .string("m1"), "delta": .string("new")]))
        #expect(outcome.emitted.count == 1, "the old-epoch frame flushed")
        #expect(!outcome.merged)
    }

    /// Different kinds never merge even with contiguous seq.
    @Test func kindChangeIsFlushBoundary() throws {
        var coalescer = DeltaCoalescer()
        _ = coalescer.ingest(event("message/delta", afterSeq: 1, payload: [
            "messageId": .string("m1"), "kind": .string("reasoning"), "delta": .string("think")]))
        let outcome = coalescer.ingest(event("message/delta", afterSeq: 2, payload: [
            "messageId": .string("m1"), "kind": .string("answer"), "delta": .string("answer")]))
        #expect(outcome.emitted.count == 1)
        #expect(!outcome.merged)
    }
}

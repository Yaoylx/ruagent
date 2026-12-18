import Foundation
import Testing
@testable import RuagentCore

/// Minimal in-memory ServerConnection for the typed `worker/rows`
/// entry: every request is recorded verbatim (method + exact params)
/// and answered by the test-installed handler. No gates, no harness —
/// the entry under test is a pure request/validation mapping, so the
/// fake only needs to be a faithful endpoint.
private final class RowsConnection: ServerConnection, @unchecked Sendable {
    struct Recorded {
        var method: String
        var params: JSONValue?
    }

    private let lock = NSLock()
    private var sent: [Recorded] = []
    var handler: (String, JSONValue?) throws -> JSONValue = { method, _ in
        throw KernelError.rpc(code: -32601, message: "no route \(method)", data: nil)
    }

    let notifications: AsyncStream<KernelClient.Notification> = AsyncStream { _ in }
    var isAlive: Bool { true }

    func connect(clientInfo: Wire.ClientInfo,
                 deviceToken: String?,
                 redeem: Wire.InitializeRedeem?) async throws -> Wire.InitializeResult {
        throw KernelError.disconnected
    }

    func request(method: String, params: JSONValue?) async throws -> JSONValue {
        withLock { sent.append(Recorded(method: method, params: params)) }
        return try handler(method, params)
    }

    func detach() {}

    func recorded() -> [Recorded] {
        withLock { sent }
    }

    private func withLock<T>(_ body: () -> T) -> T {
        lock.lock()
        defer { lock.unlock() }
        return body()
    }
}

@Suite("worker rows core entry")
struct WorkerRowsEntryTests {

    private func lightRow(_ taskId: String, status: String = "running") -> JSONValue {
        .object([
            "taskId": .string(taskId),
            "status": .string(status),
            "createdAtMs": .number(1_764_000_001_000),
            "updatedAtMs": .number(1_764_000_002_000),
            "promptPreview": .string("preview"),
        ])
    }

    /// The exact request shape the phone puts on the wire: the real
    /// `worker/rows` method, exact camelCase params, dedupe by first
    /// occurrence, empty input answered without any traffic, and a
    /// legitimate subset (missing ids absent) returned as rows.
    @Test func sendsExactParamsDedupesAndReturnsSubset() async throws {
        let connection = RowsConnection()
        connection.handler = { _, params in
            guard let ids = params?["taskIds"]?.array?.compactMap(\.string) else {
                throw KernelError.invalidResponse
            }
            // The server answers only members: task-miss is absent.
            let rows = ids.filter { $0 != "task-miss" }.map { id -> JSONValue in
                .object([
                    "taskId": .string(id),
                    "profile": .string("worker-pi"),
                    "status": .string("completed"),
                    "createdAtMs": .number(1_764_000_000_000),
                    "updatedAtMs": .number(1_764_000_003_000),
                    "promptPreview": .string("p"),
                    "result": .string("done"),
                ])
            }
            return .array(rows)
        }

        // Empty input answers empty and NEVER reaches the wire.
        let empty = try await connection.workerRows(sessionId: "s1", taskIds: [])
        #expect(empty.isEmpty)
        #expect(connection.recorded().isEmpty, "zero ids must not send a request")

        // Duplicate ids collapse to their first occurrence, in order.
        let rows = try await connection.workerRows(
            sessionId: "s1",
            taskIds: ["task-a", "task-b", "task-a", "task-miss", "task-b"])
        let sent = connection.recorded()
        try #require(sent.count == 1)
        #expect(sent[0].method == "worker/rows")
        #expect(sent[0].params == .object([
            "sessionId": .string("s1"),
            "taskIds": .array(["task-a", "task-b", "task-miss"].map(JSONValue.string)),
        ]), "params must be exactly {sessionId, taskIds} deduped by first occurrence")

        // The miss is absent — a legitimate subset, not an error.
        try #require(rows.count == 2)
        #expect(rows[0].taskId == "task-a")
        #expect(rows[0].status == "completed")
        #expect(rows[0].result == "done")
        #expect(rows[0].createdAtMs == 1_764_000_000_000)
        #expect(rows[1].taskId == "task-b")
    }

    /// Input and reply validation: more than 50 unique ids fails the
    /// batch explicitly BEFORE the wire (the caller owns splitting, no
    /// tail is silently dropped); a duplicate or foreign reply row, or
    /// a row missing required fields, fails the WHOLE batch — no
    /// partial install, no dictionary crash.
    @Test func validationFailsOversizedDuplicateAndMalformedBatches() async throws {
        let connection = RowsConnection()

        // 51 unique ids: explicit failure, nothing sent.
        do {
            _ = try await connection.workerRows(
                sessionId: "s1", taskIds: (1...51).map { "task-\($0)" })
            Issue.record("51 unique ids must fail")
        } catch let error as WorkerRowsError {
            #expect(error == .tooManyIds(count: 51))
        }
        #expect(connection.recorded().isEmpty, "an oversized batch never reaches the wire")

        // Exactly 50 unique ids is legal and does reach the wire.
        connection.handler = { _, _ in .array([]) }
        _ = try await connection.workerRows(
            sessionId: "s1", taskIds: (1...50).map { "task-\($0)" })
        #expect(connection.recorded().count == 1, "50 unique ids are one legal batch")

        // Duplicate id in the reply fails the batch.
        connection.handler = { _, _ in
            .array([.object([
                "taskId": .string("task-a"), "status": .string("running"),
                "createdAtMs": .number(1), "updatedAtMs": .number(2),
                "promptPreview": .string("p"),
            ])] + [.object([
                "taskId": .string("task-a"), "status": .string("completed"),
                "createdAtMs": .number(3), "updatedAtMs": .number(4),
                "promptPreview": .string("q"),
            ])])
        }
        do {
            _ = try await connection.workerRows(sessionId: "s1", taskIds: ["task-a"])
            Issue.record("duplicate reply rows must fail the batch")
        } catch let error as WorkerRowsError {
            #expect(error == .invalidReply)
        }

        // Foreign id the batch never asked for fails the batch.
        connection.handler = { _, _ in
            .array([.object([
                "taskId": .string("task-foreign"), "status": .string("running"),
                "createdAtMs": .number(1), "updatedAtMs": .number(2),
                "promptPreview": .string("p"),
            ])])
        }
        do {
            _ = try await connection.workerRows(sessionId: "s1", taskIds: ["task-a"])
            Issue.record("foreign reply rows must fail the batch")
        } catch let error as WorkerRowsError {
            #expect(error == .invalidReply)
        }

        // A row missing required fields (no status/updatedAtMs) is
        // malformed — the whole batch fails, never a half-row.
        connection.handler = { _, _ in
            .array([.object([
                "taskId": .string("task-a"),
                "createdAtMs": .number(1),
                "promptPreview": .string("p"),
            ])])
        }
        do {
            _ = try await connection.workerRows(sessionId: "s1", taskIds: ["task-a"])
            Issue.record("a row missing required fields must fail the batch")
        } catch let error as WorkerRowsError {
            #expect(error == .invalidReply)
        }

        // A non-array reply shape is malformed too.
        connection.handler = { _, _ in .object(["rows": .array([])]) }
        do {
            _ = try await connection.workerRows(sessionId: "s1", taskIds: ["task-a"])
            Issue.record("a non-array reply must fail the batch")
        } catch let error as WorkerRowsError {
            #expect(error == .invalidReply)
        }
    }

    /// Ordinary business errors pass through unmodified — the typed
    /// entry never translates a server rejection into its own failure
    /// kind, so the caller's recovery (reconnect, re-verify, retry)
    /// decides on the original error.
    @Test func businessErrorPassesThroughUnmodified() async throws {
        let connection = RowsConnection()
        // The REAL decoding path of a server error frame: raw wire JSON
        // bytes → JSONValue → Wire.RpcErrorBody → KernelError.rpc, once
        // with data.taskId (the worker/rows batch failure shape) and
        // once without. Every field must pass through unmodified.
        for (wire, expectedTaskId) in [
            (#"{"code":-32000,"message":"task task-x: read failed","data":{"code":"KERNEL_ERROR","taskId":"task-x"}}"#,
             "task-x" as String?),
            (#"{"code":-32000,"message":"task task-x: read failed","data":{"code":"KERNEL_ERROR"}}"#,
             nil as String?),
        ] {
            let frame = try JSONDecoder().decode(JSONValue.self, from: Data(wire.utf8))
            let body = try frame.decode(Wire.RpcErrorBody.self)
            connection.handler = { _, _ in
                throw KernelError.rpc(code: body.code, message: body.message, data: body.data)
            }
            do {
                _ = try await connection.workerRows(sessionId: "s1", taskIds: ["task-x"])
                Issue.record("the rpc error must surface")
            } catch let error as KernelError {
                guard case let .rpc(code, message, data) = error else {
                    Issue.record("expected .rpc, got \(error)")
                    return
                }
                #expect(code == -32000)
                #expect(message == "task task-x: read failed")
                let payload = try #require(data, "the rpc error must carry its data")
                #expect(payload.code == .kernelError)
                #expect(payload.taskId == expectedTaskId)
            } catch {
                Issue.record("expected KernelError, got \(error)")
            }
        }

        // And a disconnect passes through as itself.
        connection.handler = { _, _ in throw KernelError.disconnected }
        do {
            _ = try await connection.workerRows(sessionId: "s1", taskIds: ["task-x"])
            Issue.record("disconnected must surface")
        } catch let error as KernelError {
            guard case .disconnected = error else {
                Issue.record("expected .disconnected, got \(error)")
                return
            }
        }
    }
}

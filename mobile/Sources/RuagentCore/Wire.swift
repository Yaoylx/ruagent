import Foundation


/// Dynamic keyed container for internally-tagged wire enums.
struct AnyKey: CodingKey {
    var stringValue: String
    var intValue: Int?
    init(stringValue: String) { self.stringValue = stringValue }
    init?(intValue: Int) { return nil }
    init(_ key: String) { self.stringValue = key }
}

extension KeyedDecodingContainer where Key == AnyKey {
    func req<T: Decodable>(_ key: String, _ type: T.Type = T.self) throws -> T {
        try decode(T.self, forKey: AnyKey(key))
    }
    func opt<T: Decodable>(_ key: String, _ type: T.Type = T.self) throws -> T? {
        try decodeIfPresent(T.self, forKey: AnyKey(key))
    }
}

/// Wire types mirroring `src/protocol/` (camelCase JSON).
/// Every modeled type was cross-checked against the Rust definitions —
/// the tagged-union encoding of `HostStatus`, `SessionOwner`, `AuthScope`,
/// `WorkerAnswer`, `TodoWhen`, `WorkerActivityEntry`, `HistoryRow` is
/// `{<tag>:<variant>, ...fields}` (serde internally-tagged), NOT plain
/// strings.
public enum Wire {

    // MARK: initialize / auth

    public struct ClientInfo: Codable, Sendable {
        public var name: String
        public var version: String
        public var deviceName: String?
        public init(name: String, version: String, deviceName: String? = nil) {
            self.name = name
            self.version = version
            self.deviceName = deviceName
        }
    }

    public struct InitializeRedeem: Codable, Sendable {
        public var inviteId: String
        public var secret: String
        public init(inviteId: String, secret: String) {
            self.inviteId = inviteId
            self.secret = secret
        }
    }

    public struct InitializeParams: Codable, Sendable {
        public var clientInfo: ClientInfo
        public var protocolVersion: UInt32
        public var deviceToken: String?
        public var redeem: InitializeRedeem?
    }

    /// `AuthScope` tagged union `{kind:"local"}` |
    /// `{kind:"remote",grantedProjectKeys:[…]}`.
    public enum AuthScope: Codable, Sendable, Equatable {
        case local
        case remote(grantedProjectKeys: [String])

        public init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: AnyKey.self)
            switch try c.req("kind", String.self) {
            case "local": self = .local
            case "remote":
                self = .remote(grantedProjectKeys: try c.req("grantedProjectKeys", [String].self))
            case let other:
                throw DecodingError.dataCorrupted(.init(
                    codingPath: [], debugDescription: "unknown auth scope \(other)"))
            }
        }

        public func encode(to encoder: Encoder) throws {
            var c = encoder.container(keyedBy: AnyKey.self)
            switch self {
            case .local:
                try c.encode("local", forKey: AnyKey("kind"))
            case let .remote(keys):
                try c.encode("remote", forKey: AnyKey("kind"))
                try c.encode(keys, forKey: AnyKey("grantedProjectKeys"))
            }
        }
    }

    public struct AuthInfo: Codable, Sendable {
        public var deviceId: String?
        public var deviceToken: String?
        public var scope: AuthScope
        public var serverRole: String
    }

    public struct InitializeResult: Codable, Sendable {
        public var protocolVersion: UInt32
        public var kernelVersion: String
        /// Remote projection never includes pid.
        public var pid: UInt32?
        public var auth: AuthInfo
    }

    // MARK: catalog

    public struct ProjectSummary: Codable, Sendable {
        public var key: String
        /// Remote projection omits absolute roots.
        public var root: String?
        public var isGit: Bool?
        public var displayName: String
        public var sessionCount: UInt32
        public var lastUpdated: String
    }

    /// `SessionOwner` tagged union; the remote projection never leaks
    /// pid/hostname (`HeldByOther` for both).
    public enum SessionOwner: Codable, Sendable, Hashable {
        case none
        case thisServer
        case process(pid: UInt32)
        case heldByOther
        case stale(pid: UInt32?)
        case otherHost(hostname: String)

        public init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: AnyKey.self)
            switch try c.req("kind", String.self) {
            case "none": self = .none
            case "thisServer": self = .thisServer
            case "process": self = .process(pid: try c.req("pid", UInt32.self))
            case "heldByOther": self = .heldByOther
            case "stale": self = .stale(pid: try c.opt("pid", UInt32.self))
            case "otherHost":
                self = .otherHost(hostname: try c.req("hostname", String.self))
            case let other:
                throw DecodingError.dataCorrupted(.init(
                    codingPath: [], debugDescription: "unknown owner \(other)"))
            }
        }

        public func encode(to encoder: Encoder) throws {
            var c = encoder.container(keyedBy: AnyKey.self)
            switch self {
            case .none: try c.encode("none", forKey: AnyKey("kind"))
            case .thisServer: try c.encode("thisServer", forKey: AnyKey("kind"))
            case let .process(pid):
                try c.encode("process", forKey: AnyKey("kind"))
                try c.encode(pid, forKey: AnyKey("pid"))
            case .heldByOther: try c.encode("heldByOther", forKey: AnyKey("kind"))
            case let .stale(pid):
                try c.encode("stale", forKey: AnyKey("kind"))
                try c.encodeIfPresent(pid, forKey: AnyKey("pid"))
            case let .otherHost(hostname):
                try c.encode("otherHost", forKey: AnyKey("kind"))
                try c.encode(hostname, forKey: AnyKey("hostname"))
            }
        }
    }

    public enum SessionStatus: String, Codable, Sendable {
        case active, stopped, archived
    }

    public struct SessionSummary: Codable, Sendable, Hashable {
        public var id: String
        public var title: String
        public var status: SessionStatus
        public var updatedAt: String
        public var model: String
        public var tags: [String]
        public var owner: SessionOwner
        /// Present for isolated sessions: the branch only —
        /// remote projection never carries the host path. Optional so
        /// older daemons decode fine.
        public var isolation: SessionIsolation?

        public init(id: String, title: String, status: SessionStatus,
                    updatedAt: String, model: String, tags: [String],
                    owner: SessionOwner, isolation: SessionIsolation?) {
            self.id = id
            self.title = title
            self.status = status
            self.updatedAt = updatedAt
            self.model = model
            self.tags = tags
            self.owner = owner
            self.isolation = isolation
        }
    }

    public struct SessionIsolation: Codable, Sendable, Hashable {
        public var branch: String
    }


    public struct SessionListParams: Codable, Sendable {
        public var projectKey: String
        public var includeArchived: Bool?
        /// Targeted rows (protocol 7, ≤ 50): only these sessions are
        /// answered, in the request order of first occurrences; ids
        /// whose directory is gone are absent. Archived sessions follow
        /// the same includeArchived filter as session/window: excluded
        /// unless explicitly true. nil: the unchanged full listing.
        public var sessionIds: [String]?
        public init(projectKey: String, includeArchived: Bool? = nil,
                    sessionIds: [String]? = nil) {
            self.projectKey = projectKey
            self.includeArchived = includeArchived
            self.sessionIds = sessionIds
        }
    }

    /// `session/window` (protocol 7): `rows` is the count of leading rows
    /// the same reply carries (0–50); `rows: 0` is the pure id check.
    public struct SessionWindowParams: Codable, Sendable {
        public var projectKey: String
        public var includeArchived: Bool?
        public var rows: UInt32
        public init(projectKey: String, rows: UInt32, includeArchived: Bool? = nil) {
            self.projectKey = projectKey
            self.rows = rows
            self.includeArchived = includeArchived
        }
    }

    /// `session/window` answer: `ids` is the complete ordering
    /// (updatedAt desc, id desc); `rows` the first-batch summaries.
    public struct SessionWindowResult: Codable, Sendable {
        public var ids: [String]
        public var rows: [SessionSummary]
    }

    /// `kernel/status` row: the reconnect refresh answer (plan §7.2).
    public struct KernelSessionStatus: Codable, Sendable {
        public var sessionId: String
        public var projectKey: String
        public var turnRunning: Bool
        public var activeWorkers: [String]
        public var pendingQuestions: UInt32
    }

    /// `session/create` params. Remote sends `projectKey` + `prompt` +
    /// optional `model`; `cwd`/`overrides` are Local-only.
    public struct DraftModelSelection: Codable, Sendable {
        public var providerId: String
        public var modelId: String
        /// `nil` sends no effort (provider default), not the registry's
        /// `defaultEffort`.
        public var effort: String?
        public init(providerId: String, modelId: String, effort: String? = nil) {
            self.providerId = providerId
            self.modelId = modelId
            self.effort = effort
        }
    }

    public struct SessionCreateParams: Codable, Sendable {
        public var cwd: String?
        public var projectKey: String?
        public var prompt: String
        public var model: DraftModelSelection?
        public var overrides: JSONValue?
        public init(projectKey: String, prompt: String,
                    model: DraftModelSelection? = nil) {
            self.cwd = nil
            self.projectKey = projectKey
            self.prompt = prompt
            self.model = model
            self.overrides = nil
        }
    }

    public struct SessionCreateResult: Codable, Sendable {
        public var sessionId: String
        public var projectKey: String
        public var turnId: String
        public var snapshot: Snapshot
    }

    public struct SessionOpenParams: Codable, Sendable {
        public var projectKey: String
        public var sessionId: String
        public var overrides: JSONValue?
        public init(projectKey: String, sessionId: String) {
            self.projectKey = projectKey
            self.sessionId = sessionId
            self.overrides = nil
        }
    }

    public struct SessionIdParams: Codable, Sendable {
        public var sessionId: String
        public init(sessionId: String) { self.sessionId = sessionId }
    }

    public struct SessionIdResult: Codable, Sendable {
        public var sessionId: String
    }

    public struct TurnStartParams: Codable, Sendable {
        public var sessionId: String
        public var text: String
        public init(sessionId: String, text: String) {
            self.sessionId = sessionId
            self.text = text
        }
    }

    public struct TurnStartResult: Codable, Sendable {
        /// `<runId>:<turnId>`, as in every event of the turn.
        public var turnId: String
    }

    /// `turn/stop{sessionId,target}` — the phone only ever sends the
    /// `turnId` target (plan §4/§8.2: no adminOpId, no force). The wire
    /// shape is `{turnId}` inline (adjacent fields, not tagged).
    public struct StopTarget: Codable, Sendable, Equatable {
        public var turnId: String?
        public var adminOpId: String?
        public static func turn(_ id: String) -> StopTarget {
            StopTarget(turnId: id, adminOpId: nil)
        }
    }

    public struct TurnStopParams: Codable, Sendable {
        public var sessionId: String
        public var target: StopTarget
        public init(sessionId: String, target: StopTarget) {
            self.sessionId = sessionId
            self.target = target
        }
    }

    /// `project/config` (remote): project display name + model options
    /// for the new-session model picker. The same struct decodes
    /// `model/list` entries (turns.rs `model_options`), which carry the
    /// additional `current`/`efforts` fields — both optional here so
    /// the project/config shape keeps decoding unchanged.
    public struct ModelOption: Codable, Sendable {
        public var providerId: String
        public var modelId: String
        public var name: String
        public var contextWindow: UInt64?
        public var defaultEffort: String?
        /// `model/list` only: this option IS the session's live identity.
        public var current: Bool?
        /// `model/list` only: selectable efforts (`null` entries decode
        /// as nil — the UI does not offer effort switching).
        public var efforts: [String?]?
    }

    /// `model/switch` request/result (turns.rs ModelSwitchParams /
    /// ModelChangeResult). `confirmed` answers the server's
    /// CONFIRMATION_REQUIRED challenge — never sent pre-emptively.
    public struct ModelSwitchParams: Codable, Sendable {
        public var sessionId: String
        public var providerId: String
        public var modelId: String
        public var confirmed: Bool
        public init(sessionId: String, providerId: String, modelId: String,
                    confirmed: Bool) {
            self.sessionId = sessionId
            self.providerId = providerId
            self.modelId = modelId
            self.confirmed = confirmed
        }
    }

    public struct ModelChangeResult: Codable, Sendable {
        public var identity: ModelIdentity
    }

    /// `model/setEffort` request (turns.rs ModelSetEffortParams). The
    /// `effort` key is ALWAYS emitted — serde treats missing and null
    /// identically as None, but the explicit null keeps the wire
    /// intention unambiguous for proxies and logs (and costless here).
    public struct ModelSetEffortParams: Codable, Sendable {
        public var sessionId: String
        public var effort: String?
        public init(sessionId: String, effort: String?) {
            self.sessionId = sessionId
            self.effort = effort
        }

        private enum CodingKeys: String, CodingKey {
            case sessionId, effort
        }

        public func encode(to encoder: Encoder) throws {
            var container = encoder.container(keyedBy: CodingKeys.self)
            try container.encode(sessionId, forKey: .sessionId)
            // encodeIfPresent would drop nil — the reset semantics
            // would still reach the server (missing == null for serde),
            // but the explicit key is the honest shape of the request.
            try container.encode(effort, forKey: .effort)
        }
    }

    public struct RemoteProjectConfig: Codable, Sendable {
        public var projectKey: String
        public var displayName: String
        public var models: [ModelOption]
        public var defaultWorker: String?
        public var error: String?
    }

    public struct ProjectConfigParams: Codable, Sendable {
        public var projectKey: String
        public init(projectKey: String) { self.projectKey = projectKey }
    }

    // MARK: snapshot (attach result)

    public struct SessionInfo: Codable, Sendable {
        public var id: String
        public var title: String
        public var status: SessionStatus
        public var projectKey: String
        public var root: String?
        /// Isolated checkout facts (protocol 5): the remote projection
        /// keeps the branch and drops the path, so only the branch is
        /// modeled here.
        public var checkout: SessionIsolation?
    }

    public struct ModelIdentity: Codable, Sendable {
        public var providerId: String
        public var modelId: String
        public var effort: String?
    }

    /// `HostStatus` tagged union on `state`: `"running" | "closing" |
    /// "closed" | {"state":"failed","message":…}`.
    public enum HostStatus: Codable, Sendable, Equatable {
        case running
        case closing
        case closed
        case failed(message: String)

        public init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: AnyKey.self)
            switch try c.req("state", String.self) {
            case "running": self = .running
            case "closing": self = .closing
            case "closed": self = .closed
            case "failed": self = .failed(message: try c.req("message", String.self))
            case let other:
                throw DecodingError.dataCorrupted(.init(
                    codingPath: [], debugDescription: "unknown host status \(other)"))
            }
        }

        public func encode(to encoder: Encoder) throws {
            var c = encoder.container(keyedBy: AnyKey.self)
            switch self {
            case .running: try c.encode("running", forKey: AnyKey("state"))
            case .closing: try c.encode("closing", forKey: AnyKey("state"))
            case .closed: try c.encode("closed", forKey: AnyKey("state"))
            case let .failed(message):
                try c.encode("failed", forKey: AnyKey("state"))
                try c.encode(message, forKey: AnyKey("message"))
            }
        }
    }

    /// `MessageKind` wire values.
    public enum MessageKind: String, Codable, Sendable {
        case answer, reasoning, commentary, refusal
    }

    public struct PartialMessage: Codable, Sendable {
        public var messageId: String
        public var kind: MessageKind
        public var text: String
        /// `true` once `message/completed` landed for this id; absent on
        /// kernels before the in-place completion change.
        public var completed: Bool?
        /// The persisted message this completion is the display of;
        /// absent on kernels before the field — clients dedupe nothing.
        public var sourceMessageId: UInt64?
    }

    /// Snapshot copy of a retry wait: countdown facts only — the failed
    /// attempt's rows are already absent from `partialMessages`.
    public struct RetryState: Codable, Sendable, Equatable {
        public var attempt: UInt32
        public var maxAttempts: UInt32
        public var delayMs: UInt64
        /// Unix epoch ms of the next dispatch, for client-side countdowns.
        public var deadlineMs: UInt64
        public var reason: String
    }

    public struct ActiveTurn: Codable, Sendable {
        public var turnId: String
        public var text: String
        public var startedAtMs: UInt64
        public var step: UInt32?
        public var stopRequested: Bool
        public var partialMessages: [PartialMessage]
        /// `lastMessageId` when the turn was claimed: the turn's input is
        /// `beforeMessageId + 1`. Absent on kernels before the field.
        public var beforeMessageId: UInt64?
        /// The retry wait in effect at the snapshot, if any. Absent on
        /// kernels before the field.
        public var retry: RetryState?
    }

    public struct WorkerAddress: Codable, Sendable, Equatable, Hashable {
        public var taskId: String
        public var generation: String
        public init(taskId: String, generation: String) {
            self.taskId = taskId
            self.generation = generation
        }
    }

    public struct WorkerQuestion: Codable, Sendable, Equatable {
        public var requestId: String
        /// `session/request_permission`, `_pi/input`, `_ga/input`, …
        public var method: String
        public var title: String
        /// The backend's request as it sent it (options live in
        /// `details["options"]` for `session/request_permission`).
        public var details: JSONValue?
        public init(requestId: String, method: String, title: String,
                    details: JSONValue? = nil) {
            self.requestId = requestId
            self.method = method
            self.title = title
            self.details = details
        }
    }

    /// v8 `ToolStatus`: the five-value closed enum. `cancelled` is
    /// terminal — a cancelled call is a completed row, never a running
    /// one. Unknown strings fail decoding; no display fallback invents
    /// one.
    public enum ToolStatus: String, Codable, Sendable, Equatable {
        case pending
        case inProgress = "in_progress"
        case completed
        case failed
        case cancelled

        public var isTerminal: Bool {
            self == .completed || self == .failed || self == .cancelled
        }
    }

    public struct WorkerTool: Codable, Sendable, Equatable {
        public var id: String
        public var title: String
        /// v8 `ToolStatus`; decoding fails on unknown values.
        public var status: ToolStatus
        public var readOnly: Bool
    }

    /// `WorkerActivityEntry` tagged union on `kind`:
    /// `text | thinking | tool | notice`.
    public enum WorkerActivityEntry: Codable, Sendable, Equatable {
        case text(text: String)
        case thinking(text: String)
        case tool(tool: WorkerTool)
        case notice(text: String)

        public init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: AnyKey.self)
            switch try c.req("kind", String.self) {
            case "text": self = .text(text: try c.req("text", String.self))
            case "thinking": self = .thinking(text: try c.req("text", String.self))
            case "tool": self = .tool(tool: try c.req("tool", WorkerTool.self))
            case "notice": self = .notice(text: try c.req("text", String.self))
            case let other:
                throw DecodingError.dataCorrupted(.init(
                    codingPath: [], debugDescription: "unknown activity \(other)"))
            }
        }

        public func encode(to encoder: Encoder) throws {
            var c = encoder.container(keyedBy: AnyKey.self)
            switch self {
            case let .text(text):
                try c.encode("text", forKey: AnyKey("kind"))
                try c.encode(text, forKey: AnyKey("text"))
            case let .thinking(text):
                try c.encode("thinking", forKey: AnyKey("kind"))
                try c.encode(text, forKey: AnyKey("text"))
            case let .tool(tool):
                try c.encode("tool", forKey: AnyKey("kind"))
                try c.encode(tool, forKey: AnyKey("tool"))
            case let .notice(text):
                try c.encode("notice", forKey: AnyKey("kind"))
                try c.encode(text, forKey: AnyKey("text"))
            }
        }
    }

    /// v8 `WorkerPhase` tagged on `kind`: `queued`/`running`/`working`/
    /// `{kind:"finished",status}`/`error`. Waiting is DERIVED (open
    /// questions + nonterminal phase), never a wire value.
    public enum WorkerPhase: Codable, Sendable, Equatable {
        case queued
        case running
        case working
        case finished(status: WorkResultStatus)
        case error

        public init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: AnyKey.self)
            switch try c.req("kind", String.self) {
            case "queued": self = .queued
            case "running": self = .running
            case "working": self = .working
            case "finished":
                self = .finished(status: try c.req("status", WorkResultStatus.self))
            case "error": self = .error
            case let other:
                throw DecodingError.dataCorrupted(.init(
                    codingPath: [], debugDescription: "unknown worker phase \(other)"))
            }
        }

        public func encode(to encoder: Encoder) throws {
            var c = encoder.container(keyedBy: AnyKey.self)
            switch self {
            case .queued: try c.encode("queued", forKey: AnyKey("kind"))
            case .running: try c.encode("running", forKey: AnyKey("kind"))
            case .working: try c.encode("working", forKey: AnyKey("kind"))
            case let .finished(status):
                try c.encode("finished", forKey: AnyKey("kind"))
                try c.encode(status, forKey: AnyKey("status"))
            case .error: try c.encode("error", forKey: AnyKey("kind"))
            }
        }

        public var isTerminal: Bool {
            if case .finished = self { return true }
            return self == .error
        }
    }

    public struct WorkerView: Codable, Sendable {
        public var taskId: String
        public var address: WorkerAddress?
        public var phase: WorkerPhase
        public var activity: [WorkerActivityEntry]
        /// Daemon v7: the snapshot activity was cut to the host's ~64 KiB
        /// in-memory bound — earlier entries of this connection are not
        /// here. Absent on older daemons: truncation is UNKNOWN, never
        /// assumed either way.
        public var activityTruncated: Bool?
        public var pendingQuestions: [WorkerQuestion]
    }

    public enum TodoStatus: String, Codable, Sendable {
        case open, done, dropped
    }

    /// `TodoWhen` tagged union `{kind:"taskReturned",taskId}` |
    /// `{kind:"beforeDelivery"}`.
    public enum TodoWhen: Codable, Sendable, Equatable {
        case taskReturned(taskId: String)
        case beforeDelivery

        public init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: AnyKey.self)
            switch try c.req("kind", String.self) {
            case "taskReturned":
                self = .taskReturned(taskId: try c.req("taskId", String.self))
            case "beforeDelivery": self = .beforeDelivery
            case let other:
                throw DecodingError.dataCorrupted(.init(
                    codingPath: [], debugDescription: "unknown todo when \(other)"))
            }
        }

        public func encode(to encoder: Encoder) throws {
            var c = encoder.container(keyedBy: AnyKey.self)
            switch self {
            case let .taskReturned(taskId):
                try c.encode("taskReturned", forKey: AnyKey("kind"))
                try c.encode(taskId, forKey: AnyKey("taskId"))
            case .beforeDelivery:
                try c.encode("beforeDelivery", forKey: AnyKey("kind"))
            }
        }
    }

    public struct Todo: Codable, Sendable {
        public var id: String
        public var body: String
        public var status: TodoStatus
        public var when: TodoWhen?
    }

    public struct WorkingState: Codable, Sendable {
        public var revision: UInt64
        public var todos: [Todo]
    }

    public struct Snapshot: Codable, Sendable {
        public var session: SessionInfo
        public var host: JSONValue?
        public var status: HostStatus
        public var model: ModelIdentity
        public var activeTurn: ActiveTurn?
        public var adminRunning: String?
        public var adminOpId: String?
        public var workers: [WorkerView]
        public var undo: JSONValue?
        public var context: JSONValue?
        public var workingState: WorkingState
        public var epoch: String
        public var seq: UInt64
    }

    // MARK: history

    public struct SessionHistoryParams: Codable, Sendable {
        public var projectKey: String
        public var sessionId: String
        /// Only messages with a smaller id; omit for the newest page.
        public var beforeMessageId: UInt64?
        /// 1 to 100.
        public var limit: UInt32
        public init(projectKey: String, sessionId: String,
                    beforeMessageId: UInt64? = nil, limit: UInt32 = 100) {
            self.projectKey = projectKey
            self.sessionId = sessionId
            self.beforeMessageId = beforeMessageId
            self.limit = limit
        }
    }

    /// `HistoryRow` tagged union on `kind`. `toolCall.input/result` and
    /// `other.content` stay JSONValue.
    public enum HistoryRow: Codable, Sendable {
        case user(messageId: UInt64, text: String)
        case assistantText(messageId: UInt64, text: String)
        case thinking(messageId: UInt64, text: String)
        case hiddenReasoning(messageId: UInt64)
        case toolCall(messageId: UInt64, callId: String, name: String,
                      input: JSONValue?, taskId: String?, result: JSONValue?)
        case runtimeContinuation(messageId: UInt64, text: String)
        case summary(messageId: UInt64, topic: String, summary: String)
        case compressionPoint(blockId: String, topic: String,
                              summary: String, coveredMessages: UInt32)
        case other(messageId: UInt64, label: String, content: JSONValue?)

        public init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: AnyKey.self)
            let kind = try c.req("kind", String.self)
            func mid() throws -> UInt64 { try c.req("messageId", UInt64.self) }
            switch kind {
            case "user":
                self = .user(messageId: try mid(), text: try c.req("text", String.self))
            case "assistantText":
                self = .assistantText(messageId: try mid(), text: try c.req("text", String.self))
            case "thinking":
                self = .thinking(messageId: try mid(), text: try c.req("text", String.self))
            case "hiddenReasoning":
                self = .hiddenReasoning(messageId: try mid())
            case "toolCall":
                self = .toolCall(
                    messageId: try mid(),
                    callId: try c.req("callId", String.self),
                    name: try c.req("name", String.self),
                    input: try c.opt("input", JSONValue.self),
                    taskId: try c.opt("taskId", String.self),
                    result: try c.opt("result", JSONValue.self))
            case "runtimeContinuation":
                self = .runtimeContinuation(messageId: try mid(), text: try c.req("text", String.self))
            case "summary":
                self = .summary(
                    messageId: try mid(),
                    topic: try c.req("topic", String.self),
                    summary: try c.req("summary", String.self))
            case "compressionPoint":
                self = .compressionPoint(
                    blockId: try c.req("blockId", String.self),
                    topic: try c.req("topic", String.self),
                    summary: try c.req("summary", String.self),
                    coveredMessages: try c.req("coveredMessages", UInt32.self))
            case "other":
                self = .other(
                    messageId: try mid(),
                    label: try c.req("label", String.self),
                    content: try c.opt("content", JSONValue.self))
            default:
                throw DecodingError.dataCorrupted(.init(
                    codingPath: [], debugDescription: "unknown history row \(kind)"))
            }
        }

        public func encode(to encoder: Encoder) throws {
            var c = encoder.container(keyedBy: AnyKey.self)
            func put(_ key: String, _ value: some Encodable) throws {
                try c.encode(value, forKey: AnyKey(key))
            }
            switch self {
            case let .user(id, text):
                try put("kind", "user"); try put("messageId", id); try put("text", text)
            case let .assistantText(id, text):
                try put("kind", "assistantText"); try put("messageId", id); try put("text", text)
            case let .thinking(id, text):
                try put("kind", "thinking"); try put("messageId", id); try put("text", text)
            case let .hiddenReasoning(id):
                try put("kind", "hiddenReasoning"); try put("messageId", id)
            case let .toolCall(id, callId, name, input, taskId, result):
                try put("kind", "toolCall"); try put("messageId", id)
                try put("callId", callId); try put("name", name)
                try put("input", input); try put("taskId", taskId); try put("result", result)
            case let .runtimeContinuation(id, text):
                try put("kind", "runtimeContinuation"); try put("messageId", id); try put("text", text)
            case let .summary(id, topic, summary):
                try put("kind", "summary"); try put("messageId", id)
                try put("topic", topic); try put("summary", summary)
            case let .compressionPoint(blockId, topic, summary, covered):
                try put("kind", "compressionPoint"); try put("blockId", blockId)
                try put("topic", topic); try put("summary", summary)
                try put("coveredMessages", covered)
            case let .other(id, label, content):
                try put("kind", "other"); try put("messageId", id)
                try put("label", label); try put("content", content)
            }
        }

        /// The row's message id (compression points have none — they sit
        /// between messages).
        public var messageId: UInt64? {
            switch self {
            case let .user(id, _), let .assistantText(id, _),
                 let .thinking(id, _), let .hiddenReasoning(id),
                 let .toolCall(id, _, _, _, _, _),
                 let .runtimeContinuation(id, _), let .summary(id, _, _),
                 let .other(id, _, _):
                return id
            case .compressionPoint:
                return nil
            }
        }

        /// A stable id for list diffing: messageId where present, else
        /// the compression block id.
        public var stableId: String {
            switch self {
            case let .user(id, _), let .assistantText(id, _),
                 let .thinking(id, _), let .hiddenReasoning(id),
                 let .toolCall(id, _, _, _, _, _),
                 let .runtimeContinuation(id, _), let .summary(id, _, _),
                 let .other(id, _, _):
                return "m\(id)"
            case let .compressionPoint(blockId, _, _, _):
                return "c\(blockId)"
            }
        }
    }

    public struct SessionHistoryResult: Codable, Sendable {
        public var rows: [HistoryRow]
        /// Smallest message id of this page; pass as `beforeMessageId`.
        public var firstMessageId: UInt64?
        /// Largest message id of this page: with `firstMessageId` it
        /// bounds the tail range this page covers. Kernels before the
        /// change do not send it; never guess a bound then.
        public var lastMessageId: UInt64?
        public var hasMoreBefore: Bool
        public var legacyFormat: Bool
    }


    // MARK: panels (plans / memory / context, iphone-chat-mac-parity-1126)

    public struct PlansListParams: Codable, Sendable {
        public var projectKey: String
        public init(projectKey: String) { self.projectKey = projectKey }
    }

    /// Mirrors `PlanFile` (src/protocol/session.rs).
    public struct PlanFile: Codable, Sendable {
        public var name: String
        public var bytes: UInt64
        public var modifiedMs: Int64
    }

    public struct PlansReadParams: Codable, Sendable {
        public var projectKey: String
        public var name: String
        public init(projectKey: String, name: String) {
            self.projectKey = projectKey; self.name = name
        }
    }

    /// Mirrors `PlanText`.
    public struct PlanText: Codable, Sendable {
        public var name: String
        public var text: String
    }

    public struct MemoryListParams: Codable, Sendable {
        public var sessionId: String
        public init(sessionId: String) { self.sessionId = sessionId }
    }
    public struct MemoryShowParams: Codable, Sendable {
        public var sessionId: String
        public var id: String
        public init(sessionId: String, id: String) {
            self.sessionId = sessionId; self.id = id
        }
    }
    public struct MemorySearchParams: Codable, Sendable {
        public var sessionId: String
        public var query: String
        public init(sessionId: String, query: String) {
            self.sessionId = sessionId; self.query = query
        }
    }

    /// One row of the remote memory projection (ref/kind/title/status —
    /// server-side minimal fields; body only via memory/show).
    public struct MemoryEntry: Codable, Sendable {
        public var ref: String
        public var kind: String
        public var title: String
        public var status: String
    }

    public struct ContextReportParams: Codable, Sendable {
        public var sessionId: String
        public init(sessionId: String) { self.sessionId = sessionId }
    }

    /// `context/summary` (v8) — only numbers, labels
    /// and the cached map; nulls are real answers (no data yet).
    /// Every key decodes exactly as the wire carries it — `contextMap`
    /// IS the wire key, no snake-case alias.
    public struct ContextSummary: Codable, Sendable {
        public var occupancy: Double?
        public var zone: String?
        public var cacheReadRatio: Double?
        public var predictionStatus: String?
        public var calibrationStatus: String?
        public var limits: Limits?
        public var lastSent: LastSent?
        public var contextMap: ContextMapView?
        public var blockCounts: BlockCounts?

        /// Active / superseded compression blocks. Optional like the rest
        /// of this projection: nil means no data, never a zero.
        public struct BlockCounts: Codable, Sendable {
            public var active: UInt64
            public var inactive: UInt64
        }

        /// The active model's explicit limits, as configured; capacity is
        /// min(contextWindow - maxOutputTokens, maxInputTokens).
        public struct Limits: Codable, Sendable {
            public var contextWindow: UInt64
            public var maxInputTokens: UInt64
            public var maxOutputTokens: UInt64
        }

        /// The newest sent request's provider usage: that request's complete
        /// input count, never the current context size. `sameConfig` is
        /// tri-valued: true same full configuration, false a known mismatch,
        /// absent when either identity is unknown — an older record never
        /// proves a change.
        public struct LastSent: Codable, Sendable {
            public var model: String
            public var actualInput: UInt64?
            public var cachedRead: UInt64?
            public var cachedCreated: UInt64?
            public var sameConfig: Bool?
        }

    }

    public struct ContextMapView: Codable, Sendable {
        public var capacity: UInt64
        public var estimate: UInt64
        public var occupancy: Double
        public var zone: String
        public var stale: Bool
        public var classes: [MapClass]
        public var compressAt: UInt64
        public var headroomRequests: UInt64?
        public var series: [UInt64]

        public struct MapClass: Codable, Sendable {
            public var key: String
            public var label: String
            public var tokens: UInt64
            public var items: [MapItem]
        }
        public struct MapItem: Codable, Sendable {
            public var name: String
            public var count: Int
            public var tokens: UInt64
        }
    }

    // MARK: events

    /// `session/event` notification. Durable events carry `seq`; ephemeral
    /// carry `afterSeq`. `SessionEvent` serializes as
    /// `{kind:"<slash-name>", payload:{…}}`.
    public struct SessionEventNotification: Codable, Sendable {
        public var sessionId: String
        public var epoch: String
        public var seq: UInt64?
        public var afterSeq: UInt64?
        public var kind: String
        public var payload: JSONValue?

        public var isDurable: Bool { seq != nil }
    }

    /// `session/lagged` notification payload: this connection missed
    /// `missed` events and no longer receives the session; attach again.
    public struct SessionLagged: Codable, Sendable {
        public var sessionId: String
        public var missed: UInt64
    }

    /// `catalog/changed` notification payload.
    public struct CatalogChanged: Codable, Sendable {
        public var projectKeys: [String]
        public var sessions: [ChangedSession]

        public struct ChangedSession: Codable, Sendable {
            public var sessionId: String
            public var projectKey: String
            public var running: Bool
        }
    }

    // MARK: worker answers

    /// `WorkerAnswer` tagged union `{kind:"selected",optionId}` |
    /// `{kind:"text",value}` | `{kind:"cancelled"}`.
    public enum WorkerAnswer: Codable, Sendable, Equatable {
        case selected(optionId: String)
        case text(value: String)
        case cancelled

        public init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: AnyKey.self)
            switch try c.req("kind", String.self) {
            case "selected":
                self = .selected(optionId: try c.req("optionId", String.self))
            case "text": self = .text(value: try c.req("value", String.self))
            case "cancelled": self = .cancelled
            case let other:
                throw DecodingError.dataCorrupted(.init(
                    codingPath: [], debugDescription: "unknown answer \(other)"))
            }
        }

        public func encode(to encoder: Encoder) throws {
            var c = encoder.container(keyedBy: AnyKey.self)
            switch self {
            case let .selected(optionId):
                try c.encode("selected", forKey: AnyKey("kind"))
                try c.encode(optionId, forKey: AnyKey("optionId"))
            case let .text(value):
                try c.encode("text", forKey: AnyKey("kind"))
                try c.encode(value, forKey: AnyKey("value"))
            case .cancelled:
                try c.encode("cancelled", forKey: AnyKey("kind"))
            }
        }
    }

    /// `WorkResult.status`: the terminal outcome vocabulary.
    public enum WorkResultStatus: String, Codable, Sendable, Equatable {
        case completed
        case failed
        case needsReview = "needsReview"
    }

    /// `WorkResult` (`worker/finished.result`): summary is a STRING,
    /// not an object.
    public struct WorkResult: Codable, Sendable, Equatable {
        public var taskId: String
        /// The terminal outcome, the v8 closed vocabulary.
        public var status: WorkResultStatus
        public var summary: String
        public var sessionId: String?
        public var usage: WorkerUsage?
        public var changedFiles: [String]?
        public var tests: [WorkerTest]?
        public var remainingIssues: [String]
        public var worktreePath: String?
    }

    public struct WorkerUsage: Codable, Sendable, Equatable {
        public var inputTokens: UInt64
        public var outputTokens: UInt64
        public var cachedReadTokens: UInt64
        public var cacheCreationTokens: UInt64
        public var reasoningTokens: UInt64
        public var totalTokens: UInt64
    }

    public struct WorkerTest: Codable, Sendable, Equatable {
        public var command: String
        public var status: String
    }

    /// Composite question identity: the same `requestId` can be issued
    /// by two workers (or the same worker at a new generation); only
    /// (taskId, generation, requestId) is unique.
    public struct QuestionKey: Hashable, Sendable {
        public var taskId: String
        public var generation: String
        public var requestId: String
        public init(address: WorkerAddress, requestId: String) {
            self.taskId = address.taskId
            self.generation = address.generation
            self.requestId = requestId
        }
        public init(taskId: String, generation: String, requestId: String) {
            self.taskId = taskId
            self.generation = generation
            self.requestId = requestId
        }
    }

    public struct WorkerAnswerParams: Codable, Sendable {
        public var sessionId: String
        public var address: WorkerAddress
        public var requestId: String
        public var answer: WorkerAnswer
        public init(sessionId: String, address: WorkerAddress,
                    requestId: String, answer: WorkerAnswer) {
            self.sessionId = sessionId
            self.address = address
            self.requestId = requestId
            self.answer = answer
        }
    }

    /// `CandidateState` (`candidate` of a task): tagged on `state` —
    /// notApplicable / pending / ready / noChanges / failed. Remote
    /// projections carry no patch path, so nothing here is a host
    /// filesystem path; the payload is decoded as data, never rendered
    /// raw.
    public enum CandidateState: Codable, Sendable, Equatable {
        case notApplicable
        case pending
        case ready(candidateId: String, baselineCommit: String,
                   candidateCommit: String, capturedAtMs: UInt64?,
                   changedPaths: [String])
        case noChanges(baselineCommit: String)
        case failed(error: String)

        public init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: AnyKey.self)
            switch try c.req("state", String.self) {
            case "notApplicable": self = .notApplicable
            case "pending": self = .pending
            case "ready":
                self = .ready(
                    candidateId: try c.req("candidateId", String.self),
                    baselineCommit: try c.req("baselineCommit", String.self),
                    candidateCommit: try c.req("candidateCommit", String.self),
                    capturedAtMs: try? c.req("capturedAtMs", UInt64.self),
                    changedPaths: (try? c.req("changedPaths", [String].self)) ?? [])
            case "noChanges":
                self = .noChanges(baselineCommit: try c.req("baselineCommit", String.self))
            case "failed":
                self = .failed(error: try c.req("error", String.self))
            case let other:
                throw DecodingError.dataCorrupted(.init(
                    codingPath: [], debugDescription: "unknown candidate state \(other)"))
            }
        }

        public func encode(to encoder: Encoder) throws {
            var c = encoder.container(keyedBy: AnyKey.self)
            switch self {
            case .notApplicable:
                try c.encode("notApplicable", forKey: AnyKey("state"))
            case .pending:
                try c.encode("pending", forKey: AnyKey("state"))
            case let .ready(candidateId, baselineCommit, candidateCommit, capturedAtMs, changedPaths):
                try c.encode("ready", forKey: AnyKey("state"))
                try c.encode(candidateId, forKey: AnyKey("candidateId"))
                try c.encode(baselineCommit, forKey: AnyKey("baselineCommit"))
                try c.encode(candidateCommit, forKey: AnyKey("candidateCommit"))
                if let capturedAtMs { try c.encode(capturedAtMs, forKey: AnyKey("capturedAtMs")) }
                try c.encode(changedPaths, forKey: AnyKey("changedPaths"))
            case let .noChanges(baselineCommit):
                try c.encode("noChanges", forKey: AnyKey("state"))
                try c.encode(baselineCommit, forKey: AnyKey("baselineCommit"))
            case let .failed(error):
                try c.encode("failed", forKey: AnyKey("state"))
                try c.encode(error, forKey: AnyKey("error"))
            }
        }
    }

    /// `worker/list` row — enough for the phone's worker panel to merge
    /// active and historical tasks without inspecting host-only payloads.
    public struct TaskSummary: Codable, Sendable {
        public var taskId: String
        public var profile: String?
        public var status: String?
        public var attempt: Int?
        public var createdAtMs: Int64?
        public var updatedAtMs: Int64?
        public var prompt: String?
        public var result: WorkResult?
        public var lastError: String?
        public var candidate: CandidateState?
    }

    /// One light row of `worker/rows` (and `worker/window`) — the real
    /// server shape (src/protocol/worker.rs WorkerRow). The
    /// required fields are REQUIRED here exactly like the Rust schema:
    /// a reply missing status/createdAtMs/updatedAtMs/promptPreview is
    /// malformed and must fail the batch, never install as a half-row.
    /// `profile` and `result` are the schema's only optional fields.
    /// Delegation cards read exactly these rows by their own task ids
    /// instead of the whole `worker/list`.
    public struct WorkerRow: Codable, Sendable, Equatable {
        public var taskId: String
        public var profile: String?
        public var status: String
        public var createdAtMs: Int64
        public var updatedAtMs: Int64
        public var promptPreview: String
        public var result: String?
    }

    /// `worker/rows` params (src/protocol/worker.rs
    /// WorkerRowsParams): targeted re-reads of a worker window. At
    /// most 50 ids; duplicates read once and answer their first
    /// occurrence, in the request order. Non-members are absent; a
    /// read failure fails the batch and names the task id in
    /// `data.taskId`.
    public struct WorkerRowsParams: Codable, Sendable {
        public var sessionId: String
        public var taskIds: [String]
        public init(sessionId: String, taskIds: [String]) {
            self.sessionId = sessionId
            self.taskIds = taskIds
        }
    }

    /// `worker/window` params (src/protocol/worker.rs
    /// WorkerWindowParams): the first request of one pass through a
    /// session's worker list. `rows` is the count of leading rows the
    /// same reply carries (0–50); `rows: 0` is the pure id check.
    public struct WorkerWindowParams: Codable, Sendable {
        public var sessionId: String
        public var rows: UInt32
        public init(sessionId: String, rows: UInt32) {
            self.sessionId = sessionId
            self.rows = rows
        }
    }

    /// `worker/window` answer: `ids` is the COMPLETE ordering of the
    /// session's member tasks — `(createdAtMs desc, taskId desc)`, a
    /// total order that never changes with status or rounds — and
    /// `rows` the `WorkerRow` of the first `rows` of them, projected in
    /// the same single scan the ordering came from. Every id the window
    /// lists can be re-read individually through `worker/rows`.
    public struct WorkerWindowResult: Codable, Sendable {
        public var ids: [String]
        public var rows: [WorkerRow]
    }

    /// `worker/activity` params (src/protocol/worker.rs
    /// WorkerActivityParams): one backwards page of a task's derived
    /// lookback file. `before` is the byte position the previous page
    /// answered as its `b`; omitting it pages from the committed end.
    /// `maxBytes` must sit inside `[16384, 65536]` — outside it the
    /// server answers a typed INVALID_PARAMS verdict and no page.
    public struct WorkerActivityParams: Codable, Sendable {
        public var sessionId: String
        public var taskId: String
        public var before: UInt64?
        public var maxBytes: Int?
        public init(sessionId: String, taskId: String,
                    before: UInt64? = nil, maxBytes: Int? = nil) {
            self.sessionId = sessionId
            self.taskId = taskId
            self.before = before
            self.maxBytes = maxBytes
        }

        /// IEEE-754 safe integer ceiling (2^53 − 1): beyond it a Double
        /// round-trip is not injective, and the lookback merge compares
        /// byte positions by exact equality everywhere — the wire
        /// boundary refuses such values instead of trusting them.
        public static let safeIntegerMax: UInt64 = 9_007_199_254_740_991

        /// The wire boundary validation for `before`: nil passes, a
        /// sent paging cursor must be exactly representable.
        public static func validBefore(_ before: UInt64?) -> Bool {
            guard let before else { return true }
            return before <= safeIntegerMax
        }
    }

    /// One complete fragment line of the derived file, by its start
    /// position. `raw` is the line exactly as written — newline
    /// terminator included — so byte accounting never re-encodes.
    public struct WorkerActivityLine: Codable, Sendable, Equatable {
        public var position: UInt64
        public var raw: String
        public init(position: UInt64, raw: String) {
            self.position = position
            self.raw = raw
        }

        private enum CodingKeys: String, CodingKey {
            case position, raw
        }

        /// Wire-boundary decode: positions beyond the IEEE-754 safe
        /// integer ceiling are rejected rather than trusted — the
        /// merge compares positions by exact equality and a silently
        /// rounded position would fabricate overlaps or holes.
        public init(from decoder: Decoder) throws {
            let container = try decoder.container(keyedBy: CodingKeys.self)
            let position = try container.decode(UInt64.self, forKey: .position)
            guard position <= WorkerActivityParams.safeIntegerMax else {
                throw DecodingError.dataCorruptedError(
                    forKey: .position, in: container,
                    debugDescription: "position beyond the safe integer ceiling")
            }
            self.position = position
            raw = try container.decode(String.self, forKey: .raw)
        }
    }

    /// The typed kind of persistence gap the task record proves for the
    /// lookback source (src/protocol/worker.rs
    /// WorkerSourceGap): grok's `skippedLines` are holes at unknown
    /// positions with later smaller lines still written; antigravity's
    /// `stoppedSaving` means everything after the stop point is missing.
    /// Neither carries a stop position — never render one.
    public enum WorkerSourceGap: String, Codable, Sendable, Equatable {
        case skippedLines
        case stoppedSaving
    }

    /// `worker/activity` result (src/protocol/worker.rs
    /// WorkerActivityResult): one page of complete fragment lines plus
    /// the build facts the lookback merge and the honest annotations
    /// need. `lines` tile the byte interval `[b, e)` exactly, `e` the
    /// `before` they were read at; `b == 0` is the start of the file.
    /// `derived` is the generation identity — lines of different
    /// generations must never merge. `end` is the committed length this
    /// build published, `readThrough` the millisecond time the measured
    /// source length was taken, `complete` the record-proved
    /// writers-released fact. The source flags distinguish the honest
    /// empty cases: `sourceMissing`/`neverStarted`/`sourceLen` and the
    /// gap facts `trailingPartial`/`eventsTruncated`/`sourceGap`.
    public struct WorkerActivityResult: Codable, Sendable, Equatable {
        public var lines: [WorkerActivityLine]
        public var b: UInt64
        public var e: UInt64
        public var end: UInt64
        public var derived: String
        public var readThrough: UInt64
        public var complete: Bool
        public var sourceMissing: Bool
        public var neverStarted: Bool
        public var sourceLen: UInt64?
        public var trailingPartial: Bool
        public var eventsTruncated: Bool
        public var sourceGap: WorkerSourceGap?

        public init(lines: [WorkerActivityLine], b: UInt64, e: UInt64,
                    end: UInt64, derived: String, readThrough: UInt64,
                    complete: Bool, sourceMissing: Bool, neverStarted: Bool,
                    sourceLen: UInt64? = nil, trailingPartial: Bool,
                    eventsTruncated: Bool,
                    sourceGap: WorkerSourceGap? = nil) {
            self.lines = lines
            self.b = b
            self.e = e
            self.end = end
            self.derived = derived
            self.readThrough = readThrough
            self.complete = complete
            self.sourceMissing = sourceMissing
            self.neverStarted = neverStarted
            self.sourceLen = sourceLen
            self.trailingPartial = trailingPartial
            self.eventsTruncated = eventsTruncated
            self.sourceGap = sourceGap
        }

        private enum CodingKeys: String, CodingKey {
            case lines, b, e, end, derived, readThrough, complete
            case sourceMissing, neverStarted, sourceLen
            case trailingPartial, eventsTruncated, sourceGap
        }

        /// Wire-boundary decode: every byte position and length the
        /// merge compares exactly must survive a Double round-trip —
        /// beyond 2^53 − 1 the value is rejected rather than trusted.
        public init(from decoder: Decoder) throws {
            let container = try decoder.container(keyedBy: CodingKeys.self)
            func boundedUInt64(_ key: CodingKeys) throws -> UInt64 {
                let value = try container.decode(UInt64.self, forKey: key)
                guard value <= WorkerActivityParams.safeIntegerMax else {
                    throw DecodingError.dataCorruptedError(
                        forKey: key, in: container,
                        debugDescription: "\(key) beyond the safe integer ceiling")
                }
                return value
            }
            lines = try container.decode([WorkerActivityLine].self, forKey: .lines)
            b = try boundedUInt64(.b)
            e = try boundedUInt64(.e)
            end = try boundedUInt64(.end)
            derived = try container.decode(String.self, forKey: .derived)
            readThrough = try boundedUInt64(.readThrough)
            complete = try container.decode(Bool.self, forKey: .complete)
            sourceMissing = try container.decode(Bool.self, forKey: .sourceMissing)
            neverStarted = try container.decode(Bool.self, forKey: .neverStarted)
            if let len = try container.decodeIfPresent(UInt64.self, forKey: .sourceLen) {
                guard len <= WorkerActivityParams.safeIntegerMax else {
                    throw DecodingError.dataCorruptedError(
                        forKey: .sourceLen, in: container,
                        debugDescription: "sourceLen beyond the safe integer ceiling")
                }
                sourceLen = len
            } else {
                sourceLen = nil
            }
            trailingPartial = try container.decode(Bool.self, forKey: .trailingPartial)
            eventsTruncated = try container.decode(Bool.self, forKey: .eventsTruncated)
            // Future server gap kinds must never reject the whole page
            // or mislabel the gap: unknown vocabulary decodes as absent.
            if let rawGap = try container.decodeIfPresent(String.self, forKey: .sourceGap) {
                sourceGap = WorkerSourceGap(rawValue: rawGap)
            } else {
                sourceGap = nil
            }
        }
    }

    /// `worker/get` result — the REAL record shape
    /// (src/protocol/worker.rs): a TaskSummary nested under
    /// `summary` plus the backend record. Remote projections strip
    /// cwd/worktree/event-log paths; the fields may still arrive as null.
    /// Nothing here may be rendered as raw protocol dump — the panel
    /// picks summary/prompt/status/result fields like the desktop does.
    public struct TaskDetail: Codable, Sendable {
        public var summary: TaskSummary?
        public var sessionId: String?
        public var backend: JSONValue?
    }

    // MARK: errors

    /// `ErrorCode` wire values — SCREAMING_SNAKE, confirmed against a
    /// real reply: `{"data":{"code":"TURN_MISMATCH"}}`.
    /// Open wire value: the 19 codes the current protocol defines are the
    /// static members below, but decoding accepts ANY string — a future
    /// daemon's new code must reach the UI as its raw wire value with the
    /// server's original message intact, never collapse into
    /// invalidResponse. Known values keep the old enum-era call sites:
    /// `.turnMismatch` statics, `==` comparison, `.rawValue` reads.
    public struct ErrorCode: RawRepresentable, Codable, Sendable, Hashable {
        public var rawValue: String
        public init(rawValue: String) { self.rawValue = rawValue }
        public init(from decoder: Decoder) throws {
            rawValue = try decoder.singleValueContainer().decode(String.self)
        }
        public func encode(to encoder: Encoder) throws {
            var c = encoder.singleValueContainer()
            try c.encode(rawValue)
        }
        public static let notInitialized = ErrorCode(rawValue: "NOT_INITIALIZED")
        public static let protocolMismatch = ErrorCode(rawValue: "PROTOCOL_MISMATCH")
        public static let notAuthorized = ErrorCode(rawValue: "NOT_AUTHORIZED")
        public static let deviceRevoked = ErrorCode(rawValue: "DEVICE_REVOKED")
        public static let grantStale = ErrorCode(rawValue: "GRANT_STALE")
        public static let turnMismatch = ErrorCode(rawValue: "TURN_MISMATCH")
        public static let draining = ErrorCode(rawValue: "DRAINING")
        public static let sessionOwned = ErrorCode(rawValue: "SESSION_OWNED")
        public static let sessionNotHosted = ErrorCode(rawValue: "SESSION_NOT_HOSTED")
        public static let sessionNotAttached = ErrorCode(rawValue: "SESSION_NOT_ATTACHED")
        public static let turnRunning = ErrorCode(rawValue: "TURN_RUNNING")
        public static let notRunning = ErrorCode(rawValue: "NOT_RUNNING")
        public static let undoRefused = ErrorCode(rawValue: "UNDO_REFUSED")
        public static let confirmationRequired = ErrorCode(rawValue: "CONFIRMATION_REQUIRED")
        public static let workerNotActive = ErrorCode(rawValue: "WORKER_NOT_ACTIVE")
        public static let workerGenerationChanged = ErrorCode(rawValue: "WORKER_GENERATION_CHANGED")
        public static let invalidPath = ErrorCode(rawValue: "INVALID_PATH")
        public static let limitExceeded = ErrorCode(rawValue: "LIMIT_EXCEEDED")
        public static let kernelError = ErrorCode(rawValue: "KERNEL_ERROR")
        /// The fixed recognizable category of `-32602` errors
        /// (protocol.rs ErrorCode::InvalidParams) — `worker/activity`
        /// parameter verdicts carry it so clients classify them
        /// identically through the remote projection.
        public static let invalidParams = ErrorCode(rawValue: "INVALID_PARAMS")
    }

    public struct RpcErrorData: Codable, Sendable {
        public var code: ErrorCode
        public var owner: SessionOwner?
        /// `worker/rows` batch read failures bind the validated task id
        /// here (src/app_server/handlers/workers.rs `.with_task_id`) —
        /// the id survives the remote error projection. Absent on every
        /// error that does not name one: synthesized decoding yields nil.
        public var taskId: String?
        public var hiddenThinking: UInt32?
        public var hiddenReasoning: UInt32?
        /// `session/create` failure after the directory exists (plan
        /// §8.3): the client can session/open|attach this id — the
        /// create did NOT vanish.
        public var sessionId: String?
        /// `session/create` failure after the first turn was admitted:
        /// the task is running even though the reply is an error.
        public var turnAdmitted: Bool?
        public var currentTurnId: String?
        public var currentAdminOpId: String?
        /// INVALID_PARAMS 的取值边界透传 (protocol.rs RpcErrorData):
        /// `worker/activity` 的 `maxBytes` 越界等参数判决携带合法
        /// 范围, 客户端原样保留 —— 不参与解释, 但绝不丢失。
        public var min: UInt64?
        public var max: UInt64?
    }

    public struct RpcErrorBody: Codable, Sendable {
        public var code: Int
        public var message: String
        public var data: RpcErrorData?
    }

    // MARK: notify (protocol v7, plan stop-notifications)

    /// `notify/status` result. `macBanner` is the closed string set
    /// enabled|disabled|unavailableCli|stateCorrupt|remote — mirrored
    /// verbatim, decoded as text (Rust serializes the enum as a plain
    /// string); unknown future values decode as `.other` instead of
    /// failing the whole status.
    public struct NotifyStatusResult: Codable, Sendable {
        public var macBanner: String
        public var apns: ApnsState
        public var pushRegistered: Bool?
        public var pushEnabled: Bool?
        public init(macBanner: String, apns: ApnsState,
                    pushRegistered: Bool? = nil, pushEnabled: Bool? = nil) {
            self.macBanner = macBanner
            self.apns = apns
            self.pushRegistered = pushRegistered
            self.pushEnabled = pushEnabled
        }
    }

    /// Wire `apns` projection: `state` is the CLOSED daemon-side truth
    /// (unconfigured|incomplete|ready|error). `configured` stays for
    /// convenience but the state string is authoritative — it
    /// distinguishes "nothing configured" from "half configured" from
    /// "broken", which a bare boolean cannot.
    /// v8 `ApnsState` tagged on `state`: `unconfigured` /
    /// `{incomplete, missing}` / `ready` / `{error, detail}`. There is
    /// no separate configured flag — the state IS the answer.
    public enum ApnsState: Codable, Sendable, Equatable {
        case unconfigured
        case incomplete(missing: [String])
        case ready
        case error(detail: String)

        public init(from decoder: Decoder) throws {
            let c = try decoder.container(keyedBy: AnyKey.self)
            switch try c.req("state", String.self) {
            case "unconfigured": self = .unconfigured
            case "incomplete":
                self = .incomplete(missing: try c.req("missing", [String].self))
            case "ready": self = .ready
            case "error":
                self = .error(detail: try c.req("detail", String.self))
            case let other:
                throw DecodingError.dataCorrupted(.init(
                    codingPath: [], debugDescription: "unknown apns state \(other)"))
            }
        }

        public func encode(to encoder: Encoder) throws {
            var c = encoder.container(keyedBy: AnyKey.self)
            switch self {
            case .unconfigured: try c.encode("unconfigured", forKey: AnyKey("state"))
            case let .incomplete(missing):
                try c.encode("incomplete", forKey: AnyKey("state"))
                try c.encode(missing, forKey: AnyKey("missing"))
            case .ready: try c.encode("ready", forKey: AnyKey("state"))
            case let .error(detail):
                try c.encode("error", forKey: AnyKey("state"))
                try c.encode(detail, forKey: AnyKey("detail"))
            }
        }

        /// The configured question, derived — never stored.
        public var configured: Bool {
            self == .ready || (self != .unconfigured && self != .ready)
        }
    }

    /// `access/status.notify` — the canonical machine capability surface
    /// (protocol v7 errata): what THIS daemon install can do, regardless
    /// of any device registration.
    public struct AccessNotifyStatus: Codable, Sendable {
        public var macBanner: String
        public var apns: ApnsState
    }

    /// `notify/event` — the live-only foreground channel. Locator-only:
    /// opaque ids and the closed kind, never user content.
    public struct Notice: Codable, Sendable {
        public var id: String
        public var sessionId: String
        public var projectKey: String
        public var kind: String
        public var createdAtMs: Double?
        public init(id: String, sessionId: String, projectKey: String, kind: String, createdAtMs: Double? = nil) {
            self.id = id
            self.sessionId = sessionId
            self.projectKey = projectKey
            self.kind = kind
            self.createdAtMs = createdAtMs
        }
    }

    public struct DevicePushRegisterParams: Codable, Sendable {
        /// `nil` = capability-only refresh: the install has no token
        /// (plain build overwriting a push-capable one) — the facts
        /// update without inventing a carrier (errata round 5).
        public var token: String?
        public var enabled: Bool
        /// Capability FACT of the current install, not a preference.
        public var pushCapable: Bool
        public init(token: String?, enabled: Bool, pushCapable: Bool) {
            self.token = token
            self.enabled = enabled
            self.pushCapable = pushCapable
        }
    }

    public struct DevicePushEnabledParams: Codable, Sendable {
        public var enabled: Bool
        public init(enabled: Bool) { self.enabled = enabled }
    }

}

/// Typed error surfaced from `KernelClient.request`.
/// Stable protocol error code → localized explanation + the kernel's
/// original message preserved verbatim. Unknown codes and free text are
/// never translated — they pass through exactly as received.
public func describeRpcError(code: String?, message: String) -> String {
    // Same rules as the desktop client: the stable protocol code is never
    // reworded, the localized explanation comes from one key per real code
    // (see ErrorCode.swift), and the server message is appended verbatim —
    // it may contain user-facing detail that must not be re-translated.
    let key: String?
    switch code {
    case "NOT_INITIALIZED": key = "错误码：操作需要先初始化"
    case "PROTOCOL_MISMATCH": key = "错误码：协议版本不匹配"
    case "NOT_AUTHORIZED": key = "错误码：未授权"
    case "DEVICE_REVOKED": key = "错误码：该设备授权已被撤销"
    case "GRANT_STALE": key = "错误码：项目授权已过期，需要重新授权"
    case "TURN_MISMATCH": key = "错误码：目标操作已变化"
    case "DRAINING": key = "错误码：后台正在关闭"
    case "SESSION_OWNED": key = "错误码：会话被其他方持有"
    case "SESSION_NOT_HOSTED": key = "错误码：会话未在此后台托管"
    case "SESSION_NOT_ATTACHED": key = "错误码：会话未在此连接上接入"
    case "TURN_RUNNING": key = "错误码：已有回合或管理操作在运行"
    case "NOT_RUNNING": key = "错误码：当前没有运行中的回合"
    case "UNDO_REFUSED": key = "错误码：撤回被拒绝"
    case "CONFIRMATION_REQUIRED": key = "错误码：操作需要确认"
    case "WORKER_NOT_ACTIVE": key = "错误码：worker 不在活跃状态"
    case "WORKER_GENERATION_CHANGED": key = "错误码：worker 代次已变化"
    case "INVALID_PATH": key = "错误码：路径无效"
    case "LIMIT_EXCEEDED": key = "错误码：超出限制"
    case "KERNEL_ERROR": key = "错误码：操作失败"
    case "INVALID_PARAMS": key = "错误码：参数无效"
    default: key = nil
    }
    if let code, let key {
        return "\(code)：\(key)（\(message)）"
    }
    if let code {
        return "\(code)：\(message)"
    }
    return message
}

public enum KernelError: Error, Sendable {
    /// Server returned a JSON-RPC error. `data` carries the full typed
    /// error payload (`data.code` is the ErrorCode wire value) —
    /// `data.sessionId`/`turnAdmitted` distinguish "create failed
    /// before/after the session exists" (plan §8.3).
    case rpc(code: Int, message: String, data: Wire.RpcErrorData?)
    /// The socket dropped before the reply arrived (结果未知 for callers).
    case disconnected
    case invalidResponse
    case invalidURL(String)
    case encodeFailed
    /// Client-side deadline of a bounded read/probe expired: the reply
    /// outcome is UNKNOWN, so the whole connection must be torn down —
    /// a bounded request never overlaps its own retry on one socket.
    case timedOut

    /// The ErrorCode wire value (nil when the error carried no data).
    public var dataCode: String? {
        if case let .rpc(_, _, data) = self { return data?.code.rawValue }
        return nil
    }

    /// `data.sessionId` of an rpc error — the id of a session that
    /// EXISTS despite the error reply.
    public var dataSessionId: String? {
        if case let .rpc(_, _, data) = self { return data?.sessionId }
        return nil
    }
}

extension KernelError: LocalizedError {
    /// Every UI path that interpolates `error.localizedDescription` gets a
    /// localized sentence. `.rpc` reuses `describeRpcError` so stable codes
    /// are explained accurately and server text is preserved verbatim;
    /// timeouts and disconnects say the outcome is UNKNOWN — never worded
    /// as a retryable failure when the server's answer was never received.
    public var errorDescription: String? {
        switch self {
        case let .rpc(_, message, data):
            return describeRpcError(code: data?.code.rawValue, message: message)
        case .disconnected:
            return "连接中断，结果未知"
        case .invalidResponse:
            return "后台返回了无法理解的回应"
        case let .invalidURL(url):
            return "无效的后台地址：\(url)"
        case .encodeFailed:
            return "请求编码失败"
        case .timedOut:
            return "等待回应超时，结果未知"
        }
    }
}

public let ruagentProtocolVersion: UInt32 = 8

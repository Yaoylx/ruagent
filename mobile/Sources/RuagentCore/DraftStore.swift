import Foundation

/// Drafts persist across process death (plan §7.1) keyed by
/// `(serverHost, deviceId, projectKey, sessionId)` — different Macs and
/// different devices never share a draft. `sessionId` may be empty for a
/// project-level `session/create` pending record (the session id is not
/// known until the reply arrives).
///
/// Pending-command state lives in the draft record itself: a killed-
/// and-relaunched app still knows which commands went unanswered, what
/// their exact payload was (for the "可能已送达" hint and for a
/// user-confirmed resend of the SAME operation — never automatic, §8.3).
public struct DraftKey: Hashable, Sendable {
    public var serverHost: String
    public var deviceId: String
    public var projectKey: String
    /// Empty for a project-level `session/create` pending record.
    public var sessionId: String

    public init(serverHost: String, deviceId: String, projectKey: String,
                sessionId: String) {
        self.serverHost = serverHost
        self.deviceId = deviceId
        self.projectKey = projectKey
        self.sessionId = sessionId
    }

    fileprivate var storageKey: String {
        "ruagent.draft.\(serverHost).\(deviceId).\(projectKey).\(sessionId)"
    }
}

/// One unanswered command: its kind and the exact payload needed to
/// identify landed-ness and to re-issue it manually.
public struct PendingOp: Codable, Sendable, Equatable, Identifiable {
    /// Stable identity so distinct pending ops never overwrite each
    /// other (a stop issued while a turn start is unconfirmed keeps its
    /// own record).
    public var id: String

    public enum Kind: String, Codable, Sendable {
        /// `turn/start`; `text` is the sent body (dup risk: second user
        /// message).
        case turnStart
        /// `turn/stop`; `targetId` is the turnId targeted.
        case turnStop
        /// `worker/answer`; `targetId` is the composite question key.
        case workerAnswer
        /// `session/create`; `text` is the prompt (dup risk: second
        /// session).
        case sessionCreate
    }

    public var kind: Kind
    /// The payload sent: prompt text for turnStart/sessionCreate.
    public var text: String?
    /// turnId for turnStop; `taskId|generation|requestId` for workerAnswer.
    public var targetId: String?
    /// The answer for workerAnswer, encoded as JSONValue.
    public var payload: JSONValue?
    public var sentAt: Date

    public init(kind: Kind, text: String? = nil, targetId: String? = nil,
                payload: JSONValue? = nil) {
        self.id = UUID().uuidString
        self.kind = kind
        self.text = text
        self.targetId = targetId
        self.payload = payload
        self.sentAt = Date()
    }
}

public struct Draft: Codable, Sendable, Equatable {
    /// The compose-box text (sessions) or first-prompt text (create).
    public var text: String
    /// Unanswered commands, oldest first. Several may be open — a stop
    /// on an unconfirmed turn does not erase the turn's record.
    public var pending: [PendingOp]

    public init(text: String, pending: [PendingOp] = []) {
        self.text = text
        self.pending = pending
    }
}

/// UserDefaults-backed draft store (small texts only, per plan).
/// The backing key-value store is injectable: production uses the
/// real suite exactly as before, tests hand an in-memory store so no
/// suite file or system preferences service is ever involved. The
/// JSON encoding, key shape and enumeration behavior are identical
/// either way — only where the bytes live differs.
public struct DraftStore: @unchecked Sendable {
    private let defaults: any KeyValueStore

    /// Production initializer: the named UserDefaults suite (falling
    /// back to `.standard` when the suite cannot be created), unchanged.
    public init(suite: String = "ruagent.mobile.drafts") {
        defaults = UserDefaults(suiteName: suite) ?? .standard
    }

    /// Injected-storage initializer: drafts live in the given store —
    /// the byte-level behavior (encode, key prefix scan, removal) is
    /// the same path as production.
    public init(storage: any KeyValueStore) {
        defaults = storage
    }

    public func load(_ key: DraftKey) -> Draft? {
        guard let data = defaults.data(forKey: key.storageKey) else { return nil }
        return try? JSONDecoder().decode(Draft.self, from: data)
    }

    public func save(_ key: DraftKey, _ draft: Draft) {
        guard let data = try? JSONEncoder().encode(draft) else { return }
        defaults.set(data, forKey: key.storageKey)
    }

    /// Update the compose text while preserving pending records (editing
    /// while commands are unanswered must not erase their records).
    public func updateText(_ key: DraftKey, text: String) {
        var draft = load(key) ?? Draft(text: "")
        draft.text = text
        save(key, draft)
    }

    /// A command went out: append its record. Same-kind duplicates are
    /// allowed only by a deliberate second send — every record is kept.
    @discardableResult
    public func markPending(_ key: DraftKey, _ op: PendingOp) -> PendingOp {
        var draft = load(key) ?? Draft(text: "")
        draft.pending.append(op)
        save(key, draft)
        return op
    }

    /// A reply arrived (or the op was verified landed/unlanded): remove
    /// only that record.
    public func clearPending(_ key: DraftKey, opId: String) {
        guard var draft = load(key) else { return }
        draft.pending.removeAll { $0.id == opId }
        save(key, draft)
    }

    public func clear(_ key: DraftKey) {
        defaults.removeObject(forKey: key.storageKey)
    }

    /// Revocation / unpair cleanup (§4.3): drop every record of one
    /// (server, device) or of one project within them.
    public func clearScope(serverHost: String, deviceId: String, projectKey: String? = nil) {
        let prefix = "ruagent.draft.\(serverHost).\(deviceId)."
        for key in defaults.dictionaryRepresentation().keys
        where key.hasPrefix(prefix)
            && (projectKey == nil || key.hasPrefix(prefix + projectKey! + ".")) {
            defaults.removeObject(forKey: key)
        }
    }

    /// Every stored draft key of one (server, device) — the same
    /// prefix enumeration `clearScope` performs (iphone-loading-design
    /// §3 未决记录): the pending-op audit must find records of sessions
    /// the lazy catalog never loaded, so it can no longer iterate the
    /// loaded session lists. Project keys are 64 lowercase hex without
    /// dots, so the first dot after the prefix separates project from
    /// session unambiguously; malformed keys parse to nil and are
    /// simply not drafts this identity wrote.
    public func keys(serverHost: String, deviceId: String) -> [DraftKey] {
        let prefix = "ruagent.draft.\(serverHost).\(deviceId)."
        var out: [DraftKey] = []
        for storageKey in defaults.dictionaryRepresentation().keys
        where storageKey.hasPrefix(prefix) {
            let rest = String(storageKey.dropFirst(prefix.count))
            guard let dot = rest.firstIndex(of: ".") else { continue }
            let projectKey = String(rest[rest.startIndex..<dot])
            let sessionId = String(rest[rest.index(after: dot)...])
            guard !projectKey.isEmpty else { continue }
            out.append(DraftKey(
                serverHost: serverHost, deviceId: deviceId,
                projectKey: projectKey, sessionId: sessionId))
        }
        return out
    }
}

import Combine
import Foundation
import RuagentCore

/// UI-facing state for one server connection (plan §7.1/§7.2). The
/// phone's command surface is `session/create|open|attach|detach|history`,
/// `turn/start`, targeted `turn/stop{turnId}`, `worker/answer` — no
/// force paths, no close, no admin ops.
///
/// Connections are single-use `KernelClient`s; every callback checks
/// `self.client === client` so a dead connection can never mutate the
/// replacement's state. Pending ops persist in DraftStore records that
/// carry enough to (a) mark "结果未知", (b) verify landed-ness after a
/// reconnect, and (c) re-issue the SAME operation only after the user's
/// explicit confirm — nothing auto-retries (§8.3).

/// Language-independent cause of a per-session error. Stored next to the
/// translated text; every branching decision uses the kind, so switching
/// the UI language never changes retry/open/clear behavior.
public enum SessionErrorKind: String {
    case historyReadFailed
    case notHostedOnMac
    case ownedByOtherProcess
    case openUnknown
    case openFailed
    case other
}

/// One session error: the text and its language-independent kind are a
/// SINGLE fact (M2 D5) — written together, removed together, never a
/// text without a cause or a cause without a text.
public struct SessionError: Equatable {
    public var kind: SessionErrorKind
    public var text: String
    public init(kind: SessionErrorKind, text: String) {
        self.kind = kind
        self.text = text
    }
}

@MainActor
public final class AppModel: ObservableObject {

    public enum Phase: Equatable {
        case unpaired
        /// Cold start with stored lastServer/lastDevice hints: renders
        /// the project navigation shell + connecting banner — NEVER the
        /// pairing UI and never any session content (grant unverified).
        case restoring
        /// Pairing invite sent; the server defers the initialize reply
        /// until the desktop approves (P2 pending-oneshot).
        case pairingWaitingApproval
        case connected
        case unreachable(String)
    }

    /// One row the chat renders — stable ids, identical texts stay
    /// distinct rows.
    public enum ChatRow: Identifiable {
        /// `key` is the merge key (`m:<messageId>:<occurrence>` /
        /// `c:<blockId>`) — NOT the bare message id.
        case history(Wire.HistoryRow, key: String)
        case live(SyncEngine.TimelineItem)
        case stream(id: String, kind: String, text: String)

        public var id: String {
            switch self {
            case let .history(_, key): return "hist:" + key
            case let .live(item): return "live:" + item.id
            case let .stream(id, _, _): return "stream:" + id
            }
        }
    }

    @Published public var phase: Phase = .unpaired
    /// T5: foreground drop, foreground ping failure and unacknowledged
    /// subscription commands share ONE single-flight recovery with this
    /// continuous-failure budget (product constant, not a measured
    /// value); success resets it.
    public static let recoveryBudget = 2
    /// Continuous recovery failures (published so tests observe the
    /// budget absorption as an EVENT, never a timing sample).
    @Published public private(set) var recoveryFailures = 0
    @Published public var serverHost: String = ""
    @Published public var deviceName: String = ""
    @Published public var deviceId: String = ""
    @Published public var grantedProjects: [Wire.ProjectSummary] = []
    /// Legacy per-project row facade, retained for existing consumers.
    /// It contains the loaded rows of the directory in server order — never
    /// a copy of rows the phone has not read.
    @Published public var sessions: [String: [Wire.SessionSummary]] = [:]
    /// One state unit per activated project scope (M4 §5.5.2). This is
    /// the single physical store of every directory fact: the published
    /// tables below are PURE read-only computed projections over it,
    /// observed through this dictionary's own `@Published` fire. Every
    /// production write lands directly on the unit of its project — the
    /// write-through setter side of these projections no longer exists,
    /// so no flat write can lazily create a unit.
    @Published private(set) var projectDirectories: [String: ProjectDirectoryState] = [:]
    /// Complete server ordering per project as proven by session/window.
    /// Read-only projection of the directory units (§5.5.1).
    public var sessionOrder: [String: [String]] {
        directoryProjection(\.order)
    }
    /// Loaded rows by session id. Row rendering uses this O(1) lookup;
    /// consumers must not scan project arrays to find one row. This cache
    /// stays a flat cross-project table keyed by session id (§5.5.2 全局项).
    @Published public private(set) var sessionRowsById: [String: Wire.SessionSummary] = [:]
    /// Number of ids of `sessionOrder` whose rows are currently loaded.
    /// Sparse rows do not make later loaded rows invisible or count as
    /// missing themselves. Read-only projection of the directory units.
    public var sessionDirectoryLoadedCounts: [String: Int] {
        directoryProjection(\.loadedCount)
    }
    /// True when every id in the complete ordering has a loaded row.
    /// Read-only projection of the directory units.
    public var sessionDirectoryComplete: [String: Bool] {
        directoryProjection(\.complete)
    }
    /// O(1) row lookup for id-rendered session directory rows.
    public func sessionSummary(for sessionId: String) -> Wire.SessionSummary? {
        sessionRowsById[sessionId]
    }
    /// Per-project session-list read failures (business errors — they
    /// never mark the connection dead and never hide behind silence).
    @Published public var projectListErrors: [String: String] = [:]
    /// Per-row business failures keyed by project and session id. These
    /// stay on the affected row only and are never multiplexed onto the
    /// project list or pagination error surfaces.
    @Published public private(set) var sessionRowErrors: [String: [String: String]] = [:]
    /// Latest targeted summaries of sessions whose project list is not
    /// visible but whose chat subscription remains live.

    /// Business failure of the hidden-session targeted summary read,
    /// keyed by session id. Automatic catalog handling never rereads an
    /// id present here; the chat's retry is the only re-entry.
    @Published public private(set) var hiddenSessionErrors: [String: String] = [:]
    /// Row-label accessor for one targeted row failure.
    public func sessionRowError(projectKey: String, sessionId: String) -> String? {
        sessionRowErrors[projectKey]?[sessionId]
    }
    /// `projectKey` → `project/config` model options.
    @Published public var projectModels: [String: Wire.RemoteProjectConfig] = [:]
    @Published public var runningSessions: Set<String> = []
    @Published public var questionCount: [String: Int] = [:]
    @Published public var engines: [String: SyncEngine] = [:]
    /// Fullscreen worker detail per session/task (iphone-loading-design
    /// §5): revision-guarded worker/get results, remembered tab, unread
    /// result badge. Lifetime follows the panel caches (cleared with
    /// them on revocation/identity change).
    @Published public var workerDetails: [String: [String: WorkerDetailEntry]] = [:]
    /// Closed activity segments per session/task (§6 分段，不清除).
    /// Entries already received NEVER leave this archive except through
    /// project revocation or identity wipe; the open segment is the
    /// live engine itself, rendered directly.
    @Published public var workerArchives: [String: [String: WorkerArchive]] = [:]
    /// History rows keyed for rendering; `historyItems` underneath keeps
    /// each row's merge key + sort so pages merge/replace by identity
    /// like the desktop reducer — never by text equality.
    @Published public var history: [String: [Wire.HistoryRow]] = [:]
    /// Merge rows of the accepted pages per session — a projection of the
    /// `HistWindow` units they belong to (§5.5.4), never a second copy:
    /// the setter reconciles every key back into its window, creating
    /// the window when a write precedes any paging demand.
    private var historyItems: [String: [HistItem]] {
        get {
            var out: [String: [HistItem]] = [:]
            for (key, window) in windows {
                if let items = window.items { out[key] = items }
            }
            return out
        }
        set {
            var keys = Set(windows.keys)
            keys.formUnion(newValue.keys)
            for key in keys {
                if windows[key] == nil, newValue[key] != nil {
                    windows[key] = HistWindow()
                }
                windows[key]?.items = newValue[key]
            }
        }
    }

    @Published public var historyCursors: [String: UInt64] = [:]
    @Published public var historyHasMore: [String: Bool] = [:]
    /// Unanswered commands per session / per project (create) — derived
    /// from DraftStore, so it survives relaunch.
    @Published public var unknownBySession: [String: [PendingOp]] = [:]
    @Published public var unknownCreates: [String: [PendingOp]] = [:]
    @Published public var lastError: String?
    /// Notification capability of the connected daemon as `notify/status`
    /// reports it (plan stop-notifications): rendered verbatim in
    /// settings — never a client-side guess.
    @Published public var notifyStatus: Wire.NotifyStatusResult?
    /// The local notification permission as the phone's system reports
    /// it, refreshed with every foregrounding and after the explicit
    /// enable flow. Values mirror UNAuthorizationStatus as strings.
    @Published public var notificationPermission: String = "unknown"
    /// APNs REGISTRATION failure — deliberately NOT the permission
    /// field: a registration error must never masquerade as (or
    /// overwrite) the system permission truth (errata round 5).
    @Published public var pushRegistrationError: String?
    /// The navigation target of a notification tap (normal or cold
    /// start): the opaque locator ids, consumed exactly once by the UI —
    /// never a "latest session" guess.
    @Published public var pendingNotificationRoute: (projectKey: String, sessionId: String)?
    /// The validated tap target, published exactly once when the live
    /// catalog proves it — the view NAVIGATES on this, it never
    /// decides validity itself.
    @Published public var validatedNotificationRoute: (projectKey: String, sessionId: String, session: Wire.SessionSummary)?
    /// A notification tap that could not be routed (session gone or
    /// project revoked): reported honestly instead of misrouting.
    @Published public var notificationRouteError: String?
    /// Determinate subscription failure per session (driver terminal):
    /// shown inside that session's chat with manual retry — never a
    /// forever "正在接入" and never bleeding into other sessions. UI
    /// branching and retry semantics key off the kind — never off the
    /// translated text, so a locale change can never change what a
    /// button does or what clears.
    @Published public var sessionErrors: [String: SessionError] = [:]
    /// Business errors of THIS session's own commands (send/stop/
    /// answer failures and outcome-unknown notices): they render ONLY
    /// inside their owning session's chat — a failure of session A
    /// never pollutes session B's screen (§5.4).
    @Published public var opErrors: [String: String] = [:]
    /// The per-call confirmation of ONE create attempt: the exact id
    /// plus the summary row the confirmed reply itself carries.
    /// Navigation into the new session uses THIS value — never a
    /// lookup in list truth (a list that already reflects archival
    /// elsewhere may lawfully omit the row) and never a GLOBAL
    /// most-recent record: an overlapping create B must never navigate
    /// to A's session (§8.3a: 按该次调用返回值携带摘要/身份).
    public struct CreateConfirmation: Equatable {
        public let sessionId: String
        public let summary: Wire.SessionSummary
    }

    /// User-visible recovery state of one create op whose session id the
    /// server accepted but whose authoritative row is not yet navigable.
    /// It is keyed by the exact create op, never merged into the unknown-
    /// create resend path: every recovery action is a targeted read of this
    /// same session id and can never create a second session.
    public struct CreateRecovery: Identifiable, Equatable {
        public let opId: String
        public let projectKey: String
        public let prompt: String
        public let sessionId: String
        /// Business error of the accepted partial create, when there was one.
        public let serverError: String?
        /// Failure of the latest targeted `session/list[sessionId]` read.
        public let readError: String?
        /// The latest targeted read proved a row exists.
        public let rowAvailable: Bool
        /// The latest targeted read proved the directory entry is gone.
        public let gone: Bool

        public var id: String { opId }

        public init(opId: String, projectKey: String, prompt: String,
                    sessionId: String, serverError: String? = nil,
                    readError: String? = nil, rowAvailable: Bool = false,
                    gone: Bool = false) {
            self.opId = opId
            self.projectKey = projectKey
            self.prompt = prompt
            self.sessionId = sessionId
            self.serverError = serverError
            self.readError = readError
            self.rowAvailable = rowAvailable
            self.gone = gone
        }
    }

    /// Accepted-create recovery entries by the exact operation id.
    @Published public private(set) var createRecoveries: [String: CreateRecovery] = [:]
    /// Write-generation scope under which each accepted create was minted.
    /// The scope deliberately does not retain the native client: explicit
    /// rereads always use the live connection and reauthenticate the grant.
    private var createRecoveryContexts: [String: Int] = [:]
    /// Targeted reads already in flight, keyed by their exact create op so
    /// independent prompts never block or consume each other's result.
    private var createRecoveryReads: Set<String> = []

    private enum CreatedSessionReadOutcome {
        case row(Wire.SessionSummary)
        case gone
        case failure(String)
        case invalid
    }

    /// Read-only for tests/introspection; mutations happen only inside
    /// the model. The death paths must nil it SYNCHRONOUSLY so no
    /// dead client's late reply can pass an identity check.
    public private(set) var client: (any ServerConnection)?
    private var device: DeviceIdentity?
    private let store: any SecretStore
    private let drafts: DraftStore
    /// How a connection is born — production builds a real
    /// `KernelClient`; tests inject a scripted connection.
    private let makeConnection: (String) throws -> any ServerConnection
    private var notifyTask: Task<Void, Never>?
    /// Events that arrive before their session's snapshot lands are held
    /// and replayed at `installSnapshot` (desktop `held`/`release`), so
    /// create/attach can never drop an event that raced the reply.
    /// In-flight attach operations per session (uuid keys). Attach and
    /// detach for ONE session serialize against each other: server
    /// dispatch is parallel, so wire order is NOT execution order —
    /// the only correct guarantee is to wait for the previous
    /// operation's reply before issuing the next one.
    /// Per-session subscription driver (plan §2): owners are the
    /// persistent view/create intent or one-shot audit probes; `actual`
    /// is the single in-flight-or-settled subscription state. At most
    /// one subscription RPC per session is ever in flight, intent
    /// reversals never stack inverse commands, and `snapshotNeeds`
    /// counts unconsumed fresh-snapshot demands (resync/lagged) — each
    /// dispatched attach consumes exactly one.
    enum SubActual: Equatable {
        case detached, attaching, attached, detaching
    }
    struct SubState {
        /// owner key → one-shot (audit probes release themselves).
        var owners: [String: Bool] = [:] {
            didSet {
                if owners != oldValue { lease = UUID() }
            }
        }
        /// Owner-intent generation: leave followed by re-entry never
        /// authenticates a point read started for the previous lease.
        var lease = UUID()
        var actual: SubActual = .detached
        var snapshotNeeds = 0
        /// Consecutive failed attaches; two in a row stop the driver
        /// until the user acts or catalog facts change (T5).
        var failures = 0
        /// Terminal state a stopped driver landed on (determinate
        /// error/owned/not-hosted) — the chat shows it with a manual
        /// retry/open instead of a spinner forever.
        var terminal: String?
        /// Language-independent kind of the terminal state — set together
        /// with `terminal`, read for every branching decision.
        var terminalKind: SessionErrorKind?
    }
    var subs: [String: SubState] = [:]
    /// attach/detach bookkeeping is entirely inside `subs`; the name is
    /// kept so tests can observe in-flight operations.
    private var detaching: [String: Set<UUID>] = [:]
    private var attaching: [String: Set<UUID>] = [:]
    /// >0 while a `session/create` request is in flight — events of the
    /// not-yet-known sessionId are held too.
    private var creating = 0
    private var held: [Wire.SessionEventNotification] = []
    private var resyncing = Set<String>()
    /// Sessions the UI is/was viewing: re-attached after a reconnect
    /// (their old engines are discarded — they would never re-attach).
    private var viewedSessions = Set<String>()
    /// Session→project routing of the verified catalog — read-only
    /// outside (the picker pins its generation on it).
    public private(set) var projectOf: [String: String] = [:]
    private var reconnecting = false
    /// Last known foreground state — automatic recovery only runs for a
    /// foreground app; background drops wait for the next activation.
    public private(set) var appInForeground = true
    /// False only when the scene is actually in the BACKGROUND (not
    /// merely inactive mid-transition): the live channel's local alerts
    /// are a foreground surface — the daemon's deterministic-failure
    /// fallback is foreground-only by product decision (v3), and APNs
    /// delivery is unaffected because routing never looks here.
    public private(set) var sceneInBackground = false
    /// Connection-generation guard: every operation that switches the
    /// client increments it; an in-flight adopt from an older generation
    /// can never resurrect a superseded pairing/connection.
    /// Connection epoch — read-only outside: the model picker pins its
    /// admission generation on it (any reconnect/revocation bumps it).
    public private(set) var connEpoch = 0
    /// Ops whose request is still in flight on a live connection. They
    /// are NOT "结果未知" yet — the UI shows 发送中 and refuses resend;
    /// only a drop/error/outcome moves them out of this set.
    @Published public private(set) var inFlight: Set<String> = []
    /// Test-only view of in-flight op ids.
    public var debugInFlight: Set<String> { inFlight }
    public var debugProjectOf: [String: String] { projectOf }

    /// Serializes catalog refreshes: an older in-flight refresh can
    /// never overwrite the results of a newer one.
    private var catalogGeneration = 0

    /// `connectionFactory` maps the ws URL to a connection — production
    /// uses `KernelClient`; tests inject fakes. `userDefaults` carries
    /// only the non-secret last-server hint; tests inject a private
    /// in-memory store so nothing touches the real defaults domain.
    /// `draftStorage` (test-only) replaces the draft store's backing
    /// with the given key-value store — when nil the draft suite is
    /// constructed exactly as production does.
    public init(
        store: any SecretStore = MemorySecretStore(),
        draftSuite: String = "ruagent.mobile.drafts",
        draftStorage: (any KeyValueStore)? = nil,
        userDefaults: any KeyValueStore = UserDefaults.standard,
        connectionFactory: @escaping (String) throws -> any ServerConnection = { url in
            guard let u = URL(string: url) else { throw KernelError.disconnected }
            return KernelClient(url: u)
        }
    ) {
        self.store = store
        if let draftStorage {
            drafts = DraftStore(storage: draftStorage)
        } else {
            drafts = DraftStore(suite: draftSuite)
        }
        defaults = userDefaults
        makeConnection = connectionFactory
    }

    private let defaults: any KeyValueStore

    // MARK: connection lifecycle

    /// Enter the restoring shell (cold start with stored hints). The
    /// shell shares the connected NavigationStack, so a fast reconnect
    /// never rebuilds navigation or drops drafts.
    public func beginRestoring() {
        if phase == .unpaired {
            phase = .restoring
        }
    }

    public func pair(host: String, pairing: PairingString) async {
        guard let url = PairingString.wsURL(host: pairing.host ?? host) else {
            lastError = "主机名无效"
            return
        }
        let serverHost = pairing.host ?? host
        guard let client = try? makeConnection(url.absoluteString) else {
            lastError = "无法建立连接"
            return
        }
        let epoch = { connEpoch += 1; return connEpoch }()
        pairingClient = client
        phase = .pairingWaitingApproval
        do {
            let identity = try await Pairer.redeem(
                client: client,
                pairing: pairing,
                clientInfo: .init(
                    name: "ruagent-iphone",
                    version: "0.1.0",
                    deviceName: deviceName.isEmpty ? nil : deviceName))
            // A newer pair/unpair/reconnect/cancel superseded this
            // attempt BEFORE any credential side effect — the stale
            // reply must neither adopt nor persist a token.
            guard epoch == connEpoch else {
                client.detach()
                return
            }
            // Persist BEFORE declaring connected: a token we failed to
            // store cannot reconnect — report instead of a one-shot
            // session.
            try store.save("token.\(serverHost).\(identity.deviceId)",
                           value: identity.deviceToken)
            guard epoch == connEpoch else {
                client.detach()
                return
            }
            pairingClient = nil
            adopt(client: client, host: serverHost, identity: identity)
        } catch {
            // Every failure path is epoch-guarded: an error that belongs
            // to a superseded attempt must not rewrite the phase the
            // newer connection earned, and its client must not stay
            // half-open.
            client.detach()
            guard epoch == connEpoch else { return }
            switch error {
            case KernelError.disconnected:
                phase = .unpaired
                lastError = "连接中断，配对未完成"
            case let KernelError.rpc(code, message, _):
                phase = .unpaired
                lastError = code == -32602
                    ? "配对码错误或已过期" : "配对被拒绝：\(message)"
            case let SecretStoreError.osStatus(status):
                phase = .unpaired
                lastError = "凭据保存失败（\(status)）——未保存配对"
            default:
                phase = .unpaired
                lastError = "配对失败：\(error.localizedDescription)"
            }
        }
    }

    /// Reconnect a stored device (launch, foreground resume, manual
    /// retry, or after a drop). Single-flight: a second call while one
    /// is in progress is a no-op, so a slow reply can never overwrite a
    /// newer identity. serverHost/deviceId stay put while connecting so
    /// the retry address isn't lost.
    public func reconnect(host: String, deviceId: String) async {
        guard !reconnecting else { return }
        reconnecting = true
        await runReconnect(host: host, deviceId: deviceId)
        reconnecting = false
        if chainRecovery {
            chainRecovery = false
            // The initial-connect failure asked for the bounded chain,
            // but the chain may only judge AFTER this run released the
            // single-flight flag (attemptRecovery guards !reconnecting
            // — firing it mid-run is a guaranteed no-op, which is what
            // produced the dead stop after exactly one attempt).
            attemptRecovery(cause: "连接失败")
        }
    }

    /// Set by runReconnect's initial-connect failure path; consumed by
    /// the single-flight wrapper AFTER reconnecting is released.
    private var chainRecovery = false

    private func runReconnect(host: String, deviceId: String) async {
        let epoch = { connEpoch += 1; return connEpoch }()
        // Keep the current client notifications out of the state path
        // while we switch: detach first, then adopt. serverHost/deviceId
        // are set NOW (before the attempt) so a failed first connect
        // still leaves the retry address for Settings/scenePhase.
        notifyTask?.cancel()
        client?.detach()
        client = nil
        pairingClient?.detach()
        pairingClient = nil
        // The old connection is superseded NOW — its engines/grant
        // verification die with it, not at some later adopt: rows,
        // panels, questions and the composer-adjacent state must be
        // masked immediately (cold reconnect, manual retry, server
        // switch alike), so nothing unverified can be tapped while the
        // replacement connection is in flight. Data caches survive for
        // same-identity restore (T4) — hidden, not destroyed.
        if !engines.isEmpty || !grantVerified.isEmpty {
            // Every worker activity segment closes BEFORE the engines
            // die (§6 已收到的不删), and every in-flight detail read is
            // voided — its reply belongs to the superseded connection.
            invalidateConnectionTruth()
            // Same hard-break contract as socketDropped/adopt: the next
            // page is a full authoritative replacement, never a merge
            // with the old connection's truth.
            var bumped: [String: HistWindow] = [:]
            for (key, value) in windows {
                var window = value
                // The break discards the old generation's demands WHOLE
                // (§8.3: 重连先 newest — 上一代排队的 older 绝不能借
                // revision 数字存活偷跑); the replacement re-arms its
                // own newest read at installSnapshot.
                bumpWindowRevision(sessionId: key, &window)
                window.forceReplace = true
                bumped[key] = window
            }
            windows = bumped
            panelEpoch += 1
            let stalePanelOps = panelRequests
            panelRequests = [:]
            panelLoading = [:]
            // In-flight panel reads are voided with the connection —
            // their sessions show the error honestly instead of
            // spinning forever.
            // Keys are "sessionId:panel" composite strings (panelBegin).
            for key in stalePanelOps.keys {
                let parts = key.split(separator: ":", maxSplits: 1)
                guard parts.count == 2 else { continue }
                panelErrors[String(parts[0]), default: [:]][String(parts[1])] = "连接已断开，请重试"
            }
        }
        if serverHost.isEmpty {
            serverHost = host
            self.deviceId = deviceId
        }
        guard let url = PairingString.wsURL(host: host) else {
            phase = .unreachable("主机名无效")
            return
        }
        let token: String
        do {
            guard let stored = try store.read("token.\(host).\(deviceId)")
            else {
                // Credential truly absent (revoked/unpaired elsewhere).
                clearServerState(host: host, deviceId: deviceId)
                phase = .unpaired
                return
            }
            token = stored
        } catch {
            // A Keychain read failure (locked device etc.) is NOT an
            // absence of the token: keep credentials, report, retryable.
            lastError = "读取凭据失败：\(error.localizedDescription)"
            phase = .unreachable("凭据暂不可用")
            return
        }
        guard epoch == connEpoch else { return }
        guard let client = try? makeConnection(url.absoluteString) else {
            phase = .unreachable("无法建立连接")
            return
        }
        do {
            _ = try await client.connect(
                clientInfo: .init(name: "ruagent-iphone", version: "0.1.0",
                                  deviceName: deviceName.isEmpty ? nil : deviceName),
                deviceToken: token, redeem: nil)
            // Superseded while connecting — never resurrect the old path.
            guard epoch == connEpoch else {
                client.detach()
                return
            }
            adopt(client: client, host: host,
                  identity: DeviceIdentity(deviceId: deviceId, deviceToken: token))
        } catch let KernelError.rpc(_, message, data)
        where data?.code.rawValue == "DEVICE_REVOKED" || data?.code.rawValue == "NOT_AUTHORIZED" {
            client.detach()
            guard epoch == connEpoch else { return }
            // The server says the token is dead: clear credentials and
            // every cached fact of this server (§4.3), land on pairing.
            lastError = "设备授权已撤销：\(message)"
            clearServerState(host: host, deviceId: deviceId)
            phase = .unpaired
        } catch {
            client.detach()
            guard epoch == connEpoch else { return }
            recoveryFailures += 1
            phase = .unreachable("连接失败：\(error.localizedDescription)")
            // An initial connect/initialize failure is the same class
            // of transient transport failure as a socket drop: the
            // bounded chain applies — retry within the budget, then
            // STOP (never a dead stop after a single attempt, never an
            // unbounded loop). The chain starts in the single-flight
            // wrapper AFTER reconnecting is released.
            chainRecovery = true
        }
    }

    /// Whether the failure banner may offer the manual retry: after the
    /// bounded continuous failures the model stops on its own and only
    /// a user action re-arms recovery (T5).
    public var recoveryExhausted: Bool {
        recoveryFailures >= Self.recoveryBudget
    }

    /// Manual retry from the unreachable banner: re-arms the budget.
    public func retryRecovery() {
        recoveryFailures = 0
        reconnectNow()
    }

    /// The in-flight pairing connection (before adopt) — cancelling
    /// the pair detaches it, which frees the server-side pending redeem
    /// at once instead of letting it sit until the invite expires.
    private var pairingClient: (any ServerConnection)?

    /// User cancels/leaves while the redeem is parked for approval:
    /// supersede the attempt and drop the socket — the daemon cancels
    /// the pending request on EOF, the invite returns to its short TTL.
    public func cancelPairing() {
        guard phase == .pairingWaitingApproval else { return }
        connEpoch += 1
        pairingClient?.detach()
        pairingClient = nil
        phase = .unpaired
    }

    /// A new live connection. Local state is rebuilt from the server:
    /// engines/history/historyItems of the old connection are gone for
    /// good (they would never re-attach; identity-scoped drafts are
    /// keyed per server+device so nothing bleeds across identities),
    /// viewed sessions re-attach and re-page, pending ops get verified
    /// against the fresh truth.
    private func adopt(client: any ServerConnection, host: String, identity: DeviceIdentity) {
        // Identity is (serverHost, deviceId): a DIFFERENT server or
        // device wipes every cached fact — session ids, project keys and
        // histories are only meaningful within one identity's scope.
        let sameIdentity = host == serverHost
            && identity.deviceId == (device?.deviceId ?? deviceId)
            && !serverHost.isEmpty
        self.client = client
        device = identity
        serverHost = host
        deviceId = identity.deviceId
        defaults.set(host, forKey: "ruagent.lastServer")
        defaults.set(identity.deviceId, forKey: "ruagent.lastDevice")
        phase = .connected
        // A new identity-verified connection: the one registration
        // driver re-decides (rotation upload via the cached token,
        // capability-only report for plain builds, or a fresh system
        // registration request) — the capability report allowance
        // resets per connection.
        capabilityReported = false
        readyDriven = false
        drivePushRegistration()
        attaching = [:]
        detaching = [:]
        creating = 0
        held = []
        resyncing = []
        // Per-connection transport state of every directory unit resets
        // through the unit itself (§5.5.2 resetTransport): session/list
        // reads of the dead connection can never reply here, page reads
        // are cancelled, row reads cancel and their waiters resume, and
        // every freshness fact of the old connection voids. Visibility,
        // entry demand, the surface owner and the published ordering
        // SURVIVE reconnect — the verifying pass re-reads them. The
        // read generation re-mints from the never-reset global clock:
        // a dead connection's in-flight reply can never match. A
        // cross-identity switch destroys the units wholesale below, so
        // the transport reset applies to the same-identity path only.
        if sameIdentity {
            resetDirectoryTransport()
        }
        // Config reads are per-connection requests too: an in-flight
        // read of the dead connection can never reply here — the slot
        // must not strangle the replacement connection's dispatch
        // (§8.3: 同身份重连 config 可重取).
        configReadsInFlight = [:]
        resetCatalogFlight()
        // T4: engines die with the connection always. Same-identity
        // history windows, panel caches AND the session→project routing
        // knowledge SURVIVE as paint-first cache — hidden until the
        // grant verifies on this connection, then rendered stale and
        // re-fetched once when visible. A different identity or a
        // revocation still wipes everything (clearServerState/dropProject).
        harvestAllEngineEntries(engines)
        voidWorkerDetailRequests()
        engines = [:]
        // In-flight lookback reads of the dead connection void; the
        // merged lookback state survives a same-identity switch as
        // paint-first cache exactly like the details and archives, and
        // dies with everything else on a cross-identity switch below.
        voidWorkerLookbackInFlights()
        if !sameIdentity {
            // A cross-identity switch destroys every scope whole in the
            // fixed teardown order (§5.5.5 adopt — the same order as
            // clearServerState). The transcript-scoped session set is
            // collected FIRST, before anything is destroyed: it is the
            // union of every session key any transcript projection knows
            // about, because dropTranscript is the single path that
            // retires all six transcript projections and it can only
            // serve the sessions it is handed. Wiping `windows` ahead of
            // this collection — the defect this ordering replaces —
            // stranded `historyWindowRevisions` and the per-end failure
            // latches of exactly those sessions.
            let transcriptSessions = Set(windows.keys)
                .union(history.keys)
                .union(historyCursors.keys)
                .union(historyHasMore.keys)
                .union(historyWindowRevisions.keys)
                .union(historyFailedEnds.keys)
                .union(historyStale)
            // ① Directory units lose their transport tasks and waiter
            // continuations; ② worker windows cancel their reads and
            // reconcile loops; ③ every transcript scope dies with all of
            // its published projections; ④ the non-unit remainder.
            destroyAllDirectoryUnits()
            dropWorkerWindowState(sessions: Array(workerWindows.keys))
            workerWindows = [:]
            for sessionId in transcriptSessions {
                dropTranscript(sessionId: sessionId)
            }
            workerCardsDropAll()
            workerLookbacks = [:]
            workerLookbackExposed = [:]
            workerLookbackExposureEpochs = [:]
            workerLookbackProjects = [:]
            // A different device/server must never inherit the previous
            // identity's push switch memory — the first registration of
            // the NEW device writes its own initial preference.
            pushSwitchCache = nil
            subs = [:]
            panelData = [:]
            panelErrors = [:]
            projectOf = [:]
            staleWorkerCache = []
            workerCacheRevision = [:]
            staleMemoryCache = []
            staleWorkerDetails = [:]
            planBodyStamps = [:]
            unknownBySession = [:]
            unknownCreates = [:]
            createRecoveries = [:]
            createRecoveryContexts = [:]
            unknownProjects = []
            configDemand = []
            configReadsInFlight = [:]
            workerDetails = [:]
            workerArchives = [:]
            workerDetailRevisionsInFlight = [:]
            workerPageMemoryStore = [:]
            openWorkerTasks = [:]
            pendingHints = [:]
            sessionErrors = [:]
            sessionRowErrors = [:]
            opErrors = [:]
            viewedSessions = []
            sessions = [:]
            sessionRowsById = [:]
            configRevalidated = [:]
            projectModels = [:]
        }
        subs = subs.mapValues { sub in
            var sub = sub
            sub.actual = .detached
            return sub
        }
        panelEpoch += 1
        var bumped: [String: HistWindow] = [:]
        for (key, value) in windows {
            var window = value
            // A connection switch is a hard break: the next page is a
            // full authoritative replacement, never an incremental merge
            // — undo-deleted rows of the old truth must not survive.
            // The break also discards the previous generation's demands
            // whole (§8.3): a queued older of the dead connection must
            // never be re-issued ahead of the replacement's newest read.
            bumpWindowRevision(sessionId: key, &window)
            window.forceReplace = true
            bumped[key] = window
        }
        windows = bumped
        grantVerified = []
        catalogReady = false
        notificationRead = nil
        // Failure evidence belongs to the connection it was recorded
        // on: every replacement — including
        // a same-identity foreground reconnect — starts clean, or a
        // healed list's success would race the dead socket's error and
        // a click would conclude from a fact that no longer exists.
        // The staged click itself survives (it is re-validated against
        // the new connection's proof).
        projectListErrors = [:]
        // Parked attach waiters of the dead connection resume with the
        // (detached) state — their callers re-drive through the new
        // connection instead of hanging on a continuation forever.
        let parkedWaiters = attachWaiters
        attachWaiters = [:]
        for (sessionId, waiters) in parkedWaiters {
            let state = subs[sessionId] ?? SubState()
            for waiter in waiters { waiter(state) }
        }
        historyStale.formUnion(historyItems.keys)
        panelRequests = [:]
        panelLoading = [:]
        // Connection switch: every outstanding worker-rows ticket of the
        // dead connection is epoch-voided even if no callback arrives;
        // still-demanded cards re-read on the new connection exactly once.
        workerCardsConnectionReplaced()
        subscribeNotifications(client)
        Task { await self.afterConnect(client) }
    }

    private func afterConnect(_ client: any ServerConnection) async {
        // Restore the persistent view intents BEFORE the catalog pass:
        // the moment project/list verifies this session's project the
        // driver attaches/pages — a slow or failing OTHER project never
        // delays an already-verified session's recovery.
        for sessionId in viewedSessions {
            var sub = subs[sessionId] ?? SubState()
            sub.owners["view"] = true
            sub.terminal = nil
                sub.terminalKind = nil
            sub.failures = 0
            subs[sessionId] = sub
        }
        await refreshCatalog(client)
        guard self.client === client else { return }
        if !catalogReady {
            // The catalog never proved anything even though the socket
            // is technically alive (a business-level catalog failure).
            // End the connection: the teardown's socketDropped counts
            // the failed cycle EXACTLY ONCE and drives the same bounded
            // single-flight recovery — counting here too would double-
            // charge one failure and halve the real budget.
            client.detach()
            return
        }
        // A COMPLETE usable recovery: connect + verified catalog.
        recoveryFailures = 0
        guard self.client === client else { return }
        await auditPending(client)
        await refreshNotifyStatus(client)
        // A token Apple issued while the socket was down is uploaded
        // now — the connection just proved this device's identity and
        // rotation must never be stranded on a dead socket.
        if let token = pendingPushToken {
            await uploadPushToken(token)
        }
    }

    /// The daemon's notification capability truth (`notify/status`) —
    /// APNs configured or not, this device's registration and switch.
    /// The UI never assumes: everything it shows comes from this result.
    public func refreshNotifyStatus(_ client: (any ServerConnection)? = nil) async {
        let client = client ?? self.client
        guard let client else { return }
        do {
            let status = try await client.request(
                method: "notify/status",
                as: Wire.NotifyStatusResult.self)
            guard self.client === client else { return }
            applyNotifyStatus(status)
        } catch {
            // An old or degraded daemon without the method is honest
            // "no push capability" — the settings row says so.
            guard self.client === client else { return }
            notifyStatus = nil
        }
    }

    /// THE funnel every server-reported notification status passes.
    /// The automatic registration drive fires exactly once per
    /// connection, on the edge where the daemon's push capability
    /// becomes known-ready while it was not before: pairing, a slow
    /// reconnect and a late status read all converge here, so the user
    /// never needs to re-foreground or tap twice for the first
    /// registration (the permission facts and the connection are the
    /// driver's own gates — either order of their arrival ends in the
    /// same single registration request, and the token callback is a
    /// result, never a trigger).
    private func applyNotifyStatus(_ status: Wire.NotifyStatusResult) {
        let wasReady = apnsState == "ready"
        notifyStatus = status
        if !wasReady, apnsState == "ready", !readyDriven {
            readyDriven = true
            drivePushRegistration()
        }
    }

    /// Whether this connection already auto-drove on its ready edge.
    private var readyDriven = false

    /// Whether a live, verified connection exists — the registration
    /// gate needs this fact without exposing the transport object.
    public var isConnected: Bool { client != nil }

    /// Test seam for the cold-tap bus: routes a tap exactly as the app
    /// delegate would (validation happens at consumption, never at
    /// staging time).
    public func stageNotificationTap(projectKey: String, sessionId: String) {
        routeNotificationTap(projectKey: projectKey, sessionId: sessionId)
    }

    /// Records the token Apple issued. The upload to the daemon happens
    /// only once a connection proves this device's identity: a token
    /// arriving before a (re)connect is cached HERE, not dropped —
    /// rotation coverage is exactly the foreground re-registration plus
    /// this cache.
    public func notePushToken(_ token: String) {
        // The registrar result clears the registration error — a fresh
        // token IS the recovery evidence.
        pushRegistrationError = nil
        pendingPushToken = token
        if client != nil {
            Task { await uploadPushToken(token) }
        }
    }

    /// THE ONE registration driver (errata round 5): every entry —
    /// foregrounding, connect adoption, permission change, token
    /// callback — funnels HERE, so the decision is made in exactly one
    /// place and there is no feedback loop between callers. It never
    /// REQUESTS the system permission (only the explicit settings
    /// button may); it only reacts to facts:
    ///   - plain build → capability-only refresh (no token invented):
    ///     a plain install overwriting a push build reports its lost
    ///     capability to the server, the user's preference untouched;
    ///   - push build + authorized + connected + APNs ready → request
    ///     the system registration (idempotent; rotation coverage);
    ///   - anything else → nothing. Denial is not retried, system
    ///     dialogs are never triggered from here.
    public func drivePushRegistration() {
        guard let requestRegistration else { return }
        guard isConnected else { return }
        if !isPushBuild {
            // Exactly once per connection: plain builds never receive a
            // token callback, so without this their lost capability
            // would never reach the server.
            if !capabilityReported {
                capabilityReported = true
                Task { await reportPushCapabilityOnly() }
            }
            return
        }
        guard notificationPermission == "authorized"
            || notificationPermission == "provisional"
            || notificationPermission == "ephemeral" else { return }
        guard apnsState == "ready" else { return }
        requestRegistration()
    }

    /// The system registration call, injected by the app target
    /// (`UIApplication.shared.registerForRemoteNotifications`) — the
    /// library stays UIKit-free and headless-testable.
    public var requestRegistration: (() -> Void)?

    /// The system permission dialog, injected by the app target —
    /// invoked ONLY from `userRequestsNotificationPermission`, the one
    /// explicit user action. Never fired from drivers or reconnects.
    public var requestSystemPermission: (() async -> String)?

    /// The explicit settings button: asks the system ONCE, records the
    /// honest outcome, then hands control to the same single
    /// registration driver as every other trigger — the button is a
    /// trigger, never a parallel registration path. A denial is not
    /// retried and not re-asked automatically.
    public func userRequestsNotificationPermission() async {
        guard let requestSystemPermission else { return }
        let outcome = await requestSystemPermission()
        notificationPermission = outcome
        drivePushRegistration()
    }

    /// Whether THIS connection already reported a plain build's lost
    /// capability — reset on every adopt.
    private var capabilityReported = false

    /// Capability-only registration: no token exists on a plain build,
    /// and none is invented — the server clears the capability fact,
    /// keeps keys and the user's preference exactly as they are.
    private func reportPushCapabilityOnly() async {
        guard let client else { return }
        do {
            let status = try await client.request(
                method: "device/pushRegister",
                params: Wire.DevicePushRegisterParams(token: nil, enabled: pushSwitchCache ?? true, pushCapable: false),
                as: Wire.NotifyStatusResult.self)
            guard self.client === client else { return }
            applyNotifyStatus(status)
        } catch {
            // Capability reporting is best-effort truth maintenance:
            // the next connect retries. Never an error loop.
        }
    }

    /// The APNs system reported a registration failure: honest state,
    /// separate from the permission truth, no silent retry loop — the
    /// next foregrounding re-drives through the one driver.
    public func notePushRegistrationFailed(_ error: String) {
        pushRegistrationError = error
    }

    /// The latest token Apple issued, awaiting an authenticated upload.
    private var pendingPushToken: String?

    /// Uploads the APNs device token Apple issued. Idempotent: the same
    /// token only refreshes the switch; a rotated token replaces the
    /// registration (server-side, keyed by this connection's own
    /// authenticated device id).
    public func uploadPushToken(_ token: String) async {
        guard let client else { return }
        do {
            let status = try await client.request(
                method: "device/pushRegister",
                params: Wire.DevicePushRegisterParams(token: token, enabled: pushSwitchCache ?? true, pushCapable: isPushBuild),
                as: Wire.NotifyStatusResult.self)
            guard self.client === client else { return }
            notifyStatus = status
        } catch {
            guard self.client === client else { return }
            lastError = "推送注册上传失败，结果未知"
        }
    }

    /// The device owner's own push switch, persisted server-side
    /// (the choice survives reinstalls of either client).
    private var pushSwitchCache: Bool?
    /// Test-only visibility into the identity-scoped switch memory.
    var pushSwitchCacheForTesting: Bool? { pushSwitchCache }

    /// The synchronous routing decision of one staged notification tap
    /// (§5.5.7): every branch that can conclude WITHOUT the wire is
    /// decided here as a pure function of the model's facts — the async
    /// targeted read exists only for the `.read` outcome.
    public enum NotificationRouteDecision: Equatable {
        /// Nothing can be concluded yet: the catalog is not verified on
        /// a live connection, or the target project is not yet verified.
        case wait
        /// The target project is provably ungranted on the live catalog.
        case projectGone
        /// The target project's own session list provably failed.
        case listFailed
        /// The session's fresh row already authorizes navigation.
        case navigate(Wire.SessionSummary)
        /// The project is verified and healthy but the row is not fresh:
        /// exactly one targeted read decides — the async half.
        case read
    }

    /// Pure routing decision for one staged tap. `granted` is the live
    /// catalog's project keys; `freshRow` is non-nil exactly when the
    /// tap's session carries current navigation authority. Errors are
    /// only honest when they come from the LIVE verified catalog:
    /// offline or not-yet-loaded data means `.wait`, never revocation.
    public static func notificationRoute(
        projectKey: String, sessionId: String,
        connected: Bool,
        catalogReady: Bool,
        granted: Set<String>,
        verified: Bool,
        listFailed: Bool,
        freshRow: Wire.SessionSummary?
    ) -> NotificationRouteDecision {
        let liveProof = connected && catalogReady
        guard granted.contains(projectKey) else {
            return liveProof ? .projectGone : .wait
        }
        guard verified else { return .wait }
        if listFailed { return .listFailed }
        if let freshRow { return .navigate(freshRow) }
        return .read
    }

    /// Routes a notification tap (APNs or local) to exactly the session
    /// it came from. The locator ids are opaque — the server and the
    /// system produced them together, so a stale or revoked target is
    /// reported honestly instead of misrouting (plan decision: 过期目标
    /// 不误跳). Connection-less taps stage in `pendingNotificationRoute`
    /// and are consumed once a connection verifies.
    public func routeNotificationTap(projectKey: String, sessionId: String) {
        // Staged unconditionally: at a cold start the catalog has not
        // verified anything yet. Validation happens at consumption time
        // (the project list verifies first), where a dead/revoked
        // target becomes an honest error instead of a misroute.
        notificationRouteError = nil
        pendingNotificationRoute = (projectKey, sessionId)
        notificationRead = nil
        // The tap itself is a consumption trigger: when the verified
        // catalog is already complete the consumption finishes HERE —
        // warm clicks must never wait for some later list event.
        _ = consumeValidatedNotificationRoute()
    }

    /// Validates and consumes the staged route exactly once. Returns
    /// the target when it is provably valid — the project grant is
    /// verified AND the session exists in the verified list; a revoked
    /// project or a gone session yields the honest error and NEVER a
    /// fallback to another session (过期目标不误跳). `nil` with no
    /// error means the catalog has not verified yet — the caller
    /// retries on the next catalog change.
    public func consumeValidatedNotificationRoute() -> (projectKey: String, sessionId: String)? {
        guard let route = pendingNotificationRoute else { return nil }
        // Every synchronous branch is the pure decision (§5.5.7): the
        // model contributes only its facts, so the decision table is
        // testable without any drive at all.
        let freshRow: Wire.SessionSummary?
        if sessionDirectoryFreshIds[route.projectKey]?.contains(route.sessionId) == true,
           let row = sessionRowsById[route.sessionId], projectOf[row.id] == route.projectKey {
            freshRow = row
        } else {
            freshRow = nil
        }
        switch Self.notificationRoute(
            projectKey: route.projectKey, sessionId: route.sessionId,
            connected: isConnected,
            catalogReady: catalogReady,
            granted: Set(grantedProjects.map(\.key)),
            verified: grantVerified.contains(route.projectKey),
            listFailed: projectListErrors[route.projectKey] != nil,
            freshRow: freshRow) {
        case .wait:
            return nil
        case .projectGone:
            notificationRouteError = "通知指向的项目不可用（授权可能已撤销）"
            pendingNotificationRoute = nil
            return nil
        case .listFailed:
            // The TARGET's own session/list provably failed on this
            // connection: the honest terminal conclusion. No retry —
            // the user can click again when the project is healthy.
            notificationRouteError = "无法验证通知指向的会话（会话列表加载失败）"
            pendingNotificationRoute = nil
            return nil
        case let .navigate(row):
            pendingNotificationRoute = nil
            validatedNotificationRoute = (route.projectKey, route.sessionId, row)
            return route
        case .read:
            break
        }
        guard let client, notificationRead == nil else { return nil }
        let token = UUID()
        notificationRead = token
        Task {
            do {
                let rows = try await client.request(
                    method: "session/list",
                    params: Wire.SessionListParams(projectKey: route.projectKey, sessionIds: [route.sessionId]),
                    as: [Wire.SessionSummary].self)
                guard self.client === client, notificationRead == token,
                      pendingNotificationRoute != nil, grantVerified.contains(route.projectKey) else { return }
                notificationRead = nil
                pendingNotificationRoute = nil
                guard let row = rows.first(where: { $0.id == route.sessionId }) else {
                    notificationRouteError = "通知指向的会话已不存在"
                    return
                }
                validatedNotificationRoute = (route.projectKey, route.sessionId, row)
            } catch {
                guard self.client === client, notificationRead == token,
                      pendingNotificationRoute != nil, grantVerified.contains(route.projectKey) else { return }
                notificationRead = nil
                switch error {
                case KernelError.disconnected, KernelError.timedOut:
                    socketDropped(client)
                default:
                    pendingNotificationRoute = nil
                    notificationRouteError = "无法验证通知指向的会话（会话列表加载失败）"
                }
            }
        }
        return nil
    }

    private var notificationRead: UUID?

    /// Whether this binary was built as the push variant — injected by
    /// the app target from its compile-time PushCapability (the library
    /// cannot see the app target's compile conditions). Defaults false:
    /// unknown is honestly "not a push build".
    public var isPushBuild = false

    /// The daemon-side APNs truth as a display fact: unconfigured /
    /// incomplete / ready / error — the closed state the server reports,
    /// never a client-side guess. "Ready" means the daemon CAN push for
    /// registered devices; anything else means the live channel is the
    /// only surface and it works ONLY while the app is in the foreground.
    public var apnsState: String {
        guard let apns = notifyStatus?.apns else { return "unconfigured" }
        switch apns {
        case .unconfigured: return "unconfigured"
        case .incomplete: return "incomplete"
        case .ready: return "ready"
        case .error: return "error"
        }
    }

    public func setPushEnabled(_ enabled: Bool) async {
        pushSwitchCache = enabled
        guard let client else { return }
        do {
            let status = try await client.request(
                method: "device/pushEnabled",
                params: Wire.DevicePushEnabledParams(enabled: enabled),
                as: Wire.NotifyStatusResult.self)
            guard self.client === client else { return }
            notifyStatus = status
        } catch {
            guard self.client === client else { return }
            lastError = "推送开关设置失败，结果未知"
        }
    }

    /// After a reconnect we can only ever say what the server PROVES —
    /// never claim delivery (plan §8.3: same text in history only hints
    /// the op may have landed; a vanished target only means it ended,
    /// possibly on its own or by another client's action). Nothing is
    /// auto-cleared here: the record keeps 结果未知 and carries a hint
    /// the UI shows; only an explicit user action (resend/discard) or a
    /// real reply ever removes it.
    private func auditPending(_ client: any ServerConnection) async {
        for (key, ops) in pendingGroups() {
            for op in ops {
                guard self.client === client else { return }
                let hint = await pendingHint(op, key: key, client: client)
                guard self.client === client else { return }
                if let hint {
                    pendingHints[op.id] = hint
                }
            }
        }
    }

    /// Facts the server can prove about one unanswered op — or nil when
    /// nothing distinguishes it from "unknown".
    private func pendingHint(_ op: PendingOp, key: DraftKey,
                             client: any ServerConnection) async -> String? {
        switch op.kind {
        case .turnStart, .sessionCreate:
            // A same-text history row / same-title session only proves
            // the text exists somewhere — it can predate this send.
            return nil
        case .turnStop:
            guard let target = op.targetId else { return nil }
            guard let engine = await auditEngine(sessionId: key.sessionId, opId: op.id, client: client)
            else { return nil }
            guard self.client === client else { return nil }
            return engine.activeTurnId == target
                ? nil : "目标回合已结束（原因不明）"
        case .workerAnswer:
            guard let target = op.targetId else { return nil }
            guard let engine = await auditEngine(sessionId: key.sessionId, opId: op.id, client: client)
            else { return nil }
            guard self.client === client else { return nil }
            let stillPending = engine.questionOrder.contains {
                $0.storageId == target
            }
            return stillPending ? nil : "该提问已不在待回答列表（可能被他人回答或已取消）"
        }
    }

    /// UI-visible hints for pending records (`PendingOp.id → hint`).
    /// Facts only — they never turn 结果未知 into "sent".
    @Published public var pendingHints: [String: String] = [:]

    private func pendingGroups() -> [(DraftKey, [PendingOp])] {
        // 未决记录 (iphone-loading-design §3): enumerate the DraftStore
        // by (server, device) prefix — the SAME enumeration clearScope
        // performs — never the loaded session lists: the lazy catalog
        // does not read sessions of projects nobody opened, and their
        // pending ops still owe the user an answer.
        var out: [(DraftKey, [PendingOp])] = []
        let granted = Set(grantedProjects.map(\.key))
        for key in drafts.keys(serverHost: serverHost,
                               deviceId: device?.deviceId ?? "") {
            guard granted.contains(key.projectKey),
                  let draft = drafts.load(key), !draft.pending.isEmpty
            else { continue }
            out.append((key, draft.pending))
        }
        return out
    }

    /// Foreground resume (scenePhase → active): a dead socket reconnects
    /// directly; a live-looking socket gets ONE bounded liveness probe
    /// (WS ping on KernelClient). Both outcomes share the single-flight
    /// recovery — never a task group waiting on an uncancellable probe.
    public func sceneBecameActive() {
        sceneInBackground = false
        appInForeground = true
        sceneIsActive = true
        guard !serverHost.isEmpty, !deviceId.isEmpty else { return }
        if client?.isAlive != true {
            // The socket is already dead when we look — grants, engines
            // and detail reads invalidate in THIS same MainActor action,
            // exactly like the probe-failure path: nothing may render
            // while a recovery is merely scheduled.
            invalidateConnectionTruth()
            attemptRecovery(cause: "前台恢复")
            return
        }
        guard let client else { return }
        let epoch = connEpoch
        Task {
            let alive = await client.probeLiveness()
            guard self.client === client, epoch == connEpoch else { return }
            if !alive {
                // A pong is NOT proof of complete recovery — only a
                // finished usable catalog resets the budget, so the
                // success path deliberately does NOT clear
                // recoveryFailures here. The probe failure ends the
                // connection (half-open sockets are never trusted) —
                // grants/engines/detail-reads die in THIS action, not
                // whenever the recovery gets around to starting.
                client.detach()
                invalidateConnectionTruth()
                attemptRecovery(cause: "前台探测失败")
            }
        }
    }

    /// The socket was just proven alive by user-visible traffic; a
    /// failure of THIS socket triggers one bounded automatic recovery.
    /// Budget counts COMPLETE usable recoveries (connect + catalog) —
    /// an initialize that never reaches a working catalog still counts
    /// as a failure, so recovery cannot loop forever behind a
    /// successful-looking initialize.
    /// The connection is dead — proven by a probe failure, a stream
    /// end or an explicit teardown. Grants, engines and in-flight
    /// detail reads are connection-bound: they invalidate in THIS
    /// same MainActor action, never whenever a reconnect happens to
    /// start (which budget/foreground guards can delay arbitrarily).
    /// Idempotent: socketDropped and the probe path may both call it.
    private func invalidateConnectionTruth() {
        // ① The dead client's IDENTITY dies in the same action: its
        // in-flight catalog pass — success or failure — can never pass
        // an identity check again, and the catalog generation refresh
        // voids even a same-object reply racing a re-adoption. This is
        // what makes "late successful project/list restores nothing" a
        // structural fact instead of a timing artifact.
        client?.detach()
        client = nil
        catalogGeneration += 1
        // In-flight lookback reads belong to the dead connection: their
        // slots release so the next user intent may read again on the
        // replacement — already-merged content is same-identity cache
        // and survives exactly like the details above. **Before the
        // idempotence guard**: a lookback-only in-flight must never
        // wedge its slot because nothing else existed to invalidate.
        voidWorkerLookbackInFlights()
        // Idempotence guard covers EVERYTHING the action does — hot
        // details included: an engine-less disconnect still must stale
        // the installed cache or it would pass as current truth.
        let hasDetailData = workerDetails.values.contains { details in
            details.values.contains { $0.data != nil }
        }
        guard !engines.isEmpty || !grantVerified.isEmpty
                || !workerDetailRevisionsInFlight.isEmpty || hasDetailData
        else { return }
        harvestAllEngineEntries(engines)
        voidWorkerDetailRequests()
        // Installed hot-cache details survive as paint-first cache but
        // are STALE truth now: nothing they say may pass as current
        // until the new connection's reads re-prove them.
        for sessionId in workerDetails.keys {
            guard var details = workerDetails[sessionId] else { continue }
            for key in details.keys where details[key]?.data != nil {
                details[key]?.revision += 1
                details[key]?.stale = true
            }
            workerDetails[sessionId] = details
        }
        engines = [:]
        grantVerified = []
    }

    func attemptRecovery(cause: String) {
        guard appInForeground else { return }
        guard !serverHost.isEmpty, !deviceId.isEmpty else { return }
        guard recoveryFailures < Self.recoveryBudget else { return }
        guard !reconnecting else { return }
        // Explicit user disconnect, unpairing and revocation have
        // already cleared serverHost/deviceId or the phase — none of
        // them ever reach here (they fail the guards above).
        Task { await reconnect(host: serverHost, deviceId: deviceId) }
    }

    public func sceneBecameInactive() {
        sceneInBackground = true
        appInForeground = false
        sceneIsActive = false
        // 退后台无条件作废旧活动页的在途回看并推进曝光代 —— 不依赖
        // 任何聊天键或视图回调; 迟到回包与自动尾补随之死亡。
        workerLookbacksBackgrounded()
        // §8.3 可见性单一来源: backgrounding hides every reading
        // surface even when SwiftUI defers the view-side report. The
        // epoch advance is what voids queued older demands decided
        // before the transition; unsent demands cancel here too. The
        // view re-reports on foregrounding, and the machine's latch
        // cross-checks the model's outstanding truth, so a re-armed
        // cursor fires exactly once more.
        for sessionId in transcriptSurfaceVisible.keys {
            transcriptVisibilityEpochs[sessionId, default: 0] += 1
            cancelUnsentOlderDemandSync(sessionId: sessionId)
        }
    }

    /// Manual reconnect (Settings): same path as the foreground one.
    public func reconnectNow() {
        guard !serverHost.isEmpty, !deviceId.isEmpty else { return }
        Task { await reconnect(host: serverHost, deviceId: deviceId) }
    }

    func socketDropped(_ client: any ServerConnection) {
        guard self.client === client else { return }
        // Terminate the old socket for real (idempotent) — a half-open
        // corpse must not linger next to the replacement connection.
        client.detach()
        self.client = nil
        if !catalogReady {
            // This connection never reached a usable catalog: the cycle
            // FAILED even when initialize answered. The count belongs to
            // the death moment itself — afterConnect's `client === client`
            // guard already returned by the time we nil the client here,
            // so without this a catalog-timeout/ping-loss loop would
            // recover FOREVER without consuming the budget (recovery
            // counting must not depend on self.client still being set).
            recoveryFailures += 1
        }
        catalogReady = false
        notificationRead = nil
        // The dying connection's failure evidence dies with it: a tap
        // arriving in the offline gap must never conclude from a fact
        // of a socket that no longer exists — the recovery connection
        // re-derives everything.
        projectListErrors = [:]
        phase = .unreachable("连接已断开")
        // Every request of the dead socket is torn down with it — its
        // outcome is already recorded as 结果未知 where applicable, so
        // the in-flight markers clear: they must never block the user's
        // resend decision for a request that can no longer land.
        inFlight = []
        // The grant verdict is CONNECTION-BOUND: it dies with the
        // socket, same identity or not — in THIS action. Nothing cached
        // may render until the replacement connection verifies the
        // grants again — the overlay, the rows and every panel share
        // this one gate.
        invalidateConnectionTruth()
        // T4: same-identity history/panel caches SURVIVE the drop —
        // hidden until the next connection verifies the grants. Only
        // in-flight panel request operations are voided (their replies
        // belong to the dead socket); the data itself is paint-first
        // cache, not truth.
        panelRequests = [:]
        panelLoading = [:]
        // Every connection-loss path (foreground drop, ping failure,
        // subscription command left unanswered) converges on the same
        // bounded single-flight recovery.
        attemptRecovery(cause: "连接断开")
    }

    private func clearServerState(host: String, deviceId: String) {
        // Any in-flight adopt from the old connection is superseded.
        connEpoch += 1
        pendingHints = [:]
        inFlight = []
        // A Keychain delete failure is reported honestly: the stale
        // token still exists, and the last-server hint is RETAINED so a
        // relaunch retries the token, hits DEVICE_REVOKED/配对 again and
        // the user can act — the cleanup is never lost silently.
        var deleteFailed = false
        if !deviceId.isEmpty {
            do {
                try store.delete("token.\(host).\(deviceId)")
            } catch {
                deleteFailed = true
                lastError = "凭据删除失败（\(error.localizedDescription)）——下次启动会重试"
            }
            drafts.clearScope(serverHost: host, deviceId: deviceId)
        }
        if !deleteFailed,
           defaults.string(forKey: "ruagent.lastServer") == host
            && defaults.string(forKey: "ruagent.lastDevice") == deviceId {
            defaults.removeObject(forKey: "ruagent.lastServer")
            defaults.removeObject(forKey: "ruagent.lastDevice")
        }
        notifyTask?.cancel()
        client?.detach()
        client = nil
        pairingClient?.detach()
        pairingClient = nil
        device = nil
        self.serverHost = ""
        self.deviceId = ""
        grantedProjects = []
        sessions = [:]
        sessionRowsById = [:]
        hiddenSessionErrors = [:]
        hiddenSessionFailedIds = []
        hiddenSessionErrorProjects = [:]
        hiddenSessionRetryTokens = [:]
        catalogChangedPending = false
        catalogChangedTask?.cancel()
        catalogChangedTask = nil
        catalogChangedOwner = nil
        sessionRowErrors = [:]
        // Fixed teardown order (§5.5.5 clearServerState): every directory
        // unit loses its transport tasks and waiter continuations first,
        // then every worker-window unit is destroyed (cancelling reads
        // and reconcile loops), then every transcript scope, then the
        // unit dictionaries themselves. The transcript-scoped session set
        // is collected FIRST as the union of every session key any
        // transcript projection carries: dropTranscript is the single
        // path that retires all six projections, and a session whose
        // window entry is gone but whose projections survive must still
        // be handed to it.
        let transcriptSessions = Set(windows.keys)
            .union(history.keys)
            .union(historyCursors.keys)
            .union(historyHasMore.keys)
            .union(historyWindowRevisions.keys)
            .union(historyFailedEnds.keys)
            .union(historyStale)
        destroyAllDirectoryUnits()
        dropWorkerWindowState(sessions: Array(workerWindows.keys))
        for sessionId in transcriptSessions {
            dropTranscript(sessionId: sessionId)
        }
        projectDirectories = [:]
        workerWindows = [:]
        createRecoveries = [:]
        createRecoveryContexts = [:]
        projectModels = [:]
        engines = [:]
        workerDetails = [:]
        workerArchives = [:]
        workerDetailRevisionsInFlight = [:]
        workerPageMemoryStore = [:]
        openWorkerTasks = [:]
        workerLookbacks = [:]
        workerLookbackExposed = [:]
        workerLookbackExposureEpochs = [:]
        workerLookbackProjects = [:]
        let terminalSubs = subs
        subs = [:]
        let terminalWaiters = attachWaiters
        attachWaiters = [:]
        for (sessionId, waiters) in terminalWaiters {
            let state = terminalSubs[sessionId] ?? SubState()
            for waiter in waiters { waiter(state) }
        }
        staleWorkerCache = []
        workerCacheRevision = [:]
        staleMemoryCache = []
        grantVerified = []
        historyStale = []
        workerCardsDropAll()
        sessionErrors = [:]
        opErrors = [:]
        runningSessions = []
        questionCount = [:]
        unknownBySession = [:]
        unknownCreates = [:]
        projectListErrors = [:]
        attaching = [:]
        detaching = [:]
        creating = 0
        held = []
        resyncing = []
        viewedSessions = []
        projectOf = [:]
        detaching = [:]
        configDemand = []
        configReadsInFlight = [:]
        unknownProjects = []
        clearPanelState()
    }

    /// 解除配对 (user action). When a connection exists the push
    /// registration is switched off FIRST — best effort: the user must
    /// still be able to leave offline, and then the leftover is stated
    /// HONESTLY (the daemon-side registration may persist until the
    /// pairing is revoked from the desktop, where 设置→远程访问 lists
    /// devices). The local cleanup is scoped to THIS server+device only:
    /// nothing of another pairing is ever touched.
    public func unpair() async {
        // The unpair is bound to the identity that INITIATED it (errata
        // round 5): capture host/device/client NOW — if the user pairs
        // a different server while the bounded wait below is in flight,
        // nothing of the new identity is ever touched, and the late RPC
        // completion must not clear the NEW connection's state. The
        // epoch guard after the await is what enforces this.
        let departHost = serverHost
        let departDevice = device?.deviceId ?? deviceId
        let departClient = client
        let departEpoch = connEpoch
        var leftover = false
        if let departClient {
            do {
                // The wait is bounded by the REQUEST's own deadline
                // (5s): the pending continuation is removed and resumed
                // by the KernelClient timeout path itself — no nested
                // task group whose early exit would still wait for the
                // never-ending request child (that shape deadlocked
                // unpair on a half-open socket until the wire died).
                _ = try await departClient.request(
                    method: "device/pushUnregister",
                    params: nil as JSONValue?,
                    as: Wire.NotifyStatusResult.self,
                    deadlineNs: 5_000_000_000)
            } catch {
                leftover = true
            }
        } else {
            leftover = true
        }
        // Identity-scoped departure only: if the user already moved on
        // to a different pairing, THIS unpair's cleanup must not run at
        // all — the new connection's state is never cleared by a late
        // completion of the old identity's leave.
        guard departEpoch == connEpoch else { return }
        // Cross-identity leftovers die here, before the wipe: the
        // cached token, the server-reported status and any pending
        // notification tap all belong to the departing identity — a
        // fresh pairing must never inherit them.
        pendingPushToken = nil
        notifyStatus = nil
        pendingNotificationRoute = nil
        notificationRouteError = nil
        capabilityReported = false
        pushRegistrationError = nil
        pushSwitchCache = nil
        clearServerState(host: departHost, deviceId: departDevice)
        if leftover {
            // Offline/offline-ish leave: say exactly what may still
            // exist and how the user revokes it — never silently, never
            // blocking the leave.
            lastError = "已在本机解除配对。因断网或超时未能撤销服务器推送注册：若该注册仍存在，请在 Mac 的 设置 → 远程访问 中撤销此设备。"
        }
        phase = .unpaired
    }

    /// A grant disappeared: drop EVERYTHING of that project (§4.3) —
    /// not just the session list: drivers, windows, held events,
    /// projectOf entries, panel caches, stale markers, errors.
    /// Destroy one project's directory state unit in the fixed order
    /// (§5.5.1): remove the unit from the dictionary FIRST — re-entrant
    /// code and late replies can no longer observe it — cancel every
    /// Task the unit held second, resume every continuation third, and
    /// clean the remaining outer projections last.
    private func dropDirectory(_ projectKey: String) {
        guard let unit = projectDirectories.removeValue(forKey: projectKey) else { return }
        let work = unit.teardownWork()
        for cancel in work.cancellers {
            cancel()
        }
        for continuation in work.waiters {
            continuation.resume()
        }
        sessionOrderWriteSignal.send()
    }

    private func dropProject(_ projectKey: String) {
        drafts.clearScope(serverHost: serverHost,
                          deviceId: device?.deviceId ?? deviceId,
                          projectKey: projectKey)
        projectModels.removeValue(forKey: projectKey)
        grantVerified.remove(projectKey)
        if pendingNotificationRoute?.projectKey == projectKey { notificationRead = nil }
        let dropped = sessions.removeValue(forKey: projectKey) ?? []
        // projectOf is the authoritative ownership map: the COMPLETE
        // session set — catalog rows plus anything still pointing at
        // this project — is composed FIRST, and every invalidation
        // (detail nonces included) applies to all of it.
        let orphanIds = projectOf.filter { $0.value == projectKey }.map(\.key)
        let allIds = Set(dropped.map(\.id) + orphanIds)
        workerDetailRevisionsInFlight = workerDetailRevisionsInFlight.filter { composite in
            !allIds.contains { sid in composite.key.hasPrefix(sid + "/") }
        }
        clearPanelState(sessions: dropped.map(\.id))
        // 回看归属兜底 (复审必修 5): 目录行可能先于派发被移除, 使
        // projectOf 反查漏掉仍持回看状态的会话 —— 按派发时登记的
        // 归属项目一并清理, 过期回包因状态消失而整份丢弃。
        let lookbackAttributed = workerLookbackProjects.filter {
            $0.value == projectKey
        }.map(\.key)
        let lookbackIds = allIds.union(lookbackAttributed)
        for sessionId in lookbackAttributed {
            workerLookbackProjects.removeValue(forKey: sessionId)
        }
        for sessionId in lookbackIds {
            workerLookbacks.removeValue(forKey: sessionId)
            let prefix = sessionId + "/"
            for exposureKey in workerLookbackExposed.keys.filter({ $0.hasPrefix(prefix) }) {
                workerLookbackExposed.removeValue(forKey: exposureKey)
            }
            for epochKey in workerLookbackExposureEpochs.keys.filter({ $0.hasPrefix(prefix) }) {
                workerLookbackExposureEpochs.removeValue(forKey: epochKey)
            }
        }
        for sessionId in allIds {
            // Fixed order per session (§5.5.5 ②): the worker-window unit
            // is destroyed first — cancelling its window read, row reads,
            // page batch AND the reconcile loop — then the transcript
            // scope, then every remaining session-keyed fact.
            dropWorkerWindowState(sessions: [sessionId])
            dropTranscript(sessionId: sessionId)
            engines.removeValue(forKey: sessionId)
            workerDetails.removeValue(forKey: sessionId)
            workerArchives.removeValue(forKey: sessionId)
            openWorkerTasks.removeValue(forKey: sessionId)
            workerLookbacks.removeValue(forKey: sessionId)
            workerPageMemoryStore = workerPageMemoryStore.filter {
                !$0.key.hasPrefix(sessionId + "/")
            }
            unknownBySession.removeValue(forKey: sessionId)
            viewedSessions.remove(sessionId)
            runningSessions.remove(sessionId)
            sessionErrors.removeValue(forKey: sessionId)
            opErrors.removeValue(forKey: sessionId)
            // (the kind travels inside sessionErrors — M2 D5)
            staleWorkerCache.remove(sessionId)
            workerCardsDropSession(sessionId)
            workerCacheRevision.removeValue(forKey: sessionId)
            staleMemoryCache.remove(sessionId)
            subs.removeValue(forKey: sessionId)
            hiddenSessionErrors.removeValue(forKey: sessionId)
            hiddenSessionFailedIds.remove(sessionId)
            hiddenSessionErrorProjects.removeValue(forKey: sessionId)
            hiddenSessionRetryTokens.removeValue(forKey: sessionId)
            olderInputValidators.removeValue(forKey: sessionId)
            transcriptVisibilityEpochs.removeValue(forKey: sessionId)
            transcriptSurfaceVisible.removeValue(forKey: sessionId)
            attachWaiters.removeValue(forKey: sessionId)
            // Void in-flight subscription operation tokens: a late reply
            // of the pre-revocation attach/detach must find its token
            // gone and never write into a re-granted session's fresh
            // state (the token can never be re-issued).
            attaching.removeValue(forKey: sessionId)
            detaching.removeValue(forKey: sessionId)
            held.removeAll { $0.sessionId == sessionId }
            projectOf.removeValue(forKey: sessionId)
        }
        unknownCreates.removeValue(forKey: projectKey)
        let droppedCreateRecoveryIds = createRecoveries.values
            .filter { $0.projectKey == projectKey }
            .map(\.opId)
        for opId in droppedCreateRecoveryIds {
            createRecoveries.removeValue(forKey: opId)
            createRecoveryContexts.removeValue(forKey: opId)
        }
        unknownProjects.remove(projectKey)
        sessionRowErrors.removeValue(forKey: projectKey)
        // ③ The directory unit teardown (§5.5.1): the unit leaves the
        // dictionary FIRST — no late reply can observe or satisfy it —
        // then every page/row task is cancelled, then every waiter
        // continuation resumes against an already-removed slot.
        dropDirectory(projectKey)
        sessionRowsById = sessionRowsById.filter { id, _ in
            projectOf[id] != projectKey && !allIds.contains(id)
        }
        // ④ Only the non-unit remainder of the old invalidation: the
        // read/write generations die with the unit itself, and the
        // write-side grant boundary is the unit's destruction — a
        // re-granted scope mints fresh generations from the never-reset
        // global clock, which a pre-revocation create can never match.
        configDemand.remove(projectKey)
        configReadsInFlight.removeValue(forKey: projectKey)
        configRevalidated.removeValue(forKey: projectKey)
        // Write-side grant boundary: creates minted BEFORE this
        // revocation can never install into the re-granted scope —
        // deliberately independent of the READ generation so hiding
        // the list screen (a read invalidation) never voids an
        // already-confirmed write (§8.3: 写入授权边界与画面寿命分离).
        projectListErrors.removeValue(forKey: projectKey)
        projectDirectories[projectKey]?.windowError = false
        // Hints belong to ops of this project's records — dropped with
        // them (their op ids no longer exist anywhere).
        var ids: [String] = []
        for group in unknownBySession.values { ids.append(contentsOf: group.map(\.id)) }
        for group in unknownCreates.values { ids.append(contentsOf: group.map(\.id)) }
        let surviving = Set(ids)
        pendingHints = pendingHints.filter { surviving.contains($0.key) }
        // The dropped project's pending records are gone from the
        // store NOW: the unknown badges recompute synchronously — a
        // revocation must not leave a 结果未知 badge of a dead project
        // up until some later pass happens to recount.
        refreshAllUnknown()
    }

    // MARK: catalog refresh (§7.2: kernel/status + session/list + attach)

    public func refreshCatalog() async {
        guard let client else { return }
        await refreshCatalog(client)
    }

    /// In-flight catalog refresh state: at most one full pass runs;
    /// at most one trailing demand queues (§5.3). Per-project session
    /// lists run bounded-parallel — one slow project never blocks the
    /// shell or other projects, and the recovery attach path only needs
    /// `project/list` itself, never the per-project lists.
    private enum CatalogRefreshMode {
        case manual, notification
    }

    private var catalogInFlight = false
    private var catalogDirty = false
    private var catalogDirtyManual = false
    /// Waiters parked on the in-flight pass, keyed by the client they
    /// are waiting ON: callers asking for the catalog TRUTH (draft-key
    /// resolution, grant verification) must not return before the pass
    /// that answers them lands — and a pass of one connection must never
    /// complete a waiter of ANOTHER (a connection switch voids the old
    /// catalog entirely). The Bool tells the waiter whether its OWN
    /// client's pass completed (true — proceed) or the flight died /
    /// was superseded (false — re-drive through the live client).
    private var catalogWaiters: [(ObjectIdentifier, CheckedContinuation<Bool, Never>)] = []

    /// Which connection owns the in-flight catalog loop — a dying
    /// loop's teardown must never clear the NEW connection's flag.
    private var catalogFlightOwner: ObjectIdentifier?

    private func refreshCatalog(_ client: any ServerConnection,
                                mode: CatalogRefreshMode = .manual) async {
        guard self.client === client else { return }
        let key = ObjectIdentifier(client)
        if catalogInFlight {
            if catalogFlightOwner == key {
                catalogDirty = true
                if mode == .manual { catalogDirtyManual = true }
            }
            let completedOwnPass = await withCheckedContinuation { continuation in
                catalogWaiters.append((key, continuation))
            }
            guard self.client === client else { return }
            if completedOwnPass { return }
            // The flight died or was superseded without serving this
            // client: re-drive — THIS client starts its own pass now.
            await refreshCatalog(client, mode: mode)
            return
        }
        catalogInFlight = true
        catalogFlightOwner = key
        var nextMode = mode
        repeat {
            catalogDirty = false
            let passMode = nextMode
            nextMode = .notification
            await refreshCatalogPass(client, mode: passMode)
            guard self.client === client else { break }
            if catalogDirtyManual {
                catalogDirtyManual = false
                nextMode = .manual
            }
        } while catalogDirty
        catalogDirtyManual = false
        if catalogFlightOwner == key {
            catalogInFlight = false
            catalogFlightOwner = nil
        }
        // Wake ONLY this connection's waiters after the trailing demand
        // drained — they observe the completed truth of THEIR client.
        let mine = catalogWaiters.filter { $0.0 == key }
        catalogWaiters.removeAll { $0.0 == key }
        mine.forEach { $0.1.resume(returning: true) }
    }

    /// Connection switch: every parked catalog waiter resumes at once
    /// (their callers' `client === client` guards discard the outcome),
    /// and the single-flight flags reset so the NEW connection's own
    /// refresh is never blocked behind the corpse of the old one.
    private func resetCatalogFlight() {
        let waiters = catalogWaiters
        catalogWaiters = []
        // false: the pass they waited on never completed — they re-drive
        // through whichever client is live when they wake.
        waiters.forEach { $0.1.resume(returning: false) }
        catalogInFlight = false
        catalogFlightOwner = nil
        catalogDirty = false
        catalogDirtyManual = false
    }

    private func refreshCatalogPass(_ client: any ServerConnection,
                                    mode: CatalogRefreshMode) async {
        catalogGeneration += 1
        let generation = catalogGeneration
        func stillValid() -> Bool {
            self.client === client && generation == catalogGeneration
        }
        do {
            let projects = try await client.request(
                method: "project/list", as: [Wire.ProjectSummary].self)
            guard stillValid() else { return }
            // Grants that vanished between refreshes drop everything of
            // them — sessions, drivers, windows, panels, cached rows,
            // not just the catalog entries.
            let keys = Set(projects.map(\.key))
            for gone in grantedProjects where !keys.contains(gone.key) {
                dropProject(gone.key)
            }
            for key in sessions.keys where !keys.contains(key) {
                dropProject(key)
            }
            // The full grant set is proven: every draft domain whose
            // project is absent from it is permanently unconfirmable —
            // its pending records are dead weight that would badge
            // 「结果未知」 forever, and a re-grant must never resurrect
            // them (§8.3). This reaches projects the app never opened
            // (revoked while offline); clearScope is what dropProject
            // itself uses, so no storage format is duplicated here.
            for draftKey in drafts.keys(serverHost: serverHost,
                                        deviceId: device?.deviceId ?? deviceId)
            where !keys.contains(draftKey.projectKey) {
                drafts.clearScope(serverHost: serverHost,
                                  deviceId: device?.deviceId ?? deviceId,
                                  projectKey: draftKey.projectKey)
            }
            catalogReady = true
            grantedProjects = projects
            grantVerified.formUnion(projects.map(\.key))
            // 验权落地：打开中的任务详情补读一次 — entries blocked at
            // the authorization gate during the gap converge without
            // the user re-opening anything.
            for sessionId in openWorkerTasks.keys {
                refreshOpenWorkerDetails(sessionId: sessionId)
            }
            // project/list completion is a consumption trigger too:
            // the revoked-or-never-granted project error can only be
            // concluded once the live list is in — and with zero
            // projects no session list will ever arrive to trigger it.
            _ = consumeValidatedNotificationRoute()
            // The moment project/list PROVES the grants, sessions whose
            // project is verified may attach/page — they never wait for
            // kernel/status or other projects' slow session lists.
            evaluateAllSubs()
            for sessionId in windows.keys {
                pumpHistory(sessionId: sessionId)
            }
            let status = try await client.request(
                method: "kernel/status", as: [Wire.KernelSessionStatus].self)
            guard stillValid() else { return }
            runningSessions = Set(status.filter(\.turnRunning).map(\.sessionId))
            questionCount = Dictionary(uniqueKeysWithValues: status.map {
                ($0.sessionId, Int($0.pendingQuestions))
            })
            for row in status where keys.contains(row.projectKey) {
                projectOf[row.sessionId] = row.projectKey
            }
            // §8.3 订阅恢复 — kernel/status is the daemon's own hosting
            // truth (it lists every dispatchable hosted session). An
            // ownership terminal IS proof the session was NOT hosted
            // when it landed (SESSION_OWNED: another process holds the
            // lock; SESSION_NOT_HOSTED: the daemon doesn't host it), so
            // the same truth now listing the session means the facts
            // CHANGED — re-arm the still-viewed chat's attach. A plain
            // release to nobody-hosted keeps the terminal and its
            // manual open button (T3); unrelated failure kinds stay
            // manual too. Owners wiped by the terminal come back as
            // the same view intent.
            for row in status {
                guard var sub = subs[row.sessionId],
                      sub.terminalKind == .ownedByOtherProcess
                          || sub.terminalKind == .notHostedOnMac,
                      sub.terminal != nil,
                      viewedSessions.contains(row.sessionId) else { continue }
                sub.terminal = nil
                sub.terminalKind = nil
                sub.failures = 0
                if sub.owners.isEmpty { sub.owners["view"] = true }
                subs[row.sessionId] = sub
                evaluateSub(sessionId: row.sessionId)
            }
            // Per-project session lists bounded-parallel — ONLY for
            // projects whose list screen is visible or carrying an
            // outstanding entry demand (§3 可见生命周期), skipping
            // reads a completed same-pass read already covers.
            // Every read carries a NON-REUSABLE UUID token plus the
            // project generation: hide/revoke/connection-switch during
            // the flight voids the write, and an in-flight read
            // superseded by this pass lands ONE trailing read for a
            // still-demanded project (在途变化尾随, never a lost
            // invalidation).
            if mode == .manual {
            var reads: [String] = []
            var readSeen = Set<String>()
            for key in projects.map(\.key) {
                let need = visibleProjects.contains(key) || entryPending.contains(key)
                guard need, !readSeen.contains(key) else { continue }
                readSeen.insert(key)
                if let flight = sessionListInFlight[key] {
                    // A read is already in flight. It satisfies this
                    // pass only when it was dispatched at or after this
                    // pass's catalog generation — an older in-flight
                    // read may answer pre-pass facts, so exactly ONE
                    // trailing read is owed behind it (never a
                    // duplicate in flight, never a lost invalidation).
                    if flight.catalogStamp < generation {
                        projectDirectories[key]?.trailingDemand = projectReadGeneration[key] ?? 0
                    }
                } else if (sessionListCompleted[key] ?? 0) < generation {
                    // No read in flight: a read COMPLETED at or after
                    // this pass's generation already answers every
                    // invalidation this pass carries (同趟目录覆盖:
                    // 已完成的首读不丢这个事实) — only a read older
                    // than the pass owes a fresh one.
                    reads.append(key)
                }
            }
            await withTaskGroup(of: Void.self) { group in
                var running = 0
                while !reads.isEmpty || running > 0 {
                    while running < 4, !reads.isEmpty {
                        let key = reads.removeFirst()
                        // The stamp is THIS PASS's catalog generation —
                        // never the project read generation: the two
                        // counters differ on one connection, and the
                        // coverage comparison only means anything
                        // against the catalog clock (§8.3). The shared
                        // starter mints the token, owns the slot and
                        // finishes through the same funnel; the group
                        // only bounds concurrency to four in flight.
                        guard let readTask = startSessionListRead(
                            projectKey: key, client: client,
                            catalogStamp: generation,
                            passValid: stillValid) else { continue }
                        group.addTask { await readTask.value }
                        running += 1
                    }
                    guard let _ = await group.next() else { break }
                    running -= 1
                }
            }
            } else {
                for projectKey in projects.map(\.key) where visibleProjects.contains(projectKey) {
                    guard self.client === client else { return }
                    guard grantVerified.contains(projectKey) else { continue }
                    await readCatalogMembershipWindow(projectKey: projectKey,
                                                      client: client)
                }
            }
            await readHiddenCatalogTargets(projectKeys: keys, client: client)
            refreshAllUnknown()
            // Verification state changed this pass: drivers that were
            // parked behind the grant gate evaluate now.
            evaluateAllSubs()
            // Config demands registered before or during verification
            // dispatch now — the read belongs to the CURRENT demand
            // and the verified grant, never to a stale in-flight slot.
            for key in configDemand where grantVerified.contains(key) {
                await pumpProjectConfig(key)
            }
        } catch KernelError.disconnected {
            guard self.client === client else { return }
            socketDropped(client)
        } catch KernelError.timedOut {
            guard self.client === client else { return }
            socketDropped(client)
        } catch let KernelError.rpc(_, message, data) {
            guard self.client === client else { return }
            handleRpcFault(dataCode: data?.code.rawValue, message: message)
        } catch {
            guard self.client === client else { return }
            lastError = "刷新失败：\(error.localizedDescription)"
        }
    }


    /// Publish the stable ordered row baseline and its dense publication
    /// positions. The result is true when the published id sequence — and
    /// therefore row geometry — changed.
    private func publishSessionDirectoryProjection(projectKey: String,
                                                   order: [String]) -> Bool {
        let previousIds = sessions[projectKey]?.map(\.id) ?? []
        var loaded = 0
        var orderedRows: [Wire.SessionSummary] = []
        var publishedIds: [String] = []
        var publishedIndices: [String: Int] = [:]
        var precedingRowId: String?
        var boundary: SessionDirectoryBoundary?
        for (ordinal, id) in order.enumerated() {
            if let row = sessionRowsById[id] {
                publishedIndices[id] = orderedRows.count
                publishedIds.append(id)
                loaded += 1
                orderedRows.append(row)
            } else if boundary == nil {
                boundary = SessionDirectoryBoundary(rowId: id,
                                                    precedingRowId: precedingRowId,
                                                    ordinal: ordinal)
            }
            precedingRowId = id
        }
        sessions[projectKey] = orderedRows
        projectDirectories[projectKey]?.publishedIndices = publishedIndices
        projectDirectories[projectKey]?.loadedCount = loaded
        projectDirectories[projectKey]?.complete = loaded >= order.count
        // A nil boundary clears the unit field — the projection key is
        // absent exactly when the field is nil, so the removeValue branch
        // of the flat write-through collapses into this one assignment.
        projectDirectories[projectKey]?.boundary = boundary
        return publishedIds != previousIds
    }

    /// Install one authoritative window answer. The ordered id list is
    /// whole truth for facts no newer than its dispatch watermark;
    /// summary rows are only the bounded leading prefix carried by that
    /// reply. Locally accepted newer additions and proven omissions are
    /// merged without fetching or rebuilding rows outside their scope.
    private func applySessionWindow(projectKey: String,
                                    ids requestedIds: [String],
                                    rows: [Wire.SessionSummary],
                                    createWatermark: Int? = nil,
                                    manual: Bool = false,
                                    windowOrder: Int? = nil) {
        // Rows carried by this reply are authoritative updates for the
        // window's own leading sessions. Ids beyond that prefix are merely
        // paintable cache after this new window: they remain visible for
        // continuity, but no longer authorize owner, title or navigation
        // until a targeted post-window read revalidates their exact ids.
        var ids: [String] = []
        var seenIds = Set<String>()
        for id in requestedIds where seenIds.insert(id).inserted {
            ids.append(id)
        }
        var idSet = Set(ids)
        if let createWatermark {
            // Only explicit local facts newer than this window's dispatch
            // fence it. Accepted windows themselves are ordered by the
            // accepted-window watermark below rather than being expanded
            // into cumulative per-id membership proofs.
            let additionSerials = directoryCreateSerials[projectKey] ?? [:]
            let omissionSerials = directoryCatalogOmittedSerials[projectKey] ?? [:]
            ids.removeAll { sessionId in
                let omitted = omissionSerials[sessionId] ?? 0
                return omitted > createWatermark
                    && omitted > (additionSerials[sessionId] ?? 0)
            }
            let additions = additionSerials
                .filter { $0.value > createWatermark }
                .sorted { lhs, rhs in
                    lhs.value == rhs.value ? lhs.key < rhs.key : lhs.value < rhs.value
                }
            for addition in additions where !ids.contains(addition.key)
                && (omissionSerials[addition.key] ?? 0) < addition.value {
                // Head insertion is only the survival position of a fact
                // newer than this window; the newest server ordering still
                // owns every id it actually knows about.
                ids.insert(addition.key, at: 0)
            }
            idSet = Set(ids)
        }
        let orderBeforeWindow = sessionOrder[projectKey] ?? []
        let latestAcceptedWindowOrder = directoryWindowAcceptedOrder[projectKey] ?? 0
        if let windowOrder, windowOrder < latestAcceptedWindowOrder {
            // A newer window has already been accepted. This delayed reply
            // may contribute only the real bodies it carried, and only for
            // currently proven members with no newer dispatched body or
            // newer explicit omission. Rejected rows never enter either
            // cache, so the id cache and published rows cannot diverge.
            let liveMembership = directoryOrderMembership[projectKey]
                ?? Set(orderBeforeWindow)
            let omissions = directoryCatalogOmittedSerials[projectKey] ?? [:]
            let existingBodyOrders = directoryRowBodyOrders[projectKey] ?? [:]
            var acceptedRows: [Wire.SessionSummary] = []
            for row in rows where liveMembership.contains(row.id) {
                if let createWatermark,
                   (omissions[row.id] ?? 0) > createWatermark { continue }
                if (directoryRowReadTasks[row.id]?.readOrder ?? 0) > windowOrder { continue }
                if (existingBodyOrders[row.id] ?? 0) > windowOrder { continue }
                acceptedRows.append(row)
            }
            if !acceptedRows.isEmpty {
                // Only rows actually returned by the stale prefix are page
                // proof here. Requesting exactly those ids prevents this
                // compatibility path from inventing omissions for rows the
                // old prefix never carried, while the normal publication
                // helper still publishes newly available bodies.
                applySessionDirectoryPage(projectKey: projectKey,
                                          requestedIds: acceptedRows.map(\.id),
                                          rows: acceptedRows,
                                          bodyOrder: windowOrder)
            }
            return
        }
        // An incremental zero-row window carries no row bodies: the
        // server may reorder survivors arbitrarily, so surviving ids
        // keep their PRIOR relative order and only genuinely new ids
        // prefix the ordering in received order. Gone ids stay archived.
        if rows.isEmpty, !ids.isEmpty, !orderBeforeWindow.isEmpty {
            let priorSet = Set(orderBeforeWindow)
            let prefixed = ids.filter { !priorSet.contains($0) }
            let survivors = orderBeforeWindow.filter { idSet.contains($0) }
            ids = prefixed + survivors
            idSet = Set(ids)
        }
        let priorMembership = directoryOrderMembership[projectKey]
            ?? Set(sessionOrder[projectKey] ?? [])
        if let windowOrder {
            projectDirectories[projectKey]?.windowAcceptedOrder =
                max(latestAcceptedWindowOrder, windowOrder)
        }
        var freshIds = Set<String>()
        var rowErrors = sessionRowErrors[projectKey] ?? [:]
        var bodyOrders = directoryRowBodyOrders[projectKey] ?? [:]
        let windowBodyOrder = windowOrder ?? directoryWindowReadClock
        for row in rows where idSet.contains(row.id) {
            // A point read whose request was dispatched after this window is
            // newer even if its completion lands later. While it is
            // outstanding, this older window carries no trusted body, error
            // resolution or navigation freshness for that id.
            let newerPointOrder = directoryRowReadTasks[row.id]?.readOrder ?? 0
            let settledBodyOrder = bodyOrders[row.id] ?? 0
            if newerPointOrder <= windowBodyOrder {
                if settledBodyOrder <= windowBodyOrder {
                    sessionRowsById[row.id] = row
                    bodyOrders[row.id] = windowBodyOrder
                    freshIds.insert(row.id)
                    rowErrors.removeValue(forKey: row.id)
                } else if rowErrors[row.id] == nil,
                          directoryRowFailedIds[projectKey]?.contains(row.id) != true,
                          sessionRowsById[row.id]?.id == row.id,
                          projectOf[row.id] == projectKey {
                    // The newer settled body order may belong either to a
                    // successful point read or to a point failure. Preserve
                    // freshness only for the successful body; a failed point
                    // remains an error outcome even though an older window
                    // body may still be paintable underneath it.
                    freshIds.insert(row.id)
                }
            }
            projectOf[row.id] = projectKey
        }
        // Only a point dispatched after this window can leave a newer settled
        // body outside the carried rows. Re-check just the rows that were
        // already fresh; inserting a row also handled above is idempotent.
        if directoryWindowReadClock > windowBodyOrder {
            for sessionId in sessionDirectoryFreshIds[projectKey] ?? []
            where idSet.contains(sessionId) {
                let newerPointOrder = directoryRowReadTasks[sessionId]?.readOrder ?? 0
                let settledBodyOrder = bodyOrders[sessionId] ?? 0
                if newerPointOrder <= windowBodyOrder,
                   settledBodyOrder > windowBodyOrder,
                   rowErrors[sessionId] == nil,
                   directoryRowFailedIds[projectKey]?.contains(sessionId) != true,
                   sessionRowsById[sessionId]?.id == sessionId,
                   projectOf[sessionId] == projectKey {
                    freshIds.insert(sessionId)
                }
            }
        }
        projectDirectories[projectKey]?.rowBodyOrders = bodyOrders.isEmpty ? nil : bodyOrders
        // This window is newer than every point read dispatched before it.
        // Retire exactly the covered per-id tickets whose ids the window
        // either supplied authoritatively or omitted from the ordering.
        // Other ids of the same batched read keep their existing ticket;
        // removal is irrevocable, so a later remove/readd cannot resurrect
        // the retired proof. The shared task itself is not cancelled.
        if let unit = projectDirectories[projectKey] {
            for (sessionId, read) in unit.rowReads
            where freshIds.contains(sessionId) || !idSet.contains(sessionId) {
                if read.readOrder < windowBodyOrder,
                   projectDirectories[projectKey]?.rowReads[sessionId]?.token == read.token {
                    projectDirectories[projectKey]?.rowReads.removeValue(forKey: sessionId)
                    signalDirectoryRowReadWaiters(sessionId: sessionId)
                }
            }
        }
        for failedId in rowErrors.keys where !idSet.contains(failedId) {
            rowErrors.removeValue(forKey: failedId)
        }
        if rowErrors.isEmpty {
            sessionRowErrors.removeValue(forKey: projectKey)
        } else {
            sessionRowErrors[projectKey] = rowErrors
        }
        projectDirectories[projectKey]?.order = ids
        sessionOrderWriteSignal.send()
        projectDirectories[projectKey]?.orderMembership = idSet
        projectDirectories[projectKey]?.freshIds = freshIds
        projectDirectories[projectKey]?.tickWindowSerial()
        let installedWindowSerial = directoryWindowSerials[projectKey] ?? 0
        // Point reads keep the window serial valid when they STARTED.
        // Re-stamping them at this completion would let a delayed older
        // body consume the place of the immediate post-window read.
        _ = installedWindowSerial
        // Manual windows are explicit repaint operations and clear the
        // project/page failure surface they supersede. Incremental windows
        // preserve unrelated page errors. Ordering or published-geometry
        // changes invalidate the old visible-id geometry before reuse.
        let orderingChanged = ids != orderBeforeWindow
        if manual {
            projectDirectories[projectKey]?.pageFailed = nil
            projectListErrors.removeValue(forKey: projectKey)
        }
        if var failedIds = directoryRowFailedIds[projectKey] {
            failedIds.formIntersection(rowErrors.keys)
            projectDirectories[projectKey]?.rowFailedIds = failedIds.isEmpty ? nil : failedIds
        }
        // An incremental window carrying no rows with an exact unchanged
        // ordering and an already published projection has nothing to
        // republish: every cached summary body and publication index is
        // still correct, so the full projection rebuild is skipped.
        // Manual windows and any membership change still rebuild.
        let publishedGeometryChanged: Bool
        if !manual && rows.isEmpty && !orderingChanged
            && sessionDirectoryPublishedIndices[projectKey] != nil {
            publishedGeometryChanged = false
        } else {
            publishedGeometryChanged =
                publishSessionDirectoryProjection(projectKey: projectKey, order: ids)
        }
        if orderingChanged || publishedGeometryChanged {
            projectDirectories[projectKey]?.visibleRows = nil
        }
        if manual || orderingChanged || publishedGeometryChanged {
            advanceDirectoryLayoutStamp(projectKey: projectKey)
        }
        // Evict only the ids this window actually removed from this
        // project — never a cross-project scan of the whole cache.
        let removedIds = priorMembership.subtracting(idSet)
        for evictId in removedIds
        where projectOf[evictId] == projectKey {
            sessionRowsById.removeValue(forKey: evictId)
        }
        if !removedIds.isEmpty, var bodyOrders = directoryRowBodyOrders[projectKey] {
            for evictId in removedIds {
                bodyOrders.removeValue(forKey: evictId)
            }
            projectDirectories[projectKey]?.rowBodyOrders = bodyOrders.isEmpty ? nil : bodyOrders
        }
        if windowOrder != nil, let createWatermark {
            pruneDirectoryMembershipFences(projectKey: projectKey,
                                           through: createWatermark)
        }
    }

    /// Merge one explicit targeted page. The request order is the only
    /// ordering contract; absent rows are not retried implicitly and the
    /// loaded-prefix cursor still advances past the exact ids requested.
    private func applySessionDirectoryPage(projectKey: String,
                                           requestedIds: [String],
                                           rows: [Wire.SessionSummary],
                                           bodyOrder: Int? = nil) {
        let requestedSet = Set(requestedIds)
        var rowErrors = sessionRowErrors[projectKey] ?? [:]
        var bodyOrders = directoryRowBodyOrders[projectKey] ?? [:]
        for sessionId in requestedSet {
            let newerFailure = directoryRowFailedIds[projectKey]?.contains(sessionId) == true
                && rowErrors[sessionId] != nil
                && bodyOrder.map { (bodyOrders[sessionId] ?? 0) > $0 } == true
            if !newerFailure {
                rowErrors.removeValue(forKey: sessionId)
            }
        }
        if rowErrors.isEmpty {
            sessionRowErrors.removeValue(forKey: projectKey)
        } else {
            sessionRowErrors[projectKey] = rowErrors
        }
        var rowById: [String: Wire.SessionSummary] = [:]
        var returnedIds = Set<String>()
        var freshIds = sessionDirectoryFreshIds[projectKey] ?? []
        // Per-id resurrection fencing across generations of the ordering:
        // a row whose id left the authoritative ordering while this read
        // was in flight (archived between dispatch and reply) must never
        // be written back by a late success, while every surviving id of
        // a disjoint successful page still installs.
        let liveMembership = directoryOrderMembership[projectKey]
            ?? Set(sessionOrder[projectKey] ?? [])
        var bodyOrdersChanged = false
        for row in rows where requestedSet.contains(row.id)
            && liveMembership.contains(row.id) {
            returnedIds.insert(row.id)
            projectOf[row.id] = projectKey
            let existingBodyOrder = bodyOrders[row.id] ?? 0
            let bodyIsCurrent = bodyOrder.map { existingBodyOrder <= $0 } ?? true
            guard bodyIsCurrent else { continue }
            if rowById[row.id] == nil {
                rowById[row.id] = row
            }
            sessionRowsById[row.id] = row
            if let bodyOrder {
                bodyOrders[row.id] = bodyOrder
                bodyOrdersChanged = true
            }
            freshIds.insert(row.id)
        }
        if bodyOrdersChanged {
            projectDirectories[projectKey]?.rowBodyOrders = bodyOrders
        }
        // A requested id whose row a SUCCESS reply omits is gone
        // server-side (archived between the ordering read and this
        // targeted fetch): evict its ordering membership and any cached
        // clickable body. The remaining rows keep their bodies and their
        // relative order; unrelated sessions are never touched.
        let missing = requestedSet.subtracting(returnedIds)
        var order = sessionOrder[projectKey] ?? []
        var membership = directoryOrderMembership[projectKey] ?? Set(order)
        let orderBeforePage = order
        if !missing.isEmpty {
            order.removeAll { missing.contains($0) }
            projectDirectories[projectKey]?.order = order
            sessionOrderWriteSignal.send()
            membership.subtract(missing)
            projectDirectories[projectKey]?.orderMembership = membership
            freshIds.subtract(missing)
            for id in missing where projectOf[id] == projectKey {
                sessionRowsById.removeValue(forKey: id)
            }
            // A successful targeted read proves absence at acceptance
            // time. Stamp that proof so an older window already in
            // flight cannot resurrect the id behind this read.
            directoryCreateClock += 1
            let omissionStamp = directoryCreateClock
            var omissions = directoryCatalogOmittedSerials[projectKey] ?? [:]
            for id in missing {
                omissions[id] = omissionStamp
            }
            projectDirectories[projectKey]?.catalogOmittedSerials = omissions
        }
        projectDirectories[projectKey]?.freshIds = freshIds
        let publishedIndices = sessionDirectoryPublishedIndices[projectKey] ?? [:]
        let addsNewBody = rowById.keys.contains { publishedIndices[$0] == nil }
        let orderingChanged = order != orderBeforePage
        if orderingChanged || addsNewBody {
            // Any newly publishable body — pagination, a create which already
            // prewrote the id cache, or a newly discovered row — requires the
            // stable ordered baseline so counts and the first boundary move
            // with it. Ordering removals use the same projection.
            let publishedGeometryChanged =
                publishSessionDirectoryProjection(projectKey: projectKey, order: order)
            if orderingChanged || publishedGeometryChanged {
                projectDirectories[projectKey]?.visibleRows = nil
                advanceDirectoryLayoutStamp(projectKey: projectKey)
            }
        } else {
            // Routine replacements are bounded by the reply size: the per-id
            // publication index jumps straight to each cell instead of
            // scanning the whole published history for one updated body.
            if var published = sessions[projectKey] {
                var changed = false
                for (sessionId, row) in rowById {
                    guard let index = publishedIndices[sessionId],
                          index < published.count,
                          published[index].id == sessionId else { continue }
                    published[index] = row
                    changed = true
                }
                if changed {
                    sessions[projectKey] = published
                }
            }
        }
        // This successful targeted read resolves every id it requested —
        // either with a live row body or with authoritative absence — and
        // independent repairs or evictions may already have shrunk the
        // failed page. Keep remaining outstanding ids in their original
        // order; only when none remain is the pagination error obsolete.
        // Ids and errors of unrelated operations are never touched.
        if var outstandingIds = directoryPageFailedProjects[projectKey] {
            outstandingIds.removeAll { id in
                requestedSet.contains(id)
                    || !membership.contains(id)
                    || sessionRowsById[id] != nil
            }
            if outstandingIds.isEmpty {
                projectDirectories[projectKey]?.pageFailed = nil
                projectListErrors.removeValue(forKey: projectKey)
            } else {
                projectDirectories[projectKey]?.pageFailed = outstandingIds
            }
        }
    }

    /// Never-reset global monotonic clock of directory unit identities
    /// and generations (M4 §5.5.1). A unit minted after a teardown can
    /// never collide with a dead unit's captured generation, so a late
    /// reply checking both "unit exists" and "generation matches" is
    /// dropped by construction.
    private var directoryGenerationClock = 0
    /// Never-reset global monotonic clock of worker-window generations.
    private var workerWindowGenerationClock = 0

    /// Write-event signals of the erased `@Published` tables (§5.5.1):
    /// the baseline tables emitted on EVERY write — including a rewrite
    /// of identical content — and never on a mutation of unrelated
    /// state. The derived publishers mirror that exactly: they fire
    /// when (and only when) the projection itself was written, reading
    /// the post-write value, plus one replay of the value current at
    /// subscription time.
    internal let sessionOrderWriteSignal = PassthroughSubject<Void, Never>()
    internal let workerWindowOrdersWriteSignal = PassthroughSubject<Void, Never>()
    internal let workerWindowRowsWriteSignal = PassthroughSubject<Void, Never>()

    /// Mint a fresh directory unit identity / generation value. The
    /// caller installs it into a NEW or RE-MINTED unit field; values are
    /// never reused within this process.
    private func mintDirectoryGeneration() -> Int {
        directoryGenerationClock += 1
        return directoryGenerationClock
    }

    private func mintWorkerWindowGeneration() -> Int {
        workerWindowGenerationClock += 1
        return workerWindowGenerationClock
    }

    /// The unit of an activated project, creating it lazily with fresh
    /// clock-minted generations. Reads that capture a generation MUST go
    /// through here first: capturing the implicit zero of an absent unit
    /// would never match the minted value once any write creates it.
    @discardableResult
    private func ensureProjectDirectoryUnit(_ projectKey: String) -> ProjectDirectoryState {
        if let existing = projectDirectories[projectKey] { return existing }
        let generation = mintDirectoryGeneration()
        let unit = ProjectDirectoryState(generation: generation,
                                         writeGeneration: mintDirectoryGeneration())
        projectDirectories[projectKey] = unit
        return unit
    }

    @discardableResult
    private func ensureWorkerWindowUnit(_ sessionId: String) -> WorkerWindowState {
        if let existing = workerWindows[sessionId] { return existing }
        let unit = WorkerWindowState(generation: mintWorkerWindowGeneration())
        workerWindows[sessionId] = unit
        return unit
    }

    // MARK: unit test preparation (§M4-2)
    //
    // Tests seed directory/worker-window unit state through these
    // explicit unit operations — never through the erased flat write-
    // through projections. Each helper writes exactly the unit field it
    // names, creates the unit explicitly where seeding implies one, and
    // fires the same write signal the production write path fires.

    /// Seed or rewrite one project's directory ordering. The write
    /// signal fires unconditionally — including a rewrite of identical
    /// content — exactly like the production ordering installs.
    internal func writeDirectoryOrderForTesting(projectKey: String, ids: [String]?) {
        if ids != nil { _ = ensureProjectDirectoryUnit(projectKey) }
        projectDirectories[projectKey]?.order = ids
        sessionOrderWriteSignal.send()
    }

    /// Seed one worker window ordering for a session.
    internal func writeWorkerWindowOrderForTesting(sessionId: String, ids: [String]?) {
        if ids != nil { _ = ensureWorkerWindowUnit(sessionId) }
        workerWindows[sessionId]?.order = ids
        workerWindowOrdersWriteSignal.send()
    }

    /// Seed one worker window row table for a session.
    internal func writeWorkerWindowRowsForTesting(sessionId: String,
                                                  rows: [String: Wire.WorkerRow]?) {
        if rows != nil { _ = ensureWorkerWindowUnit(sessionId) }
        workerWindows[sessionId]?.rows = rows
        workerWindowRowsWriteSignal.send()
    }

    /// Mutate any unit field that carries NO write signal of its own —
    /// the "unrelated write" arm of the publisher contract tests: it
    /// must never produce an emission on the ordering/row publishers.
    internal func mutateDirectoryUnitForTesting(projectKey: String,
                                                _ body: (inout ProjectDirectoryState) -> Void) {
        _ = ensureProjectDirectoryUnit(projectKey)
        guard var unit = projectDirectories[projectKey] else { return }
        body(&unit)
        projectDirectories[projectKey] = unit
    }

    internal func mutateWorkerWindowUnitForTesting(sessionId: String,
                                                   _ body: (inout WorkerWindowState) -> Void) {
        _ = ensureWorkerWindowUnit(sessionId)
        guard var unit = workerWindows[sessionId] else { return }
        body(&unit)
        workerWindows[sessionId] = unit
    }

    /// Test-only interleaving hook (audit M4 final-review round-2
    /// blocker 3): invoked — when non-nil — after a worker/window reply
    /// successfully DECODED and before the completion funnel runs, with
    /// the session id as its argument. Tests park decoded success data
    /// here to prove the funnel's own generation/client fencing is what
    /// drops a dead generation's reply. It is nil in every production
    /// run: the single `if let` check is the entire production cost.
    internal var workerWindowDecodedGateForTesting: ((String) async -> Void)?

    // MARK: directory unit projections (§5.5.1)
    //
    // The flat tables below are PROJECTIONS of `projectDirectories`,
    // never a second copy: the getter merges the units' fields, and the
    // setter reconciles every affected key back into its unit, creating
    // the unit lazily when a write arrives before any other activation.
    // Writes through them are writes through the unit itself.

    private func directoryProjection<V>(_ keyPath: KeyPath<ProjectDirectoryState, V?>) -> [String: V] {
        var out: [String: V] = [:]
        for (key, unit) in projectDirectories {
            if let value = unit[keyPath: keyPath] { out[key] = value }
        }
        return out
    }


    /// A Set-of-projects projection over a per-unit Bool flag. Presence
    /// in the set is the flag being set; removing the key clears it.
    private func directoryFlagProjection(_ keyPath: KeyPath<ProjectDirectoryState, Bool>) -> Set<String> {
        var out = Set<String>()
        for (key, unit) in projectDirectories where unit[keyPath: keyPath] {
            out.insert(key)
        }
        return out
    }


    /// §3 目录可见生命周期 — projects whose session list SCREEN is
    /// visible right now (SessionListView .task/.onDisappear). Only
    /// these participate in every catalog pass. NOT monotonic: hiding
    /// removes the project, revocation and identity teardowns clear it,
    /// and direct chat navigation never enters it.
    public var visibleProjects: Set<String> {
        directoryFlagProjection(\.visible)
    }
    /// Projects whose visible list error is owned by the window(30)
    /// entry/retry read. rows:0 membership traffic may neither clear nor
    /// replace that error; only the owning window read settles it.
    private var projectWindowErrorProjects: Set<String> {
        directoryFlagProjection(\.windowError)
    }
    /// Dense positions of rows currently published in sessions[projectKey].
    /// Routine replacements use these per-id positions instead of scanning
    /// the published history; ordering-changing projections rebuild them.
    private var sessionDirectoryPublishedIndices: [String: [String: Int]] {
        directoryProjection(\.publishedIndices)
    }
    /// Project-list reads in flight, keyed by project. The token is a
    /// NON-REUSABLE UUID minted at dispatch: a reply is valid only for
    /// the exact token + generation + connection it was issued under —
    /// a superseded read can never clean up its own replacement, and a
    /// reply of the old connection can never satisfy or erase the
    /// replacement connection's slot (§8.3 目录代号: 同项目和连接的
    /// 唯一 token,整数代不够).
    /// One in-flight slot per project carrying the joinable read task
    /// itself: the task completes only after the completion funnel —
    /// including the authoritative window install — so navigation joins
    /// the real window of the current entry instead of acting on the
    /// previous entry's facts or duplicating a read the window covers.
    private var sessionListInFlight: [String: (token: UUID, catalogStamp: Int, task: Task<Void, Never>)] {
        directoryProjection(\.listRead)
    }
    /// The catalog generation of the latest COMPLETED session-list
    /// read per project (the stamp the read was dispatched under):
    /// a pass never re-reads a project whose completed read already
    /// covers every invalidation the pass itself carries.
    private var sessionListCompleted: [String: Int] {
        directoryProjection(\.listCompleted)
    }
    /// Projects whose still-demanded in-flight read was started before
    /// the newest invalidation facts — exactly ONE trailing read is
    /// owed behind it (在途变化尾随), dispatched when the in-flight
    /// one completes. The value is the ORIGINAL visibility generation
    /// the demand was registered under: it is never re-minted, so a
    /// pop/re-entry boundary between registration and dispatch voids
    /// the owed read instead of letting it write back into the new
    /// entry (§8.3: 尾读不重领代号,退出后零 RPC).
    private var trailingListDemand: [String: Int] {
        directoryProjection(\.trailingDemand)
    }
    /// Per-project read generation. Any read reply is valid ONLY for
    /// the exact generation it was issued at — hide/revoke/connection
    /// switch re-mints it from the never-reset global clock, and no
    /// token is ever re-issued to a different read.
    private var projectReadGeneration: [String: Int] {
        var out: [String: Int] = [:]
        for (key, unit) in projectDirectories { out[key] = unit.readGeneration }
        return out
    }
    /// Per-project WRITE authorization generation, re-minted from the
    /// never-reset global clock ONLY at the revocation boundary
    /// (dropProject): hiding the list screen is a read-lifecycle event
    /// and must never void a confirmed create whose reply lands after
    /// the user left (§8.3: 写入授权代号不同于可见读).
    private var projectWriteGeneration: [String: Int] {
        var out: [String: Int] = [:]
        for (key, unit) in projectDirectories { out[key] = unit.writeGeneration }
        return out
    }
    /// One targeted pagination request per project. Its UUID token is
    /// non-reusable and every completion also checks client identity,
    /// the project read generation, and the pagination pass it was
    /// issued in — a newer window/pull invalidates older page replies.
    private var directoryPageInFlight: [String: UUID] {
        directoryProjection(\.pageInFlight)
    }
    /// In-flight bottom-page tasks parallel to the token slot. A selected
    /// id covered by that page joins the one request instead of duplicating
    /// it, while uncovered ids remain immediately targetable.
    private var directoryPageReadTasks: [String: (token: UUID, task: Task<[Wire.SessionSummary], Error>, ids: [String], generation: Int, pagePass: Int)] {
        directoryProjection(\.pageRead)
    }
    /// Monotonic pagination pass per project. Dispatching a fresh
    /// window/pull bumps it, so a stale page completion can neither
    /// install rows nor clear the slot of a replacement page request.
    private var directoryPagePass: [String: Int] {
        directoryProjection(\.pagePass)
    }
    /// Outstanding ids of the latest failed explicit pagination request,
    /// in the request's original order. Targeted row repairs and proven
    /// absences shrink this list; manual retry reads exactly what remains
    /// instead of restarting at the first window or advancing into newer gaps.
    private var directoryPageFailedProjects: [String: [String]] {
        directoryProjection(\.pageFailed)
    }
    /// Ids whose cached bodies are current navigation authority. Every
    /// authoritative window replaces this set with exactly the bodies it
    /// carried; only a later successful targeted read can re-enter an id.
    private var sessionDirectoryFreshIds: [String: Set<String>] {
        directoryProjection(\.freshIds)
    }
    /// O(1) membership in the latest authoritative ordering per project.
    /// Row visibility/revalidation uses this instead of scanning the
    /// complete ordering for every report or drain.
    private var directoryOrderMembership: [String: Set<String>] {
        directoryProjection(\.orderMembership)
    }
    /// First row without a body after the loaded contiguous prefix. It is
    /// rederived only while an authoritative ordering mutation is already
    /// being applied; consumers read this slot in O(1). Read-only
    /// projection of the directory units (§5.5.2).
    public var sessionDirectoryBoundaries: [String: SessionDirectoryBoundary] {
        directoryProjection(\.boundary)
    }
    /// Session ids reported by rows actually mounted in the visible list.
    /// Reporting is a surface fact only — it never scans row callbacks or
    /// prefetches placeholders outside the mounted bounds.
    private var directoryVisibleRows: [String: Set<String>] {
        directoryProjection(\.visibleRows)
    }
    /// Serial of the latest installed authoritative window. A row-body
    /// result begun before a newer window is fenced whole: neither its
    /// body writes nor its freshness grant may land.
    private var directoryWindowSerials: [String: Int] {
        directoryProjection(\.windowSerial)
    }
    /// Monotone ordering of window reads by dispatch time. Completion
    /// order is deliberately irrelevant: a delayed older window must not
    /// displace membership or bodies already answered by a read that
    /// started later.
    private var directoryWindowReadClock = 0
    /// Global monotonic layout clock. It survives revokes, reconnects and
    /// identity resets, so a fresh layout stamp can never reuse a value
    /// that geometry measured under any earlier project arrangement.
    private var directoryLayoutClock = 0
    /// Latest layout stamp for each currently active project. Project keys
    /// are removed with their activation state, while the global clock
    /// preserves monotonicity across accounts and reconnects.
    internal var directoryLayoutStamps: [String: Int] {
        directoryProjection(\.layoutStamp)
    }

    /// Advances the layout revision and drops geometry-derived demand that
    /// belongs to the preceding arrangement. Page and row read generations
    /// are intentionally left untouched: ordering movement alone does not
    /// invalidate their still-valid responses.
    private func advanceDirectoryLayoutStamp(projectKey: String) {
        directoryLayoutClock += 1
        projectDirectories[projectKey]?.layoutStamp = directoryLayoutClock
        projectDirectories[projectKey]?.visibleRows = nil
        projectDirectories[projectKey]?.revalidationPending = nil
    }

    /// Stale mounted rows awaiting the end-of-turn aggregation pass.
    private var directoryRowRevalidationPending: [String: Set<String>] {
        directoryProjection(\.revalidationPending)
    }
    /// Projects for which that aggregation pass is already scheduled.
    private var directoryRowRevalidationScheduled: Set<String> {
        directoryFlagProjection(\.revalidationScheduled)
    }
    /// Single-flight targeted row reads by session id, owned by the unit
    /// of the row's project (`projectOf[sessionId]`). Automatic visible
    /// revalidation batches several ids into one task and stores that same
    /// task under every requested id, so a tap joins the actual pending
    /// read instead of duplicating it. Read-only projection: writes go
    /// through the owning unit directly.
    private var directoryRowReadTasks: [String: (token: UUID, task: Task<[Wire.SessionSummary], Error>, generation: Int, windowSerial: Int, readOrder: Int, explicit: Bool, ids: [String])] {
        var out: [String: (token: UUID, task: Task<[Wire.SessionSummary], Error>, generation: Int, windowSerial: Int, readOrder: Int, explicit: Bool, ids: [String])] = [:]
        for (_, unit) in projectDirectories {
            for (sessionId, read) in unit.rowReads { out[sessionId] = read }
        }
        return out
    }
    /// Transient per-id demand waiters for targeted reads, owned by the
    /// unit of the row's project. A waiter is resumed when its ticket
    /// settles, is replaced or is retired, so navigation never remains
    /// suspended on an obsolete shared transport task whose per-id
    /// authority has already moved elsewhere. Read-only projection.
    private var directoryRowReadWaiters: [String: [UUID: CheckedContinuation<Void, Never>]] {
        var out: [String: [UUID: CheckedContinuation<Void, Never>]] = [:]
        for (_, unit) in projectDirectories {
            for (sessionId, waiters) in unit.rowWaiters { out[sessionId] = waiters }
        }
        return out
    }
    /// Ids whose latest targeted read ended in a business error. Cached
    /// bodies remain painted, automatic revalidation does not loop, and
    /// the visible retry targets exactly these ids.
    private var directoryRowFailedIds: [String: Set<String>] {
        directoryProjection(\.rowFailedIds)
    }
    /// Monotone clock stamping confirmed creates in directory order.
    private var directoryCreateClock = 0
    /// Confirmation serials of creates per project. A window read
    /// captures the clock at dispatch; creates confirmed behind that
    /// in-flight window are merged in front of its older ordering.
    private var directoryCreateSerials: [String: [String: Int]] {
        directoryProjection(\.createSerials)
    }
    /// Catalog-observed additions per project, stamped on the same
    /// monotonic clock as confirmed creates. These are scoped facts of
    /// the currently active directory, never a complete catalog copy.
    private var directoryWindowAcceptedOrder: [String: Int] {
        directoryProjection(\.windowAcceptedOrder)
    }
    private var directoryRowBodyOrders: [String: [String: Int]] {
        directoryProjection(\.rowBodyOrders)
    }
    /// Compact omission watermarks per project. A successful membership
    /// or targeted read that proves an id absent prevents an older
    /// in-flight window from resurrecting that id; a later addition
    /// serial supersedes the omission.
    private var directoryCatalogOmittedSerials: [String: [String: Int]] {
        directoryProjection(\.catalogOmittedSerials)
    }
    /// Result shape shared by entry/window passes. `ids` is authoritative
    /// ordering; `rows` is only the bounded leading prefix carried by that
    /// reply.
    private struct DirectoryRead {
        var ids: [String]
        var rows: [Wire.SessionSummary]
        /// Confirmed-create clock observed when this window request was
        /// dispatched. Creates with a later serial are newer than this
        /// read and must survive its otherwise authoritative ordering.
        var createWatermark: Int
        /// Dispatch order of this read among window reads of its project.
        var windowOrder: Int
        /// Whether an authoritative ordering already existed when this
        /// window was dispatched. A cold first window uses its complete id
        /// list as the pre-notification baseline without copying it.
        var hadOrderingAtDispatch: Bool
    }
    /// Projects with an outstanding entry read demand (openProject
    /// issued before the grant verified, or a read in flight when the
    /// connection dropped). The reconnect/catalog pass re-issues them —
    /// this is the "重连可见项目仍能重发" path; success clears the mark
    /// so no refresh loop ever forms.
    private var entryPending: Set<String> {
        directoryFlagProjection(\.entryPending)
    }
    /// Projects whose CURRENT visibility period already completed its
    /// entry read — repeated openProject/setProjectVisible calls of
    /// the same entry coalesce to zero reads (§8.3: 目录进入只一次).
    /// Hide, revoke and connection switch reset it: the next entry
    /// revalidates once.
    private var entryDone: Set<String> {
        directoryFlagProjection(\.entryDone)
    }
    /// Current synchronous owner of each project-list surface. The owner
    /// fences row feeds and surface exit so an old screen cannot clear
    /// demand after a newer screen has reclaimed the same project.
    private var projectSurfaceOwners: [String: String] {
        directoryProjection(\.surfaceOwner)
    }

    /// Claims the currently appearing project-list surface and sets its
    /// visible demand synchronously. Reusing the same owner value on a
    /// genuine reopen is valid: the live surface becomes current again.
    public func claimProjectSurface(projectKey: String, owner: String) {
        // Claiming the surface is one explicit activation entry of the
        // unit: the owner/visible facts belong to a scope the caller
        // provably drives, never to a stray write recreating a dead unit.
        _ = ensureProjectDirectoryUnit(projectKey)
        projectDirectories[projectKey]?.surfaceOwner = owner
        projectDirectories[projectKey]?.visible = true
    }

    /// Whether this exact surface still owns the project's visible demand.
    public func isProjectSurfaceOwner(projectKey: String, owner: String) -> Bool {
        projectSurfaceOwners[projectKey] == owner
    }

    /// Synchronously ends only the current owner's surface visibility.
    /// No delayed hide is scheduled, so a stale callback can never wipe a
    /// newer claim. The demand cleanup mirrors the established hide path.
    public func endProjectSurface(projectKey: String, owner: String) {
        guard projectSurfaceOwners[projectKey] == owner else { return }
        projectDirectories[projectKey]?.surfaceOwner = nil
        projectDirectories[projectKey]?.visible = false
        // Freshness is per-entry navigation authority: it dies with the
        // surface so a re-entry can never resolve a tap from the previous
        // entry's confirmed cache — the new entry's real window decides.
        projectDirectories[projectKey]?.freshIds = nil
        projectDirectories[projectKey]?.visibleRows = nil
        projectDirectories[projectKey]?.revalidationPending = nil
        if let unit = projectDirectories[projectKey] {
            let rowReadIds = Array(unit.rowReads.keys)
            for sessionId in rowReadIds {
                unit.rowReads[sessionId]?.task.cancel()
                projectDirectories[projectKey]?.rowReads.removeValue(forKey: sessionId)
            }
            for sessionId in rowReadIds {
                signalDirectoryRowReadWaiters(sessionId: sessionId)
            }
        }
        directoryPageReadTasks[projectKey]?.task.cancel()
        projectDirectories[projectKey]?.pageRead = nil
        projectDirectories[projectKey]?.pageInFlight = nil
        invalidateProjectRead(projectKey)
    }

    /// Invalidate every outstanding fact read of one project: the
    /// generation bump voids in-flight replies (revoked mid-flight
    /// replies never re-install state — §8.3 counterexample) and the
    /// demand dies with the generation unless the caller re-marks it.
    private func invalidateProjectRead(_ projectKey: String) {
        if projectDirectories[projectKey] != nil {
            projectDirectories[projectKey]?.readGeneration = mintDirectoryGeneration()
        }
        projectDirectories[projectKey]?.listRead = nil
        projectDirectories[projectKey]?.entryPending = false
        projectDirectories[projectKey]?.trailingDemand = nil
        projectDirectories[projectKey]?.entryDone = false
        configDemand.remove(projectKey)
        configReadsInFlight.removeValue(forKey: projectKey)
        configRevalidated.removeValue(forKey: projectKey)
    }

    /// The project list screen became visible / hidden (§3 可见生命
    /// 周期). Visibility governs catalog-pass reads and config reads;
    /// hiding never drops the cached list (re-entry paints instantly)
    /// but it voids any read still in flight — its result is for the
    /// screen that left. The visible mark lands BEFORE the grant gate
    /// so opening while verification is in flight keeps the demand
    /// (§8.3: 未验权打开保持可见,核验后重读).
    public func setProjectVisible(_ projectKey: String, _ visible: Bool) async {
        if visible {
            // The mark lands BEFORE the grant gate so opening while
            // verification is in flight survives. Cold entry (no
            // cached list) reads inline; warm re-entry paints the
            // cache instantly and the screen's own openProject
            // revalidates it — both paths share the one funnel, so
            // entryDone coalescing keeps the whole entry at exactly
            // one read however the view sequences them (§8.3: 目录
            // 进入只一次).
            // Visibility is the activation entry of the unit: without
            // the explicit ensure a cold show could never establish the
            // scope every subsequent write belongs to.
            _ = ensureProjectDirectoryUnit(projectKey)
            projectDirectories[projectKey]?.visible = true
            if sessions[projectKey] == nil {
                await openProject(projectKey)
            }
        } else {
            projectDirectories[projectKey]?.visible = false
            // Per-entry navigation freshness ends with visibility (same
            // contract as endProjectSurface).
            projectDirectories[projectKey]?.freshIds = nil
            projectDirectories[projectKey]?.visibleRows = nil
            projectDirectories[projectKey]?.revalidationPending = nil
            if let unit = projectDirectories[projectKey] {
                let rowReadIds = Array(unit.rowReads.keys)
                for sessionId in rowReadIds {
                    unit.rowReads[sessionId]?.task.cancel()
                    projectDirectories[projectKey]?.rowReads.removeValue(forKey: sessionId)
                }
                for sessionId in rowReadIds {
                    signalDirectoryRowReadWaiters(sessionId: sessionId)
                }
            }
            directoryPageReadTasks[projectKey]?.task.cancel()
            projectDirectories[projectKey]?.pageRead = nil
            projectDirectories[projectKey]?.pageInFlight = nil
            invalidateProjectRead(projectKey)
        }
    }

    /// The user opened a project: exactly one coalesced list read per
    /// entry demand — cold entry, visible re-entry and openProject
    /// share this single funnel, so entering the list screen costs ONE
    /// session/list, never two (§8.3 目录进入只一次). The demand is
    /// marked before the grant gate; the read itself carries a
    /// non-reusable UUID token + the project generation, and its write
    /// lands only when the token, the generation, the connection and
    /// the grant are all still the ones it was issued with.
    public func openProject(_ projectKey: String) async {
        // A cancelled caller (the list screen's .task ended when it
        // left) never invests a read: 离开不再投入 — the demand and
        // the dispatch both belong to the live entry action.
        guard !Task.isCancelled else { return }
        // Same entry, demand already answered: the caller coalesces
        // into the completed read — entering the list screen costs
        // ONE session/list, never two, however many entry points the
        // view layer fires.
        if entryDone.contains(projectKey) { return }
        // Opening the project is the explicit activation entry of the
        // unit — the demand it registers can never belong to a dead scope.
        _ = ensureProjectDirectoryUnit(projectKey)
        projectDirectories[projectKey]?.entryPending = true
        guard let client, grantVerified.contains(projectKey) else { return }
        // A read already in flight refreshes the same list — the entry
        // coalesces into it (no duplicate), and a catalog pass would
        // queue its own trailing read instead.
        if sessionListInFlight[projectKey] != nil { return }
        await runSessionListRead(projectKey: projectKey, client: client)
    }

    /// The shared single-flight starter of every project-window read —
    /// catalog passes (stamped with their own catalog generation and
    /// fenced by their pass validity) and standalone entry reads both
    /// dispatch through here, so one project never carries two reads.
    /// The WHOLE read — request, completion funnel and authoritative
    /// window install — runs as one task stored in the slot itself: a
    /// navigation joiner resumes only after the install has landed, so
    /// a row the window satisfies is never re-read and a superseded
    /// owner is never served from the previous entry's cache.
    private func startSessionListRead(projectKey: String,
                                      client: any ServerConnection,
                                      generation mintedGeneration: Int? = nil,
                                      rows: UInt32 = 30,
                                      catalogStamp: Int? = nil,
                                      dropOnTransportDead: Bool = false,
                                      passValid: @escaping () -> Bool = { true }) -> Task<Void, Never>? {
        guard sessionListInFlight[projectKey] == nil else { return nil }
        // Entry reads mint their generation at dispatch; trailing reads
        // carry the ORIGINAL demand's generation — never a re-mint.
        let unitAtDispatch = ensureProjectDirectoryUnit(projectKey)
        let generation = mintedGeneration ?? (projectReadGeneration[projectKey] ?? 0)
        let token = UUID()
        let createWatermark = directoryCreateClock
        directoryWindowReadClock += 1
        let windowOrder = directoryWindowReadClock
        let hadOrderingAtDispatch = sessionOrder[projectKey] != nil
        projectDirectories[projectKey]?.tickPagePass()
        let stamp = catalogStamp ?? catalogGeneration
        let readTask = Task<Void, Never> { [self] in
            do {
                let window = try await client.request(
                    method: "session/window",
                    params: Wire.SessionWindowParams(projectKey: projectKey, rows: rows),
                    as: Wire.SessionWindowResult.self)
                guard self.client === client, passValid() else {
                    clearStaleSlot(projectKey: projectKey, token: token)
                    return
                }
                finishSessionListRead(
                    projectKey: projectKey, token: token, generation: generation,
                    unitGeneration: unitAtDispatch.generation,
                    outcome: .success(DirectoryRead(ids: window.ids,
                                                    rows: window.rows,
                                                    createWatermark: createWatermark,
                                                    windowOrder: windowOrder,
                                                    hadOrderingAtDispatch: hadOrderingAtDispatch)),
                    stillValid: true)
            } catch {
                var transportDead = false
                if case KernelError.disconnected = error { transportDead = true }
                if case KernelError.timedOut = error { transportDead = true }
                guard self.client === client, passValid() else {
                    clearStaleSlot(projectKey: projectKey, token: token)
                    return
                }
                finishSessionListRead(
                    projectKey: projectKey, token: token, generation: generation,
                    unitGeneration: unitAtDispatch.generation,
                    outcome: .failure(error), stillValid: true)
                if transportDead, dropOnTransportDead {
                    // The demand survives the drop: entryPending stays
                    // marked, and the replacement connection's catalog
                    // pass re-issues it.
                    socketDropped(client)
                }
            }
        }
        projectDirectories[projectKey]?.listRead = (token: token, catalogStamp: stamp, task: readTask)
        return readTask
    }

    /// One standalone project-window read, single-flight per project
    /// through the same token machine the catalog pass uses. Entry always
    /// asks for the first 30 rows; the same reply carries the complete
    /// ordering. No blanket session/list is issued on this path.
    private func runSessionListRead(projectKey: String,
                                    client: any ServerConnection,
                                    generation mintedGeneration: Int? = nil,
                                    rows: UInt32 = 30) async {
        guard let readTask = startSessionListRead(
            projectKey: projectKey, client: client,
            generation: mintedGeneration, rows: rows,
            dropOnTransportDead: true) else { return }
        await readTask.value
    }

    /// Remove an in-flight slot only when it still holds THIS token —
    /// a superseded reply never erases its replacement's slot.
    private func clearStaleSlot(projectKey: String, token: UUID) {
        if sessionListInFlight[projectKey]?.token == token {
            projectDirectories[projectKey]?.listRead = nil
        }
    }

    /// The single completion funnel of every project-list read:
    /// the slot clears only for the exact token; the write lands only
    /// when the generation, the grant and the connection validity all
    /// still hold; a demanded project whose invalidation raced the
    /// flight gets exactly ONE trailing read.
    private func finishSessionListRead(
        projectKey: String, token: UUID, generation: Int,
        unitGeneration: Int,
        outcome: Result<DirectoryRead, Error>, stillValid: Bool
    ) {
        // The completion stamp belongs to the slot being cleared — a
        // read's coverage is the pass generation it was dispatched
        // under, even when its write later voids.
        let stamp = sessionListInFlight[projectKey]?.token == token
            ? sessionListInFlight[projectKey]?.catalogStamp : nil
        clearStaleSlot(projectKey: projectKey, token: token)
        // The unit itself must still be the one this read was dispatched
        // under (§5.5.1): a destroyed-and-recreated unit can never match
        // because its generation came from the never-reset global clock.
        guard stillValid,
              projectDirectories[projectKey]?.generation == unitGeneration,
              (projectReadGeneration[projectKey] ?? 0) == generation,
              grantVerified.contains(projectKey) else { return }
        if let stamp { projectDirectories[projectKey]?.listCompleted = stamp }
        switch outcome {
        case let .success(read):
            projectDirectories[projectKey]?.entryPending = false
            projectDirectories[projectKey]?.entryDone = true
            projectDirectories[projectKey]?.windowError = false
            projectListErrors.removeValue(forKey: projectKey)
            // This window's ordering was minted before any create whose
            // confirmation serial is newer than the request watermark.
            // Merge exactly those confirmed ids in front of this one
            // read; never treat the whole cache as authoritative truth.
            // Membership reconciliation happens exactly once, inside
            // applySessionWindow, BEFORE anything publishes: confirmed
            // creates newer than the dispatch watermark survive, and a
            // more recent proven omission beats an earlier addition.
            // Overlaying here first would double-insert and strip facts.
            applySessionWindow(projectKey: projectKey, ids: read.ids,
                               rows: read.rows,
                               createWatermark: read.createWatermark,
                               manual: true,
                               windowOrder: read.windowOrder)
            // A cold first window can finish after notification windows
            // have already installed the current complete ordering. The
            // difference of those two complete orderings is exactly the
            // notification-created prefix membership; never infer that the
            // old window's absent tail needs a catalog-wide body read.
            if !read.hadOrderingAtDispatch,
               (directoryWindowAcceptedOrder[projectKey] ?? 0) > read.windowOrder,
               let client = self.client {
                let baselineIds = Set(read.ids)
                let fresh = sessionDirectoryFreshIds[projectKey] ?? []
                let failed = directoryRowFailedIds[projectKey] ?? []
                let createSerials = directoryCreateSerials[projectKey] ?? [:]
                let createRecoveryExcludedIds =
                    createRecoveryExcludedSessionIds(projectKey: projectKey)
                var targets: [String] = []
                for sessionId in sessionOrder[projectKey] ?? [] {
                    guard !baselineIds.contains(sessionId),
                          !fresh.contains(sessionId),
                          !failed.contains(sessionId),
                          !createRecoveryExcludedIds.contains(sessionId),
                          (createSerials[sessionId] ?? 0) <= read.createWatermark
                    else { continue }
                    targets.append(sessionId)
                }
                var start = 0
                while start < targets.count {
                    let end = min(start + 30, targets.count)
                    _ = startSessionRowRead(projectKey: projectKey,
                                            requestedIds: Array(targets[start..<end]),
                                            client: client)
                    start = end
                }
            }
        case let .failure(error):
            var transportDead = false
            if case KernelError.disconnected = error { transportDead = true }
            if case KernelError.timedOut = error { transportDead = true }
            if !transportDead {
                // A business answer — even a failure — ENDS this
                // entry's demand: the failure is a visible per-project
                // error the user retries deliberately, never an
                // automatic re-read the screen's own second entry
                // point would issue (§8.3: 首入业务失败只读一次).
                projectDirectories[projectKey]?.entryPending = false
                projectDirectories[projectKey]?.entryDone = true
            }
            // The project row stays whatever it was; the failure is a
            // visible, per-project business error — never a
            // physical-drop misclassification. This window failure is
            // the NEWEST visible operation failure: a page-failure mark
            // of an earlier operation must never redirect the user's
            // retry away from the operation that actually failed last.
            projectDirectories[projectKey]?.pageFailed = nil
            // A failed window revalidates nothing: the freshness
            // authority of the previous successful window dies with this
            // attempt, so a tap can never be authorized by a cached owner
            // the newest verified read could not confirm. Rows keep
            // drawing from cache; only an explicit targeted read can
            // re-enter navigation authority, and the visible
            // project error itself is never retried implicitly.
            projectDirectories[projectKey]?.freshIds = nil
            // Independent row failures survive this window failure:
            // clearing them would silently re-arm automatic retries of
            // rows whose explicit retry never happened.
            projectDirectories[projectKey]?.windowError = true
            projectListErrors[projectKey] =
                directoryFailureText(title: "会话列表读取失败", error: error)
        }
        refreshAllUnknown()
        evaluateAllSubs()
        // The invalidation that raced this read is owed exactly one
        // trailing read — bound to the ORIGINAL demand. The dispatch
        // re-validates inside its own task: a pop enqueued behind this
        // completion runs first, so the trailing read must find the
        // visibility generation and the demand itself still live —
        // never re-minting them (§8.3: 尾读用原代号,退出后零 RPC).
        let owedGeneration = projectDirectories[projectKey]?.trailingDemand
        projectDirectories[projectKey]?.trailingDemand = nil
        if let owedGeneration,
           sessionListInFlight[projectKey] == nil, let client {
            Task { [self] in
                guard self.client === client,
                      (projectReadGeneration[projectKey] ?? 0) == owedGeneration,
                      visibleProjects.contains(projectKey)
                          || entryPending.contains(projectKey)
                else { return }
                await runSessionListRead(projectKey: projectKey, client: client,
                                         generation: owedGeneration)
            }
        }
    }

    /// Explicitly retry the directory after a visible failure. Retry is
    /// a deliberate user action only: it keeps the project's original
    /// read/config generation intact, keeps all already painted rows in
    /// place, and performs the normal single entry window read. The
    /// visible failure stays painted while the retry is in flight. A
    /// second tap coalesces into the in-flight retry instead of
    /// invalidating it or dispatching a duplicate; nothing calls this
    /// from a completion handler, so failures never create an implicit
    /// busy loop.
    public func retryProjectDirectory(_ projectKey: String) async {
        guard visibleProjects.contains(projectKey) || sessions[projectKey] != nil
            || sessionOrder[projectKey] != nil else { return }
        if directoryPageFailedProjects[projectKey]?.isEmpty == false {
            await retrySessionDirectoryPage(projectKey: projectKey)
            return
        }
        guard sessionListInFlight[projectKey] == nil else { return }
        // The retry re-enters the visible surface: it is an explicit
        // activation entry of the unit exactly like the original entry.
        _ = ensureProjectDirectoryUnit(projectKey)
        projectDirectories[projectKey]?.entryDone = false
        projectDirectories[projectKey]?.visible = true
        projectDirectories[projectKey]?.entryPending = true
        guard let client, grantVerified.contains(projectKey) else { return }
        await runSessionListRead(projectKey: projectKey, client: client)
    }

    /// Exact ordered automatic page chosen at dispatch time. Selection starts
    /// at the authoritative model boundary, or at a witnessed missing row only
    /// when that row lies beyond the boundary's own 30-row page. Existing,
    /// failed and in-flight rows are skipped rather than billed.
    public func prepareAutomaticSessionPage(projectKey: String,
                                            boundaryId: String,
                                            targetMissingId: String?,
                                            targetOrdinalHint: Int? = nil) -> (ids: [String], ordinals: [Int], startOrdinal: Int, endOrdinal: Int, targetOrdinal: Int)? {
        guard canAutomaticallyPageSessions(projectKey: projectKey,
                                           boundaryId: boundaryId),
              let order = sessionOrder[projectKey],
              let boundary = sessionDirectoryBoundaries[projectKey] else { return nil }
        let generation = { _ = ensureProjectDirectoryUnit(projectKey); return projectReadGeneration[projectKey] ?? 0 }()
        let windowSerial = directoryWindowSerials[projectKey] ?? 0
        // The eligibility predicate is the directory's own: a row is
        // selectable only while it has no body, no sticky failure and no
        // covering read ticket of the SAME generation and window serial.
        let selection = selectMissingRows(
            order: order,
            boundary: MissingRowBoundary(rowId: boundary.rowId, ordinal: boundary.ordinal),
            target: targetMissingId.map { (id: $0, ordinal: targetOrdinalHint ?? -1) },
            isEligible: { id in
                if sessionRowsById[id] != nil { return false }
                if directoryRowFailedIds[projectKey]?.contains(id) == true { return false }
                if let read = directoryRowReadTasks[id],
                   read.generation == generation,
                   read.windowSerial == windowSerial { return false }
                return true
            })
        guard let selection else { return nil }
        return (selection.ordinals.map { order[$0] },
                selection.ordinals,
                selection.startOrdinal,
                selection.endOrdinal,
                selection.targetOrdinal)
    }

    /// Automatic bottom-edge demand is narrower than the manual button: the
    /// exact current first-missing boundary must be supplied, no page error
    /// may be outstanding, and a failed boundary row is never retried by
    /// scrolling. Failed rows beyond that unrelated boundary do not block it.
    public func canAutomaticallyPageSessions(projectKey: String,
                                             boundaryId: String) -> Bool {
        guard client != nil,
              visibleProjects.contains(projectKey),
              grantVerified.contains(projectKey),
              projectListErrors[projectKey] == nil,
              sessionListInFlight[projectKey] == nil,
              directoryPageInFlight[projectKey] == nil,
              directoryPageFailedProjects[projectKey] == nil,
              sessionDirectoryComplete[projectKey] == false,
              sessionDirectoryBoundaries[projectKey]?.rowId == boundaryId else { return false }
        // A failed row is excluded while selecting the automatic batch; it
        // must not veto an independently focused healthy neighbour.
        return true
    }


    /// Actual task handles of the shared reads a focus handler may join
    /// instead of duplicating. Joining never cancels the joined read.
    public func directoryPageReadTask(projectKey: String) -> Task<[Wire.SessionSummary], Error>? {
        guard directoryPageInFlight[projectKey] != nil else { return nil }
        return directoryPageReadTasks[projectKey]?.task
    }

    /// Resume and remove every demand waiter registered for one row ticket.
    /// The event means only that the ticket's per-id authority changed or
    /// settled; callers re-read the authoritative state before acting.
    private func signalDirectoryRowReadWaiters(sessionId: String) {
        // The waiter slot lives in the owning project's unit; a revoked
        // project destroys the unit first, after which this lookup is a
        // no-op and no re-entrant code can observe the dead slot.
        guard let projectKey = projectOf[sessionId],
              projectDirectories[projectKey] != nil,
              let waiters = projectDirectories[projectKey]?.rowWaiters[sessionId],
              !waiters.isEmpty else { return }
        projectDirectories[projectKey]?.rowWaiters.removeValue(forKey: sessionId)
        for continuation in waiters.values {
            continuation.resume()
        }
    }

    /// Cancel one demand waiter without touching the underlying read. If
    /// the row signal already won the removal race, this is a no-op.
    private func cancelDirectoryRowReadWaiter(sessionId: String, waiterId: UUID) {
        guard let projectKey = projectOf[sessionId],
              projectDirectories[projectKey] != nil,
              var waiters = projectDirectories[projectKey]?.rowWaiters[sessionId],
              let continuation = waiters.removeValue(forKey: waiterId) else { return }
        if waiters.isEmpty {
            projectDirectories[projectKey]?.rowWaiters.removeValue(forKey: sessionId)
        } else {
            projectDirectories[projectKey]?.rowWaiters[sessionId] = waiters
        }
        continuation.resume()
    }

    /// Wait for the next settlement, replacement or retirement of the row
    /// ticket current when this waiter is registered. Registration and all
    /// signals are main-actor serialized, so a completion cannot be missed
    /// between observing the ticket and suspending here. Cancellation only
    /// abandons this navigation's demand; it never cancels the shared read.
    private func waitForDirectoryRowDemand(sessionId: String, expectedToken: UUID) async {
        let waiterId = UUID()
        await withTaskCancellationHandler {
            await withCheckedContinuation { continuation in
                guard !Task.isCancelled,
                      directoryRowReadTasks[sessionId]?.token == expectedToken
                else {
                    continuation.resume()
                    return
                }
                if let projectKey = projectOf[sessionId],
                   projectDirectories[projectKey] != nil {
                    var waiters = projectDirectories[projectKey]?.rowWaiters[sessionId] ?? [:]
                    waiters[waiterId] = continuation
                    projectDirectories[projectKey]?.rowWaiters[sessionId] = waiters
                } else {
                    continuation.resume()
                }
            }
        } onCancel: {
            Task { @MainActor [weak self] in
                self?.cancelDirectoryRowReadWaiter(sessionId: sessionId,
                                                   waiterId: waiterId)
            }
        }
    }

    /// Actual task handle of an in-flight point read, for a focus handler
    /// whose automatic batch was re-filtered around that row. Joining never
    /// cancels the point read.
    public func directoryRowReadTask(sessionId: String) -> Task<[Wire.SessionSummary], Error>? {
        directoryRowReadTasks[sessionId]?.task
    }

    public func sessionListReadTask(projectKey: String) -> Task<Void, Never>? {
        sessionListInFlight[projectKey]?.task
    }

    /// True when the in-flight shared page or row read already bills this
    /// session, including a native accepted VoiceOver batch in either order.
    public func directoryReadCovers(projectKey: String, sessionId: String) -> Bool {
        directoryPageReadTasks[projectKey]?.ids.contains(sessionId) == true ||
            directoryRowReadTasks[sessionId] != nil
    }

    /// Dispatch one automatic bottom-edge page after the same mutation-time
    /// validation. This never retries a failed page and remains subordinate
    /// to the shared single-flight/token/generation fencing below.
    @discardableResult
    public func loadAutomaticSessions(projectKey: String,
                                      boundaryId: String,
                                      preparedIds: [String],
                                      admission: (@MainActor ([String]) -> Bool)? = nil) async -> Bool {
        guard canAutomaticallyPageSessions(projectKey: projectKey,
                                           boundaryId: boundaryId),
              !preparedIds.isEmpty,
              Set(preparedIds).count <= 30 else { return false }
        return await loadSessionPage(projectKey: projectKey,
                                     automatic: true,
                                     preparedIds: preparedIds,
                                     admission: admission)
    }

    /// Manual pagination: request exactly the next 30 ids in the server
    /// ordering (the final request is the partial remainder). The request
    /// is single-flight, generation/client/token guarded, and never
    /// auto-retried. Existing rows stay painted on failure. Manual pages
    /// deliberately remain unrestricted by automatic edge-demand state.
    public func loadMoreSessions(projectKey: String) async {
        await loadSessionPage(projectKey: projectKey)
    }

    /// Returns true only when an actual session/list RPC was issued on wire,
    /// even if that RPC failed as a business matter; false means the read was
    /// suppressed or never admitted and nothing was sent.
    @discardableResult
    private func loadSessionPage(projectKey: String,
                                 automatic: Bool = false,
                                 preparedIds: [String]? = nil,
                                 admission: (@MainActor ([String]) -> Bool)? = nil) async -> Bool {
        guard !Task.isCancelled,
              let client,
              visibleProjects.contains(projectKey),
              grantVerified.contains(projectKey),
              directoryPageInFlight[projectKey] == nil,
              let order = sessionOrder[projectKey] else { return false }
        // Automatic edge demand stays fenced by outstanding project errors
        // and in-flight window reads. Manual pagination deliberately keeps
        // its established unrestricted explicit-retry eligibility.
        if automatic {
            guard projectListErrors[projectKey] == nil,
                  sessionListInFlight[projectKey] == nil else { return false }
        }
        directoryWindowReadClock += 1
        let readOrder = directoryWindowReadClock
        let unitAtDispatch = ensureProjectDirectoryUnit(projectKey)
        let generation = projectReadGeneration[projectKey] ?? 0
        let pagePass = directoryPagePass[projectKey] ?? 0
        let windowSerial = directoryWindowSerials[projectKey] ?? 0
        let candidateIds: [String]
        if let outstandingIds = directoryPageFailedProjects[projectKey] {
            candidateIds = outstandingIds
        } else {
            candidateIds = order
        }
        let membership = directoryOrderMembership[projectKey] ?? Set(order)
        var nextIds: [String] = []
        nextIds.reserveCapacity(min(30, candidateIds.count))
        if automatic {
            guard let preparedIds else { return false }
            // The immutable controller/model batch is validated against the
            // same generation and window; it is never recomputed into an
            // ordinal approximation here. Rows already billed to a pending
            // same-generation/same-window point read are re-filtered out in
            // case their eligibility changed since the batch was prepared.
            nextIds = preparedIds.filter {
                guard membership.contains($0),
                      sessionRowsById[$0] == nil,
                      directoryRowFailedIds[projectKey]?.contains($0) != true else { return false }
                if let read = directoryRowReadTasks[$0],
                   read.generation == generation,
                   read.windowSerial == windowSerial { return false }
                return true
            }
        } else {
            for id in candidateIds
            where sessionRowsById[id] == nil && membership.contains(id) {
                if let read = directoryRowReadTasks[id],
                   read.generation == generation,
                   read.windowSerial == windowSerial {
                    continue
                }
                nextIds.append(id)
                if nextIds.count == 30 { break }
            }
        }
        guard !nextIds.isEmpty else { return false }
        let token = UUID()
        var issuedToWire = false
        projectDirectories[projectKey]?.pageInFlight = token
        let task = Task<[Wire.SessionSummary], Error> { [self] in
            // The read is often queued behind an entry/window read. Recheck
            // every mutation-time precondition immediately before the RPC:
            // validation at scheduling time alone can otherwise spend the
            // owned page slot on a stale client, generation, pass or window.
            let automaticPreconditionsValid = !automatic || (
                projectListErrors[projectKey] == nil &&
                sessionListInFlight[projectKey] == nil &&
                visibleProjects.contains(projectKey)
            )
            let currentClientMatches: Bool
            if let currentClient = self.client {
                currentClientMatches =
                    ObjectIdentifier(currentClient as AnyObject) ==
                    ObjectIdentifier(client as AnyObject)
            } else {
                currentClientMatches = false
            }
            guard !Task.isCancelled,
                  currentClientMatches,
                  grantVerified.contains(projectKey),
                  directoryPageInFlight[projectKey] == token,
                  (projectReadGeneration[projectKey] ?? 0) == generation,
                  (directoryPagePass[projectKey] ?? 0) == pagePass,
                  (directoryWindowSerials[projectKey] ?? 0) == windowSerial,
                  automaticPreconditionsValid else {
                await finishSessionDirectoryPage(projectKey: projectKey,
                                                 requestedIds: nextIds,
                                                 token: token,
                                                 generation: generation,
                                                 unitGeneration: unitAtDispatch.generation,
                                                 pagePass: pagePass,

                                                 readOrder: readOrder,
                                                 client: client,
                                                 outcome: .failure(CancellationError()))
                return []
            }
            // Automatic touch-demand admission is billed exactly once, here,
            // immediately before the wire request and only while the owning
            // controller's epoch and interaction state are still valid. A
            // superseded or exhausted gesture suppresses the RPC entirely:
            // no wire, no error surface, and the page slot is released.
            if let admission, !admission(nextIds) {
                await finishSessionDirectoryPage(projectKey: projectKey,
                                                 requestedIds: nextIds,
                                                 token: token,
                                                 generation: generation,
                                                 unitGeneration: unitAtDispatch.generation,
                                                 pagePass: pagePass,

                                                 readOrder: readOrder,
                                                 client: client,
                                                 outcome: .failure(CancellationError()))
                return []
            }
            issuedToWire = true
            do {
                let rows = try await client.request(
                    method: "session/list",
                    params: Wire.SessionListParams(projectKey: projectKey,
                                                   sessionIds: nextIds),
                    as: [Wire.SessionSummary].self)
                await finishSessionDirectoryPage(projectKey: projectKey,
                                                 requestedIds: nextIds,
                                                 token: token,
                                                 generation: generation,
                                                 unitGeneration: unitAtDispatch.generation,
                                                 pagePass: pagePass,

                                                 readOrder: readOrder,
                                                 client: client,
                                                 outcome: .success(rows))
                return rows
            } catch {
                await finishSessionDirectoryPage(projectKey: projectKey,
                                                 requestedIds: nextIds,
                                                 token: token,
                                                 generation: generation,
                                                 unitGeneration: unitAtDispatch.generation,
                                                 pagePass: pagePass,

                                                 readOrder: readOrder,
                                                 client: client,
                                                 outcome: .failure(error))
                throw error
            }
        }
        projectDirectories[projectKey]?.pageRead = (token: token,
                                              task: task,
                                              ids: nextIds,
                                              generation: generation,
                                              pagePass: pagePass)
        _ = try? await task.value
        return issuedToWire
    }

    /// Complete one bottom-page read once. The shared task lets covered row
    /// selections join without a duplicate request; token-guarded cleanup
    /// means a superseded completion can never release a replacement page.
    private func finishSessionDirectoryPage(
        projectKey: String,
        requestedIds: [String],
        token: UUID,
        generation: Int,
        unitGeneration: Int,
        pagePass: Int,
        readOrder: Int,
        client: any ServerConnection,
        outcome: Result<[Wire.SessionSummary], Error>
    ) async {
        if directoryPageReadTasks[projectKey]?.token == token {
            projectDirectories[projectKey]?.pageRead = nil
        }
        if directoryPageInFlight[projectKey] == token {
            projectDirectories[projectKey]?.pageInFlight = nil
        }
        // Fencing is by connection, pagination pass and read generation —
        // never by exact ordering equality: an independent row read that
        // evicts one archived id rewrites the ordering, and that must not
        // swallow this page's disjoint successful bodies. Resurrection of
        // the evicted id itself is fenced per-id inside
        // applySessionDirectoryPage through live ordering membership.
        guard self.client === client,
              projectDirectories[projectKey]?.generation == unitGeneration,
              (directoryPagePass[projectKey] ?? 0) == pagePass,
              (projectReadGeneration[projectKey] ?? 0) == generation,
              grantVerified.contains(projectKey) else { return }
        switch outcome {
        case let .success(rows):
            applySessionDirectoryPage(projectKey: projectKey,
                                      requestedIds: requestedIds,
                                      rows: rows,
                                      bodyOrder: readOrder)
        case let .failure(error):
            if error is CancellationError { return }
            var transportDead = false
            if case KernelError.disconnected = error { transportDead = true }
            if case KernelError.timedOut = error { transportDead = true }
            if transportDead {
                socketDropped(client)
            } else {
                let hadFailedPage = directoryPageFailedProjects[projectKey] != nil
                let liveMembership = directoryOrderMembership[projectKey]
                    ?? Set(sessionOrder[projectKey] ?? [])
                // Retry of a failed subset never drops still-unsatisfied
                // outstanding ids: targeted ids skipped at dispatch because
                // an independent point read already has them in flight keep
                // their place in the original page retry, and ids a subset
                // success never resolved stay outstanding. Previously
                // recorded ids come first so the original ordering is kept;
                // newly failing requested ids append in request order.
                var outstandingIds = directoryPageFailedProjects[projectKey] ?? []
                for id in requestedIds
                where !outstandingIds.contains(id) {
                    outstandingIds.append(id)
                }
                outstandingIds.removeAll {
                    !liveMembership.contains($0) || sessionRowsById[$0] != nil
                }
                if outstandingIds.isEmpty {
                    projectDirectories[projectKey]?.pageFailed = nil
                    if hadFailedPage {
                        projectListErrors.removeValue(forKey: projectKey)
                    }
                } else {
                    projectDirectories[projectKey]?.pageFailed = outstandingIds
                    // Independent row failures are not this page's failure:
                    // they stay marked so no implicit visible revalidation
                    // re-reads rows the user never retried.
                    projectListErrors[projectKey] =
                        directoryFailureText(title: "会话分页读取失败", error: error)
                }
            }
        }
    }

    /// Same-identity reconnect transport reset of every directory unit
    /// (§5.5.2/§5.5.5 adopt): each unit's `resetTransport` runs inside
    /// the dictionary mutation — list slot cleared, page and row reads
    /// collected, waiters collected, freshness facts voided — then the
    /// collected tasks cancel and the continuations resume against
    /// already-cleared slots. `visible`, `entryPending`, `surfaceOwner`
    /// and the published ordering survive by design, and the read
    /// generation re-mints from the never-reset global clock.
    private func resetDirectoryTransport() {
        var cancellers: [() -> Void] = []
        var waiters: [CheckedContinuation<Void, Never>] = []
        for key in projectDirectories.keys {
            guard projectDirectories[key] != nil else { continue }
            let work = projectDirectories[key]!.resetTransport()
            cancellers.append(contentsOf: work.cancellers)
            waiters.append(contentsOf: work.waiters)
            projectDirectories[key]?.readGeneration = mintDirectoryGeneration()
        }
        for cancel in cancellers { cancel() }
        for continuation in waiters { continuation.resume() }
    }

    /// Cross-identity destruction of every directory unit (§5.5.5): the
    /// fixed per-unit order — unit removed first, tasks cancelled second,
    /// continuations resumed third — applied to all units at once.
    private func destroyAllDirectoryUnits() {
        let keys = Array(projectDirectories.keys)
        for key in keys {
            dropDirectory(key)
        }
    }

    /// Replace the complete visible row-id set for one list surface. This
    /// synchronous surface fact is accepted even before verification or
    /// view appearance completes; every dispatch gate still applies when
    /// the queued work drains. Project departure clears the set.
    public func setVisibleSessionRows(projectKey: String, ids: Set<String>) {
        let previous = directoryVisibleRows[projectKey] ?? []
        projectDirectories[projectKey]?.visibleRows = ids.isEmpty ? nil : ids
        let removed = previous.subtracting(ids)
        if !removed.isEmpty {
            projectDirectories[projectKey]?.revalidationPending?.subtract(removed)
            if directoryRowRevalidationPending[projectKey]?.isEmpty == true {
                projectDirectories[projectKey]?.revalidationPending = nil
            }
        }
        queueVisibleSessionRevalidation(projectKey: projectKey)
    }

    /// Queue the stale cached rows actually mounted in the list. The
    /// authoritative membership supplies scope in O(1); the visible set
    /// itself is the only collection scanned. Aggregation is held to the
    /// end of the turn so independently mounted rows coalesce.
    private func queueVisibleSessionRevalidation(projectKey: String) {
        guard visibleProjects.contains(projectKey),
              grantVerified.contains(projectKey),
              entryDone.contains(projectKey),
              let membership = directoryOrderMembership[projectKey] else { return }
        let visible = directoryVisibleRows[projectKey] ?? []
        let fresh = sessionDirectoryFreshIds[projectKey] ?? []
        let failed = directoryRowFailedIds[projectKey] ?? []
        let stale = visible.filter { sessionId in
            membership.contains(sessionId)
                && sessionRowsById[sessionId] != nil
                && !fresh.contains(sessionId)
                && !failed.contains(sessionId)
        }
        guard !stale.isEmpty else { return }
        projectDirectories[projectKey]?.revalidationPending =
            (projectDirectories[projectKey]?.revalidationPending ?? []).union(stale)
        guard !directoryRowRevalidationScheduled.contains(projectKey) else { return }
        projectDirectories[projectKey]?.revalidationScheduled = true
        Task { [self] in
            await Task.yield()
            drainVisibleSessionRevalidation(projectKey: projectKey)
        }
    }

    /// Dispatch bounded batches for the aggregated mounted stale rows.
    /// Only the pending ids are inspected; each request contains at most
    /// 30 explicitly requested ids. Ids already covered by a current read
    /// stay single-flight, and failed business reads never loop.
    private func drainVisibleSessionRevalidation(projectKey: String) {
        projectDirectories[projectKey]?.revalidationScheduled = false
        let pending = projectDirectories[projectKey]?.revalidationPending ?? []
        projectDirectories[projectKey]?.revalidationPending = nil
        guard !pending.isEmpty,
              let client,
              visibleProjects.contains(projectKey),
              grantVerified.contains(projectKey),
              let membership = directoryOrderMembership[projectKey] else { return }
        let visible = directoryVisibleRows[projectKey] ?? []
        let fresh = sessionDirectoryFreshIds[projectKey] ?? []
        let failed = directoryRowFailedIds[projectKey] ?? []
        let generation = { _ = ensureProjectDirectoryUnit(projectKey); return projectReadGeneration[projectKey] ?? 0 }()
        let windowSerial = directoryWindowSerials[projectKey] ?? 0
        let pagePass = directoryPagePass[projectKey] ?? 0
        var pageIds = Set<String>()
        if let pageRead = directoryPageReadTasks[projectKey],
           directoryPageInFlight[projectKey] == pageRead.token,
           pageRead.generation == generation,
           pageRead.pagePass == pagePass {
            pageIds = Set(pageRead.ids)
        }
        var batches: [[String]] = [[]]
        for sessionId in pending {
            guard membership.contains(sessionId),
                  visible.contains(sessionId),
                  sessionRowsById[sessionId] != nil,
                  !fresh.contains(sessionId),
                  !failed.contains(sessionId),
                  !pageIds.contains(sessionId) else { continue }
            if let read = directoryRowReadTasks[sessionId],
               read.generation == generation,
               read.windowSerial == windowSerial {
                continue
            }
            if batches[batches.count - 1].count == 30 {
                batches.append([])
            }
            batches[batches.count - 1].append(sessionId)
        }
        for ids in batches where !ids.isEmpty {
            _ = startSessionRowRead(projectKey: projectKey,
                                    requestedIds: ids,
                                    client: client)
        }
    }

    /// Start one targeted row-body read. Every requested id is covered by
    /// at most one task; callers never receive a token they can reuse.
    /// The result is fenced by connection, grant, read generation and the
    /// authoritative-window serial current at dispatch.
    @discardableResult
    private func startSessionRowRead(
        projectKey: String,
        requestedIds: [String],
        explicit: Bool = false,
        client: any ServerConnection
    ) -> Task<[Wire.SessionSummary], Error>? {
        let unitAtDispatch = ensureProjectDirectoryUnit(projectKey)
        let generation = projectReadGeneration[projectKey] ?? 0
        let windowSerial = directoryWindowSerials[projectKey] ?? 0
        let pagePass = directoryPagePass[projectKey] ?? 0
        var pageIds = Set<String>()
        if let pageRead = directoryPageReadTasks[projectKey],
           directoryPageInFlight[projectKey] == pageRead.token,
           pageRead.generation == generation,
           pageRead.pagePass == pagePass {
            pageIds = Set(pageRead.ids)
        }
        var ids: [String] = []
        var seen = Set<String>()
        for sessionId in requestedIds {
            guard seen.insert(sessionId).inserted,
                  !pageIds.contains(sessionId) else { continue }
            if let existing = directoryRowReadTasks[sessionId],
               existing.generation == generation,
               existing.windowSerial == windowSerial {
                continue
            }
            ids.append(sessionId)
            if ids.count == 30 { break }
        }
        guard !ids.isEmpty,
              grantVerified.contains(projectKey),
              let membership = directoryOrderMembership[projectKey],
              ids.contains(where: { membership.contains($0) })
        else { return nil }
        directoryWindowReadClock += 1
        let readOrder = directoryWindowReadClock
        let token = UUID()
        let task = Task<[Wire.SessionSummary], Error> { [self] in
            do {
                let rows = try await client.request(
                    method: "session/list",
                    params: Wire.SessionListParams(projectKey: projectKey,
                                                   sessionIds: ids),
                    as: [Wire.SessionSummary].self)
                await finishSessionRowRead(projectKey: projectKey,
                                           requestedIds: ids,
                                           token: token,
                                           generation: generation,
                                           unitGeneration: unitAtDispatch.generation,
                                           windowSerial: windowSerial,
                                           readOrder: readOrder,
                                           client: client,
                                           outcome: .success(rows))
                return rows
            } catch {
                await finishSessionRowRead(projectKey: projectKey,
                                           requestedIds: ids,
                                           token: token,
                                           generation: generation,
                                           unitGeneration: unitAtDispatch.generation,
                                           windowSerial: windowSerial,
                                           readOrder: readOrder,
                                           client: client,
                                           outcome: .failure(error))
                throw error
            }
        }
        _ = ensureProjectDirectoryUnit(projectKey)
        for sessionId in ids {
            let explicitRetry = explicit
                || (directoryRowReadTasks[sessionId]?.explicit == true
                    && directoryRowFailedIds[projectKey]?.contains(sessionId) == true)
            if directoryRowReadTasks[sessionId] != nil {
                signalDirectoryRowReadWaiters(sessionId: sessionId)
            }
            projectDirectories[projectKey]?.rowReads[sessionId] = (token: token,
                                                task: task,
                                                generation: generation,
                                                windowSerial: windowSerial,
                                                readOrder: readOrder,
                                                explicit: explicitRetry,
                                                ids: ids)
        }
        return task
    }

    /// Complete a targeted row read once. A late result writes nothing:
    /// omission remains authoritative removal only inside the same window
    /// generation, while transport errors follow the existing socket-drop
    /// policy rather than becoming row business failures.
    private func finishSessionRowRead(
        projectKey: String,
        requestedIds: [String],
        token: UUID,
        generation: Int,
        unitGeneration: Int,
        windowSerial: Int,
        readOrder: Int,
        client: any ServerConnection,
        outcome: Result<[Wire.SessionSummary], Error>
    ) async {
        // The per-id ticket is the installation authority. A newer window
        // may already have retired some ids of this batched read while
        // leaving other batched ids valid; only ids still carrying this
        // exact token may install either success or failure. Releasing the
        // ticket and installing the outcome happen in this one completion,
        // so the still-relevant result is published exactly once and never
        // re-armed merely because the ordering serial changed.
        var coveredIds: [String] = []
        coveredIds.reserveCapacity(requestedIds.count)
        for sessionId in requestedIds
        where projectDirectories[projectKey]?.rowReads[sessionId]?.token == token {
            coveredIds.append(sessionId)
            projectDirectories[projectKey]?.rowReads.removeValue(forKey: sessionId)
            signalDirectoryRowReadWaiters(sessionId: sessionId)
        }
        guard self.client === client,
              (projectReadGeneration[projectKey] ?? 0) == generation,
              grantVerified.contains(projectKey) else { return }
        let currentWindowSerial = directoryWindowSerials[projectKey] ?? 0
        let settledOrders = directoryRowBodyOrders[projectKey] ?? [:]
        var installableIds = coveredIds.filter { sessionId in
            if let newerRead = directoryRowReadTasks[sessionId],
               newerRead.readOrder > readOrder {
                return false
            }
            return (settledOrders[sessionId] ?? 0) <= readOrder
        }
        if currentWindowSerial != windowSerial {
            // A window landed while this point proof was in flight. The
            // selection scope survives ordering movement, but only rows
            // still in the authoritative membership and not freshly
            // supplied by that newer window may use the older proof.
            // A point read dispatched after the accepted window is the
            // newer per-id fact even when that window carried the id.
            let membership = directoryOrderMembership[projectKey]
                ?? Set(sessionOrder[projectKey] ?? [])
            let fresh = sessionDirectoryFreshIds[projectKey] ?? []
            let latestAcceptedWindowOrder = directoryWindowAcceptedOrder[projectKey] ?? 0
            installableIds = installableIds.filter {
                membership.contains($0)
                    && (readOrder > latestAcceptedWindowOrder
                        || !fresh.contains($0))
            }
        }
        guard !installableIds.isEmpty else { return }
        let installableSet = Set(installableIds)
        switch outcome {
        case let .success(rows):
            projectDirectories[projectKey]?.rowFailedIds?.subtract(installableSet)
            if directoryRowFailedIds[projectKey]?.isEmpty == true {
                projectDirectories[projectKey]?.rowFailedIds = nil
            }
            if currentWindowSerial == windowSerial
                || readOrder > (directoryWindowAcceptedOrder[projectKey] ?? 0) {
                applySessionDirectoryPage(projectKey: projectKey,
                                          requestedIds: installableIds,
                                          rows: rows,
                                          bodyOrder: readOrder)
            } else {
                let proofRows = rows.filter { installableSet.contains($0.id) }
                let proofIds = installableIds.filter { sessionId in
                    proofRows.contains { $0.id == sessionId }
                }
                if !proofIds.isEmpty {
                    applySessionDirectoryPage(projectKey: projectKey,
                                              requestedIds: proofIds,
                                              rows: proofRows,
                                              bodyOrder: readOrder)
                }
            }
        case let .failure(error):
            if error is CancellationError { return }
            var transportDead = false
            if case KernelError.disconnected = error { transportDead = true }
            if case KernelError.timedOut = error { transportDead = true }
            if transportDead {
                socketDropped(client)
            } else {
                var settledOrders = directoryRowBodyOrders[projectKey] ?? [:]
                for sessionId in installableIds {
                    settledOrders[sessionId] = readOrder
                }
                projectDirectories[projectKey]?.rowBodyOrders = settledOrders
                projectDirectories[projectKey]?.rowFailedIds =
                    (projectDirectories[projectKey]?.rowFailedIds ?? []).union(installableSet)
                if var freshIds = sessionDirectoryFreshIds[projectKey] {
                    freshIds.subtract(installableSet)
                    projectDirectories[projectKey]?.freshIds = freshIds.isEmpty ? nil : freshIds
                }
                let text = directoryFailureText(title: "会话读取失败", error: error)
                for sessionId in installableIds {
                    sessionRowErrors[projectKey, default: [:]][sessionId] = text
                }
            }
        }
    }

    /// Load exactly the named session id first. A placeholder tap never
    /// degenerates into the next sequential page: the request carries this
    /// id itself, and a successful reply that omits it removes that row.
    public func loadSession(projectKey: String, sessionId: String) async {
        guard !Task.isCancelled,
              let client,
              grantVerified.contains(projectKey),
              directoryOrderMembership[projectKey]?.contains(sessionId) == true else { return }
        let generation = { _ = ensureProjectDirectoryUnit(projectKey); return projectReadGeneration[projectKey] ?? 0 }()
        let windowSerial = directoryWindowSerials[projectKey] ?? 0
        if let pending = directoryRowReadTasks[sessionId] {
            if pending.generation == generation,
               pending.windowSerial == windowSerial {
                _ = try? await pending.task.value
                return
            }
            if pending.ids.count == 1 {
                pending.task.cancel()
            }
            if projectDirectories[projectKey]?.rowReads[sessionId]?.token == pending.token {
                projectDirectories[projectKey]?.rowReads.removeValue(forKey: sessionId)
                signalDirectoryRowReadWaiters(sessionId: sessionId)
            }
        }
        if let pageRead = directoryPageReadTasks[projectKey],
           directoryPageInFlight[projectKey] == pageRead.token,
           pageRead.generation == generation,
           pageRead.pagePass == (directoryPagePass[projectKey] ?? 0),
           pageRead.ids.contains(sessionId) {
            _ = try? await pageRead.task.value
            return
        }
        guard let task = startSessionRowRead(projectKey: projectKey,
                                             requestedIds: [sessionId],
                                             explicit: directoryRowFailedIds[projectKey]?.contains(sessionId) == true,
                                             client: client) else { return }
        _ = try? await task.value
    }

    /// Resolve the body allowed to enter ChatView. Fresh window-carried
    /// bodies return immediately; stale cache joins its actual pending
    /// visible read or starts one targeted read. Only the verified expected
    /// id is returned — errors, authoritative omissions, leave/reentry,
    /// identity/grant loss and revoked membership all return nil instead of
    /// a stale selection.
    public func resolveSessionForNavigation(projectKey: String,
                                            sessionId: String) async -> Wire.SessionSummary? {
        guard !Task.isCancelled,
              let client,
              visibleProjects.contains(projectKey),
              grantVerified.contains(projectKey),
              directoryOrderMembership[projectKey]?.contains(sessionId) == true
        else { return nil }
        // A visible, verified claim can reach this tap before the view's
        // own .task has opened the project. Join the same entry funnel
        // rather than falling through to a targeted row read; openProject
        // itself coalesces with any read that is already in flight.
        // Capture the read generation BEFORE either await: a hide/revoke
        // or re-entry landing during the wait voids this intent, so the
        // tap can never start a read that writes into the later entry.
        let entryGeneration = { _ = ensureProjectDirectoryUnit(projectKey); return projectReadGeneration[projectKey] ?? 0 }()
        if !entryDone.contains(projectKey),
           sessionListInFlight[projectKey] == nil {
            await openProject(projectKey)
        }
        // Re-entry join: a tap landing while THIS entry's window read is
        // still in flight waits for the real window — including its
        // install — before any freshness decision. A row the window
        // satisfies is then returned without an extra targeted read, and
        // a row whose owner changed while the list was away is never
        // served from the previous entry's cache.
        if let inFlight = sessionListInFlight[projectKey] {
            await inFlight.task.value
        }
        guard !Task.isCancelled,
              self.client === client,
              (projectReadGeneration[projectKey] ?? 0) == entryGeneration,
              visibleProjects.contains(projectKey),
              grantVerified.contains(projectKey),
              directoryOrderMembership[projectKey]?.contains(sessionId) == true
        else { return nil }
        let generation = { _ = ensureProjectDirectoryUnit(projectKey); return projectReadGeneration[projectKey] ?? 0 }()
        if sessionDirectoryFreshIds[projectKey]?.contains(sessionId) == true,
           let row = sessionRowsById[sessionId],
           row.id == sessionId,
           projectOf[sessionId] == projectKey {
            let settledOrder = directoryRowBodyOrders[projectKey]?[sessionId] ?? 0
            let newerLiveRead = directoryRowReadTasks[sessionId].map {
                $0.generation == generation
                    && $0.readOrder > settledOrder
                    && directoryRowReadTasks[sessionId]?.token == $0.token
            } == true
            if !newerLiveRead {
                return row
            }
        }
        if let pending = directoryRowReadTasks[sessionId],
           pending.generation != generation,
           projectDirectories[projectKey]?.rowReads[sessionId]?.token == pending.token {
            projectDirectories[projectKey]?.rowReads.removeValue(forKey: sessionId)
            signalDirectoryRowReadWaiters(sessionId: sessionId)
        }
        // Follow the actual same-id tickets which replace the read this
        // navigation first joined or started. The loop never relaunches a
        // read: once no newer registered ticket remains, the terminal outcome
        // already installed is the only basis for the freshness decision.
        var readStartAttempted = false
        var lastAwaitedReadToken: UUID?
        while true {
            guard !Task.isCancelled,
                  self.client === client,
                  visibleProjects.contains(projectKey),
                  grantVerified.contains(projectKey),
                  (projectReadGeneration[projectKey] ?? 0) == generation,
                  directoryOrderMembership[projectKey]?.contains(sessionId) == true
            else { return nil }
            if let pending = directoryRowReadTasks[sessionId],
               pending.generation == generation,
               lastAwaitedReadToken != pending.token,
               directoryRowReadTasks[sessionId]?.token == pending.token {
                readStartAttempted = true
                lastAwaitedReadToken = pending.token
                await waitForDirectoryRowDemand(sessionId: sessionId,
                                                expectedToken: pending.token)
                continue
            }
            if !readStartAttempted {
                readStartAttempted = true
                if let pageRead = directoryPageReadTasks[projectKey],
                   directoryPageInFlight[projectKey] == pageRead.token,
                   pageRead.generation == generation,
                   pageRead.pagePass == (directoryPagePass[projectKey] ?? 0),
                   pageRead.ids.contains(sessionId) {
                    _ = try? await pageRead.task.value
                    continue
                }
                if directoryRowReadTasks[sessionId] == nil,
                   startSessionRowRead(projectKey: projectKey,
                                       requestedIds: [sessionId],
                                       client: client) != nil {
                    continue
                }
            }
            break
        }
        guard !Task.isCancelled,
              self.client === client,
              visibleProjects.contains(projectKey),
              grantVerified.contains(projectKey),
              (projectReadGeneration[projectKey] ?? 0) == generation,
              directoryOrderMembership[projectKey]?.contains(sessionId) == true
        else { return nil }
        // A newer authoritative window may have landed while the point
        // read was in flight. The selection intent is scoped to this
        // project/client/grant/generation and this exact id — not to the
        // ordering serial — so an unrelated head rename must not swallow
        // the tap. Bodies the newer window itself carried are newer facts
        // and always win over the older targeted payload; a session still
        // in the tail is proven by the point reply itself, which is used
        // for this navigation without overwriting newer cached facts and
        // without dispatching any retry.
        if sessionDirectoryFreshIds[projectKey]?.contains(sessionId) == true,
           let row = sessionRowsById[sessionId],
           row.id == sessionId,
           projectOf[sessionId] == projectKey {
            return row
        }
        return nil
    }

    /// Explicitly retry the failed pagination slice. Because a failed
    /// page never advances `sessionDirectoryLoadedCounts`, this funnels
    /// into the same next-id computation and therefore retries the same
    /// page — never the first window and never an implicit retry.
    public func retrySessionDirectoryPage(projectKey: String) async {
        guard directoryPageFailedProjects[projectKey]?.isEmpty == false else { return }
        await loadMoreSessions(projectKey: projectKey)
    }


    /// Directory failures quote the server's RPC business message
    /// verbatim; transport errors keep their localized description.
    private func directoryFailureText(title: String, error: Error) -> String {
        if case let KernelError.rpc(_, message, _) = error {
            return "\(title)：\(message)"
        }
        return "\(title)：\(error.localizedDescription)"
    }

    /// ErrorCode-driven fault handling — not every error is a disconnect
    /// or a revocation.
    private func handleRpcFault(dataCode: String?, message: String) {
        switch dataCode {
        case "DEVICE_REVOKED":
            lastError = "设备授权已撤销"
            clearServerState(host: serverHost, deviceId: device?.deviceId ?? "")
            phase = .unpaired
        case "GRANT_STALE", "NOT_AUTHORIZED":
            lastError = message
            Task { await refreshCatalog() }
        case "DRAINING":
            lastError = "Mac 后台正在退出"
            phase = .unreachable("daemon 正在退出")
        default:
            lastError = message
        }
    }

    private func refreshUnknown(from key: DraftKey) {
        let pending = drafts.load(key)?.pending ?? []
        if key.sessionId.isEmpty {
            if pending.isEmpty {
                unknownCreates.removeValue(forKey: key.projectKey)
            } else {
                unknownCreates[key.projectKey] = pending
            }
        } else {
            if pending.isEmpty {
                unknownBySession.removeValue(forKey: key.sessionId)
            } else {
                unknownBySession[key.sessionId] = pending
            }
        }
        // The project aggregate follows the mutation: recount this one
        // project's keys — small bounded scan, never stale.
        let projectKeys = drafts.keys(
            serverHost: serverHost, deviceId: device?.deviceId ?? "")
            .filter { $0.projectKey == key.projectKey }
        let hasPending = projectKeys.contains {
            drafts.load($0)?.pending.isEmpty == false
        }
        if hasPending {
            unknownProjects.insert(key.projectKey)
        } else {
            unknownProjects.remove(key.projectKey)
        }
    }

    /// Repopulate the unknown-result maps from persisted records (launch,
    /// refresh): pending ops are durable facts, never memory-only. The
    /// enumeration is the DraftStore prefix scan — independent of which
    /// projects' session lists are loaded — so an UNLOADED project's
    /// unanswered commands still surface their badges (§3).
    private func refreshAllUnknown() {
        let granted = Set(grantedProjects.map(\.key))
        var bySession: [String: [PendingOp]] = [:]
        var creates: [String: [PendingOp]] = [:]
        var projects: Set<String> = []
        for key in drafts.keys(serverHost: serverHost,
                               deviceId: device?.deviceId ?? "") {
            guard granted.contains(key.projectKey),
                  let draft = drafts.load(key), !draft.pending.isEmpty
            else { continue }
            projects.insert(key.projectKey)
            if key.sessionId.isEmpty {
                creates[key.projectKey] = draft.pending
            } else {
                bySession[key.sessionId] = draft.pending
            }
        }
        unknownBySession = bySession
        unknownCreates = creates
        unknownProjects = projects
    }

    /// Projects carrying at least one unanswered op (create or session
    /// command) — the project-list badge that keeps an unloaded
    /// project's pending records visible (§3 未决徽标).
    @Published public var unknownProjects: Set<String> = []

    // MARK: session lifecycle

    /// Projects whose list screen owes a `project/config` read. The
    /// demand is registered by the entry action and dies with the
    /// entry invalidation (hide/revoke/identity); the read itself
    /// dispatches only once the project's grant is verified on this
    /// connection (§8.3: 按当前画面需求和已验证项目发一次).
    private var configDemand: Set<String> = []
    /// In-flight `project/config` reads per project — one non-reusable
    /// nonce, no redundant copies: the slot lives exactly as long as
    /// the read it belongs to (hide/revoke/connection-switch clear it),
    /// so the write-validity comparison against the captured local
    /// generation is the only check a reply ever needs.
    private var configReadsInFlight: [String: UUID] = [:]
    /// The visibility generation whose config demand has already been
    /// dispatched once (success or failure): re-entry re-validates
    /// exactly once because hide/revoke/reconnect bumped the read
    /// generation, never more within one entry.
    private var configRevalidated: [String: Int] = [:]

    /// Models the project's config for the new-session picker; failures
    /// surface (silently empty pickers hide real problems). The read
    /// belongs to the list screen's lifecycle: a screen that already
    /// left never receives the read nor its write (离开不再投入), and
    /// the reply writes only while the exact nonce + generation + grant
    /// it was minted under still hold.
    public func loadProjectConfig(_ projectKey: String) async {
        // Same lifecycle discipline as the entry read: a caller whose
        // task was cancelled (the screen left) never invests the read.
        guard !Task.isCancelled else { return }
        // The demand registers BEFORE the verification gate: entering
        // the screen while grants verify keeps the demand, and the
        // catalog pass dispatches the read the moment verification
        // completes (§8.3: 重验权期间登记的读取不丢). The read itself
        // is fire-and-forget: the entry action never blocks on a
        // parked/slow config RPC, and the picker populates when the
        // verified reply installs.
        configDemand.insert(projectKey)
        // Detached: the read's life belongs to the registered demand
        // and the generation machinery — never to the caller's task.
        // A cancelled screen .task must not silently swallow the
        // dispatch whose demand survives it (the cancellation check
        // above already covers the 离开不再投入 half).
        Task.detached { [self] in await self.pumpProjectConfig(projectKey) }
    }

    /// Dispatch the owed config read once, against the CURRENT demand
    /// and verification state: unverified projects never even send the
    /// request (its reply could only be dropped), a read in flight on
    /// this connection satisfies the demand, and a project whose
    /// config is already installed has nothing left to do. Exactly one
    /// read per entry demand — re-entry after hide re-registers and
    /// re-reads because the hide invalidated the old read's slot.
    private func pumpProjectConfig(_ projectKey: String) async {
        // Re-validation per entry: the cached config may paint
        // instantly on re-entry, but the entry demand owes exactly one
        // fresh read even when a cache exists — a server-side change
        // while the screen was away must reach the picker (§8.3:
        // 已有 config 可先显示但严格重验一次). Within one entry the
        // demand coalesces into the in-flight or completed read.
        let readGeneration = { _ = ensureProjectDirectoryUnit(projectKey); return projectReadGeneration[projectKey] ?? 0 }()
        guard configDemand.contains(projectKey),
              configRevalidated[projectKey] != readGeneration,
              grantVerified.contains(projectKey),
              configReadsInFlight[projectKey] == nil,
              let client else { return }
        let generation = readGeneration
        let nonce = UUID()
        configReadsInFlight[projectKey] = nonce
        configRevalidated[projectKey] = readGeneration
        defer {
            // The slot clears only for the exact nonce — a superseded
            // read can never erase its replacement's slot, and a stale
            // reply can never satisfy a NEWER demand.
            if configReadsInFlight[projectKey] == nonce {
                configReadsInFlight.removeValue(forKey: projectKey)
            }
        }
        do {
            let config = try await client.request(
                method: "project/config",
                params: Wire.ProjectConfigParams(projectKey: projectKey),
                as: Wire.RemoteProjectConfig.self)
            guard self.client === client,
                  (projectReadGeneration[projectKey] ?? 0) == generation,
                  grantVerified.contains(projectKey) else { return }
            projectModels[projectKey] = config
        } catch KernelError.disconnected {
            guard self.client === client else { return }
            socketDropped(client)
        } catch {
            guard self.client === client,
                  (projectReadGeneration[projectKey] ?? 0) == generation else { return }
            lastError = "读取项目配置失败：\(error.localizedDescription)"
        }
    }

    /// Recovery entries belonging to one project, stable enough for the
    /// sheet to render every accepted create independently of every other.
    public func createRecoveries(for projectKey: String) -> [CreateRecovery] {
        createRecoveries.values
            .filter { $0.projectKey == projectKey }
            .sorted { $0.opId < $1.opId }
    }

    /// Forget one recovery surface. This never retries or deletes the
    /// server session; it only releases this phone's create handoff and the
    /// operation-scoped recovery state.
    public func dismissCreateRecovery(_ recovery: CreateRecovery) {
        guard createRecoveries[recovery.opId] == recovery else { return }
        createRecoveries.removeValue(forKey: recovery.opId)
        createRecoveryContexts.removeValue(forKey: recovery.opId)
        if !recovery.gone {
            abandonCreatedSession(recovery.sessionId)
        }
    }

    /// Explicit recovery retry for an accepted create. The ONLY request this
    /// may issue is the restricted row read of the already accepted session
    /// id; under no circumstance is the create op re-created here.
    @discardableResult
    public func retryCreatedSessionRead(_ recovery: CreateRecovery) async -> CreateConfirmation? {
        guard !recovery.gone,
              createRecoveries[recovery.opId] == recovery,
              let mintGeneration = createRecoveryContexts[recovery.opId],
              !createRecoveryReads.contains(recovery.opId),
              let client,
              grantVerified.contains(recovery.projectKey),
              (projectWriteGeneration[recovery.projectKey] ?? 0) == mintGeneration
        else { return nil }
        let outcome = await readCreatedSessionOutcome(
            opId: recovery.opId,
            projectKey: recovery.projectKey,
            sessionId: recovery.sessionId,
            client: client,
            mintGeneration: mintGeneration)
        // The recovery token, live client, grant and mint scope are all
        // rechecked after the await. Ignoring or replacing the recovery while
        // its read was suspended must not reincarnate or navigate that item.
        guard createRecoveries[recovery.opId] == recovery,
              self.client === client,
              grantVerified.contains(recovery.projectKey),
              (projectWriteGeneration[recovery.projectKey] ?? 0) == mintGeneration
        else { return nil }
        switch outcome {
        case let .row(row):
            createRecoveries.removeValue(forKey: recovery.opId)
            createRecoveryContexts.removeValue(forKey: recovery.opId)
            return CreateConfirmation(sessionId: recovery.sessionId, summary: row)
        case .gone:
            createRecoveries[recovery.opId] = CreateRecovery(
                opId: recovery.opId, projectKey: recovery.projectKey,
                prompt: recovery.prompt, sessionId: recovery.sessionId,
                serverError: recovery.serverError, readError: nil,
                rowAvailable: false, gone: true)
            abandonCreatedSession(recovery.sessionId)
            return nil
        case let .failure(text):
            createRecoveries[recovery.opId] = CreateRecovery(
                opId: recovery.opId, projectKey: recovery.projectKey,
                prompt: recovery.prompt, sessionId: recovery.sessionId,
                serverError: recovery.serverError, readError: text,
                rowAvailable: false, gone: false)
            return nil
        case .invalid:
            return nil
        }
    }

    /// Stamp the accepted create before any summary read awaits. The serial
    /// lets an older already-dispatched empty/0-row window preserve this newer
    /// id even when that window carries no body for it.
    private func stampCreatedSession(projectKey: String, sessionId: String) {
        directoryCreateClock += 1
        var serials = directoryCreateSerials[projectKey] ?? [:]
        serials[sessionId] = directoryCreateClock
        projectDirectories[projectKey]?.createSerials = serials
        projectOf[sessionId] = projectKey
        guard var order = sessionOrder[projectKey],
              !order.contains(sessionId) else { return }
        order.insert(sessionId, at: 0)
        if var membership = directoryOrderMembership[projectKey] {
            membership.insert(sessionId)
            projectDirectories[projectKey]?.orderMembership = membership
        } else {
            projectDirectories[projectKey]?.orderMembership = Set(order)
        }
        projectDirectories[projectKey]?.order = order
        sessionOrderWriteSignal.send()
        if let boundary = sessionDirectoryBoundaries[projectKey] {
            projectDirectories[projectKey]?.boundary = SessionDirectoryBoundary(
                rowId: boundary.rowId,
                precedingRowId: boundary.ordinal == 0 ? sessionId : boundary.precedingRowId,
                ordinal: boundary.ordinal + 1)
        }
        advanceDirectoryLayoutStamp(projectKey: projectKey)
        projectDirectories[projectKey]?.loadedCount =
            min(sessionDirectoryLoadedCounts[projectKey] ?? 0, order.count)
        projectDirectories[projectKey]?.complete =
            (sessionDirectoryLoadedCounts[projectKey] ?? 0) >= order.count
    }

    /// Read exactly one accepted created session with the production
    /// restricted `session/list(projectKey,sessionIds:[C])` shape. A present
    /// row installs through the ordinary row/cache/error machinery when its
    /// ordering membership exists; an empty answer is authoritative absence
    /// of that exact target, never a signal to retry creation.
    private func createRecoveryExcludedSessionIds(projectKey: String) -> Set<String> {
        return Set(createRecoveries.values.compactMap { recovery -> String? in
            guard recovery.projectKey == projectKey,
                  !recovery.rowAvailable else {
                return nil
            }
            if createRecoveryReads.contains(recovery.opId) {
                return recovery.sessionId
            }
            guard recovery.readError != nil else { return nil }
            if subs[recovery.sessionId]?.owners["view"] == true
                || sessionRowsById[recovery.sessionId] != nil {
                return nil
            }
            return recovery.sessionId
        })
    }

    /// Explicit serial facts at or behind an accepted window's dispatch
    /// watermark are superseded by that window. Newer facts remain fenced
    /// for windows that were already in flight when they were stamped.
    private func pruneDirectoryMembershipFences(projectKey: String,
                                                through createWatermark: Int) {
        if let additionSerials = directoryCreateSerials[projectKey] {
            let survivingSerials = additionSerials.filter { $0.value > createWatermark }
            projectDirectories[projectKey]?.createSerials =
                survivingSerials.isEmpty ? nil : survivingSerials
        }
        if let omissionSerials = directoryCatalogOmittedSerials[projectKey] {
            let survivingSerials = omissionSerials.filter { $0.value > createWatermark }
            projectDirectories[projectKey]?.catalogOmittedSerials =
                survivingSerials.isEmpty ? nil : survivingSerials
        }
    }

    private func readCreatedSessionSummary(
        projectKey: String,
        sessionId: String,
        client: any ServerConnection,
        mintGeneration: Int
    ) async -> CreatedSessionReadOutcome {
        let dispatchOmissionSerial = directoryCatalogOmittedSerials[projectKey]?[sessionId]
        directoryWindowReadClock += 1
        let dispatchReadOrder = directoryWindowReadClock
        do {
            let rows = try await client.request(
                method: "session/list",
                params: Wire.SessionListParams(projectKey: projectKey,
                                               sessionIds: [sessionId]),
                as: [Wire.SessionSummary].self)
            guard self.client === client,
                  (projectWriteGeneration[projectKey] ?? 0) == mintGeneration,
                  grantVerified.contains(projectKey) else { return .invalid }
            // A catalog omission accepted after this read was dispatched is
            // newer authority than the in-flight reply. Neither an old row nor
            // an old error may resurrect or navigate the omitted id.
            if let omissionSerial = directoryCatalogOmittedSerials[projectKey]?[sessionId],
               dispatchOmissionSerial != Optional(omissionSerial) {
                return .gone
            }
            let currentMembership = directoryOrderMembership[projectKey]
                ?? sessionOrder[projectKey].map { Set($0) }
            if let latestWindowOrder = directoryWindowAcceptedOrder[projectKey],
               latestWindowOrder > dispatchReadOrder,
               let membership = currentMembership,
               !membership.contains(sessionId) {
                return .gone
            }
            // Only a real body whose read/window was dispatched after this
            // point read outranks its reply. A newer zero-row window advances
            // membership order but carries no body and therefore does not
            // invalidate this targeted proof by itself.
            let newerSettledOrder = directoryRowBodyOrders[projectKey]?[sessionId] ?? 0
            let newerSettledFailure = directoryRowFailedIds[projectKey]?.contains(sessionId) == true
                && sessionRowErrors[projectKey]?[sessionId] != nil
            if newerSettledOrder > dispatchReadOrder,
               !newerSettledFailure,
               let accepted = sessionRowsById[sessionId],
               accepted.id == sessionId {
                var rowErrors = sessionRowErrors[projectKey] ?? [:]
                rowErrors.removeValue(forKey: sessionId)
                if rowErrors.isEmpty {
                    sessionRowErrors.removeValue(forKey: projectKey)
                } else {
                    sessionRowErrors[projectKey] = rowErrors
                }
                return .row(accepted)
            }
            if newerSettledOrder > dispatchReadOrder,
               newerSettledFailure,
               let text = sessionRowErrors[projectKey]?[sessionId] {
                return .failure(text)
            }
            // A valid targeted reply is an exact subset of the requested id:
            // either the one matching row or an authoritative omission. An
            // alien row or duplicate payload is malformed, never proof that
            // the accepted target is gone.
            guard rows.count <= 1,
                  rows.allSatisfy({ $0.id == sessionId }) else {
                let text = "已创建会话读取失败：服务端返回了无效响应"
                sessionRowErrors[projectKey, default: [:]][sessionId] = text
                return .failure(text)
            }
            if let row = rows.first {
                // This is actual server truth. It may enter the id cache even
                // before an ordering window exposes the id, but it is never a
                // synthetic placeholder and freshness still comes only from
                // the row-read machinery once ordering membership exists.
                sessionRowsById[sessionId] = row
                projectOf[sessionId] = projectKey
                var bodyOrders = directoryRowBodyOrders[projectKey] ?? [:]
                bodyOrders[sessionId] = dispatchReadOrder
                projectDirectories[projectKey]?.rowBodyOrders = bodyOrders
                if var omissions = directoryCatalogOmittedSerials[projectKey] {
                    omissions.removeValue(forKey: sessionId)
                    projectDirectories[projectKey]?.catalogOmittedSerials =
                        omissions.isEmpty ? nil : omissions
                }
                var rowErrors = sessionRowErrors[projectKey] ?? [:]
                rowErrors.removeValue(forKey: sessionId)
                if rowErrors.isEmpty {
                    sessionRowErrors.removeValue(forKey: projectKey)
                } else {
                    sessionRowErrors[projectKey] = rowErrors
                }
                if directoryOrderMembership[projectKey]?.contains(sessionId) == true {
                    applySessionDirectoryPage(projectKey: projectKey,
                                              requestedIds: [sessionId],
                                              rows: [row],
                                              bodyOrder: dispatchReadOrder)
                }
                return .row(row)
            }
            // Empty targeted output proves the accepted directory entry is
            // gone. Record that absence whether or not a membership window
            // exists yet, so a pending window dispatched before this proof
            // cannot resurrect the id — including the cold nil-table case.
            directoryCreateClock += 1
            var omissions = directoryCatalogOmittedSerials[projectKey] ?? [:]
            omissions[sessionId] = directoryCreateClock
            projectDirectories[projectKey]?.catalogOmittedSerials = omissions
            if var bodyOrders = directoryRowBodyOrders[projectKey] {
                bodyOrders.removeValue(forKey: sessionId)
                projectDirectories[projectKey]?.rowBodyOrders =
                    bodyOrders.isEmpty ? nil : bodyOrders
            }
            if directoryOrderMembership[projectKey] != nil {
                applySessionDirectoryPage(projectKey: projectKey,
                                          requestedIds: [sessionId],
                                          rows: [])
            }

            if projectOf[sessionId] == projectKey {
                projectOf.removeValue(forKey: sessionId)
            }
            sessionRowsById.removeValue(forKey: sessionId)
            projectDirectories[projectKey]?.createSerials?[sessionId] = nil
            if directoryCreateSerials[projectKey]?.isEmpty == true {
                projectDirectories[projectKey]?.createSerials = nil
            }
            return .gone
        } catch {
            guard self.client === client,
                  (projectWriteGeneration[projectKey] ?? 0) == mintGeneration,
                  grantVerified.contains(projectKey) else { return .invalid }
            if let omissionSerial = directoryCatalogOmittedSerials[projectKey]?[sessionId],
               dispatchOmissionSerial != Optional(omissionSerial) {
                return .gone
            }
            let currentMembership = directoryOrderMembership[projectKey]
                ?? sessionOrder[projectKey].map { Set($0) }
            if let latestWindowOrder = directoryWindowAcceptedOrder[projectKey],
               latestWindowOrder > dispatchReadOrder,
               let membership = currentMembership,
               !membership.contains(sessionId) {
                return .gone
            }
            if error is CancellationError { return .invalid }
            let newerSettledOrder = directoryRowBodyOrders[projectKey]?[sessionId] ?? 0
            let newerSettledFailure = directoryRowFailedIds[projectKey]?.contains(sessionId) == true
                && sessionRowErrors[projectKey]?[sessionId] != nil
            if newerSettledOrder > dispatchReadOrder,
               !newerSettledFailure,
               let accepted = sessionRowsById[sessionId],
               accepted.id == sessionId {
                var rowErrors = sessionRowErrors[projectKey] ?? [:]
                rowErrors.removeValue(forKey: sessionId)
                if rowErrors.isEmpty {
                    sessionRowErrors.removeValue(forKey: projectKey)
                } else {
                    sessionRowErrors[projectKey] = rowErrors
                }
                return .row(accepted)
            }
            if newerSettledOrder > dispatchReadOrder,
               newerSettledFailure,
               let text = sessionRowErrors[projectKey]?[sessionId] {
                return .failure(text)
            }
            let text = directoryFailureText(title: "已创建会话读取失败", error: error)
            // Only an actual disconnect tears down the transport. A targeted
            // read timeout is the row read's failure surface; it is not proof
            // that the otherwise live socket is dead.
            if case KernelError.disconnected = error {
                socketDropped(client)
            } else {
                sessionRowErrors[projectKey, default: [:]][sessionId] = text
            }
            return .failure(text)
        }
    }

    /// Serialize the targeted read for one exact create op. Separate ops keep
    /// independent slots, while retry and the initial handoff read can never
    /// duplicate or consume one another's in-flight read.
    private func readCreatedSessionOutcome(
        opId: String,
        projectKey: String,
        sessionId: String,
        client: any ServerConnection,
        mintGeneration: Int
    ) async -> CreatedSessionReadOutcome {
        createRecoveryReads.insert(opId)
        defer { createRecoveryReads.remove(opId) }
        return await readCreatedSessionSummary(
            projectKey: projectKey,
            sessionId: sessionId,
            client: client,
            mintGeneration: mintGeneration)
    }

    private func createDraftKey(_ projectKey: String) -> DraftKey {
        DraftKey(serverHost: serverHost, deviceId: device?.deviceId ?? "",
                 projectKey: projectKey, sessionId: "")
    }

    /// New session: `session/create{projectKey, prompt, model?}` — the
    /// prompt creates AND starts the first turn (deferred creation, §5.2).
    /// A pending record lands BEFORE the request (with the prompt) so a
    /// kill mid-flight is recoverable; the create hold keeps events of
    /// the not-yet-known sessionId from being dropped.
    /// Returns the new sessionId so the UI can navigate to it.
    @discardableResult
    public func createSession(projectKey: String, prompt: String,
                              model: Wire.DraftModelSelection? = nil,
                              reusing existing: PendingOp? = nil) async -> CreateConfirmation? {
        guard let client else { return nil }
        let key = createDraftKey(projectKey)
        let payload = try? JSONValue(
            encoding: Wire.SessionCreateParams(
                projectKey: projectKey, prompt: prompt, model: model))
        // Backstop against rapid double submission of the SAME create
        // (the UI also disables the button): an identical pending record
        // that is in flight or unknown must not be re-issued as a new
        // op — the user confirms the resend explicitly. Different
        // prompts always go through as new sessions.
        // An accepted create owns this exact prompt until that recovery is
        // explicitly dismissed — including a proven-gone one: an empty
        // targeted answer is absence evidence, never permission to mint a
        // second session for unchanged text.
        if existing == nil,
           createRecoveries.values.contains(where: {
               $0.projectKey == projectKey && $0.prompt == prompt
           }) {
            return nil
        }
        if existing == nil,
           let current = drafts.load(key),
           current.pending.contains(where: {
               $0.kind == .sessionCreate && $0.text == prompt
           }) {
            return nil
        }
        let op = existing ?? drafts.markPending(
            key, PendingOp(kind: .sessionCreate, text: prompt, payload: payload))
        inFlight.insert(op.id)
        defer { inFlight.remove(op.id) }
        refreshUnknown(from: key)
        creating += 1
        // The create was minted under the project's CURRENT generation:
        // a revocation landing between dispatch and reply — even a
        // same-connection revoke/re-grant cycle — voids the reply's
        // right to install state into the re-granted scope (§8.3 撤权:
        // 同连接撤权再授权不接受旧 create). The mint generation is
        // captured BEFORE the await, inside the same synchronous run.
        let mintGeneration = { _ = ensureProjectDirectoryUnit(projectKey); return projectWriteGeneration[projectKey] ?? 0 }()
        do {
            let result = try await client.request(
                method: "session/create",
                params: Wire.SessionCreateParams(
                    projectKey: projectKey, prompt: prompt, model: model),
                as: Wire.SessionCreateResult.self)
            // Every counter/state mutation belongs to THIS connection:
            // an old request resolving after a switch must neither
            // decrement the new connection's creating (it never
            // incremented it) nor touch the new pairing's UI.
            guard self.client === client else { return nil }
            creating -= 1
            drafts.clearPending(key, opId: op.id)
            // The create IS confirmed server-side the moment this reply
            // exists — but state installation is scoped to the exact
            // grant generation the request was minted under: a
            // revocation boundary in between drops the install whole
            // (the session itself re-enters through the new grant's
            // own catalog truth).
            guard (projectWriteGeneration[projectKey] ?? 0) == mintGeneration,
                  grantVerified.contains(projectKey) else {
                refreshUnknown(from: key)
                return nil
            }
            // Clear the compose text only when it still IS the sent
            // prompt — a newer draft typed while creating survives.
            if drafts.load(key)?.text == prompt {
                drafts.updateText(key, text: "")
            }
            refreshUnknown(from: key)
            // The subscription/snapshot handoff is settled from the create
            // reply itself, independently of the row read that follows.
            let preExistingOwners = subs[result.sessionId]?.owners.isEmpty == false
            let handoffAlive = visibleProjects.contains(result.projectKey)
                || preExistingOwners
            if handoffAlive, engines[result.sessionId] == nil {
                installSnapshot(result.snapshot)
                projectOf[result.sessionId] = result.projectKey
            }
            release(result.sessionId)
            // Stamp and order the accepted id BEFORE awaiting its targeted
            // summary. A concurrently completing older empty/0-row window is
            // therefore fenced by the watermark and preserves this newer id
            // even without carrying its body.
            stampCreatedSession(projectKey: result.projectKey,
                                sessionId: result.sessionId)
            var created = subs[result.sessionId] ?? SubState()
            if handoffAlive {
                created.owners["create"] = true
                created.actual = .attached
                subs[result.sessionId] = created
            } else {
                projectOf.removeValue(forKey: result.sessionId)
                subs.removeValue(forKey: result.sessionId)
                let releaseId = result.sessionId
                Task {
                    _ = try? await client.request(
                        method: "session/detach",
                        params: Wire.SessionIdParams(sessionId: releaseId),
                        as: Wire.SessionIdResult.self)
                }
            }
            // The navigation summary must be server truth for exactly this
            // id. No prompt-derived placeholder and no older cached title is
            // promoted merely because the create succeeded.
            createRecoveryContexts[op.id] = mintGeneration
            let acceptedRecovery = CreateRecovery(
                opId: op.id, projectKey: result.projectKey, prompt: prompt,
                sessionId: result.sessionId)
            createRecoveries[op.id] = acceptedRecovery
            let outcome = await readCreatedSessionOutcome(
                opId: op.id,
                projectKey: result.projectKey,
                sessionId: result.sessionId,
                client: client,
                mintGeneration: mintGeneration)
            // Ignoring this exact recovery while the first read was suspended
            // settles the server facts but must not resurrect the item or
            // navigate its surface.
            guard createRecoveries[op.id] == acceptedRecovery else { return nil }
            switch outcome {
            case let .row(row):
                createRecoveries.removeValue(forKey: op.id)
                createRecoveryContexts.removeValue(forKey: op.id)
                return CreateConfirmation(sessionId: result.sessionId,
                                          summary: row)
            case .gone:
                createRecoveries[op.id] = CreateRecovery(
                    opId: op.id, projectKey: result.projectKey, prompt: prompt,
                    sessionId: result.sessionId, gone: true)
                abandonCreatedSession(result.sessionId)
                return nil
            case let .failure(text):
                createRecoveries[op.id] = CreateRecovery(
                    opId: op.id, projectKey: result.projectKey, prompt: prompt,
                    sessionId: result.sessionId, readError: text)
                return nil
            case .invalid:
                return nil
            }
        } catch let KernelError.rpc(_, message, data) {
            guard self.client === client else { return nil }
            creating -= 1
            // §8.3 failure taxonomy: `data.sessionId` means the session
            // DIRECTORY EXISTS even though the reply is an error —
            // clearing the pending record is honest (it is NOT unknown),
            // the id is surfaced so the user can explicitly retrieve
            // the session (session/open or the list after refresh).
            drafts.clearPending(key, opId: op.id)
            refreshUnknown(from: key)
            // The write side of a partial-success answer obeys the
            // same authorization boundary as a success reply: the
            // record itself is honestly settled (it is NOT unknown),
            // but routing facts and banners of a reply that crossed a
            // revocation boundary must never write into the re-granted
            // scope (§8.3: 部分成功的错误分支也查原授权与连接).
            let writeStillValid =
                (projectWriteGeneration[projectKey] ?? 0) == mintGeneration
                    && grantVerified.contains(projectKey)
            if let sessionId = data?.sessionId, writeStillValid {
                projectOf[sessionId] = projectKey
                let serverMessage: String
                if data?.turnAdmitted == true {
                    serverMessage = "会话已创建且首条已在运行，但附加订阅失败（\(message)）"
                } else if data?.turnAdmitted == false {
                    serverMessage = "会话已创建、首条未启动（\(message)）"
                } else {
                    // The server didn't say — never infer admission.
                    serverMessage = "会话目录已创建，但附加订阅/启动结果未明（\(message)）"
                }
                lastError = serverMessage + "——请核对后再打开"
                // A partial success is still an accepted directory create.
                // Stamp its exact id before the row read and keep the original
                // prompt plus server error in an operation-scoped recovery
                // surface. Recovery may only reread [sessionId], never create.
                stampCreatedSession(projectKey: projectKey, sessionId: sessionId)
                createRecoveryContexts[op.id] = mintGeneration
                let acceptedRecovery = CreateRecovery(
                    opId: op.id, projectKey: projectKey, prompt: prompt,
                    sessionId: sessionId, serverError: serverMessage)
                createRecoveries[op.id] = acceptedRecovery
                let outcome = await readCreatedSessionOutcome(
                    opId: op.id,
                    projectKey: projectKey,
                    sessionId: sessionId,
                    client: client,
                    mintGeneration: mintGeneration)
                guard createRecoveries[op.id] == acceptedRecovery else { return nil }
                switch outcome {
                case .row:
                    createRecoveries[op.id] = CreateRecovery(
                        opId: op.id, projectKey: projectKey, prompt: prompt,
                        sessionId: sessionId, serverError: serverMessage,
                        rowAvailable: true)
                case .gone:
                    createRecoveries[op.id] = CreateRecovery(
                        opId: op.id, projectKey: projectKey, prompt: prompt,
                        sessionId: sessionId, serverError: serverMessage,
                        gone: true)
                case let .failure(text):
                    createRecoveries[op.id] = CreateRecovery(
                        opId: op.id, projectKey: projectKey, prompt: prompt,
                        sessionId: sessionId, serverError: serverMessage,
                        readError: text)
                case .invalid:
                    break
                }
            } else if writeStillValid {
                handleRpcFault(dataCode: data?.code.rawValue, message: message)
            }
            return nil
        } catch {
            guard self.client === client else { return nil }
            creating -= 1
            // disconnected AND every non-rpc failure (bad/missing reply,
            // decode failure of a success body): the server outcome is
            // UNKNOWN — the record persists as 创建结果未知 and the
            // confirm-resend path stays the only retry (§8.3).
            return nil
        }
    }

    /// Re-issue the SAME stored op — only ever on explicit user
    /// confirm (the banner spells out the duplicate risk, §8.3). The
    /// stored record itself tracks the resend: no second record, and
    /// the op clears only when the resend's reply arrives.
    /// Re-issue the SAME stored op on explicit user confirm. For a
    /// session create the return value is THIS attempt's confirmation
    /// (nil for other kinds or a failed/unconfirmed attempt) — the
    /// caller navigates exactly what it resent, never a global
    /// most-recent record (§8.3a: B 失败不能跳转 A).
    @discardableResult
    public func resend(op: PendingOp, sessionId: String? = nil,
                       projectKey: String? = nil) async -> CreateConfirmation? {
        // A request still in flight is not "unknown" — resending it
        // would be a straight duplicate with no user benefit.
        guard !inFlight.contains(op.id) else { return nil }
        switch op.kind {
        case .turnStart:
            guard let sessionId, let text = op.text else { return nil }
            await send(sessionId: sessionId, text: text,
                       keepDraft: true, reusing: op)
        case .turnStop:
            guard let sessionId, let target = op.targetId else { return nil }
            await stop(sessionId: sessionId, turnId: target, reusing: op)
        case .workerAnswer:
            guard let sessionId, let target = op.targetId,
                  let payload = op.payload,
                  let answer = try? payload.decode(Wire.WorkerAnswer.self)
            else { return nil }
            let parts = target.split(separator: "|")
            guard parts.count == 3 else { return nil }
            let key = Wire.QuestionKey(
                taskId: String(parts[0]), generation: String(parts[1]),
                requestId: String(parts[2]))
            await answerWorker(sessionId: sessionId, key: key,
                               answer: answer, reusing: op)
        case .sessionCreate:
            guard let projectKey, let prompt = op.text else { return nil }
            // The stored params carry the model pick — resending with a
            // default model would silently create a different session.
            let params = try? op.payload?.decode(Wire.SessionCreateParams.self)
            return await createSession(projectKey: projectKey, prompt: prompt,
                                       model: params?.model, reusing: op)
        }
        return nil
    }

    /// Dismiss a pending op without re-sending (user decided). An op
    /// whose request is still IN FLIGHT cannot be discarded: losing
    /// its identity would invite an immediate identical re-submission
    /// while the server may still answer the original.
    public func discardPending(op: PendingOp, sessionId: String? = nil,
                               projectKey: String? = nil) {
        guard !inFlight.contains(op.id) else { return }
        let key = DraftKey(
            serverHost: serverHost, deviceId: device?.deviceId ?? "",
            projectKey: projectKey ?? projectOf[sessionId ?? ""] ?? "",
            sessionId: sessionId ?? "")
        drafts.clearPending(key, opId: op.id)
        refreshUnknown(from: key)
    }

    /// Open a session the daemon isn't hosting, then attach.
    /// User-action open (entering the chat, or the manual 打开 button):
    /// at most one open per action, its unknown outcome is NEVER
    /// replayed automatically (T3). A successful open lets the driver
    /// attach through the normal single-flight machine.
    public func openSession(projectKey: String, sessionId: String) async {
        guard let client else { return }
        do {
            _ = try await client.request(
                method: "session/open",
                params: Wire.SessionOpenParams(
                    projectKey: projectKey, sessionId: sessionId),
                as: Wire.SessionIdResult.self)
            guard self.client === client else { return }
            sessionErrors.removeValue(forKey: sessionId)
            if var sub = subs[sessionId] {
                sub.terminal = nil
                sub.terminalKind = nil
                sub.failures = 0
                subs[sessionId] = sub
            }
            evaluateSub(sessionId: sessionId)
        } catch let KernelError.rpc(_, message, data) {
            guard self.client === client else { return }
            // A determinate business failure scoped to THIS session —
            // never a global cross-session banner.
            if data?.code.rawValue == "SESSION_OWNED" {
                sessionErrors[sessionId] = SessionError(kind: .ownedByOtherProcess, text: "该会话正被其他进程持有")
            } else {
                // stable codes surface with a localized explanation plus the
                // kernel's original message; unknown/free text passes raw.
                sessionErrors[sessionId] = SessionError(
                    kind: .other,
                    text: describeRpcError(code: data?.code.rawValue, message: message))
            }
        } catch KernelError.disconnected, KernelError.timedOut {
            // The open outcome is UNKNOWN: it is never replayed — the
            // user decides; connection loss recovery handles the socket.
            guard self.client === client else { return }
            sessionErrors[sessionId] = SessionError(kind: .openUnknown, text: "打开结果未知")
        } catch {
            guard self.client === client else { return }
            sessionErrors[sessionId] = SessionError(
                kind: .openFailed, text: "打开失败：\(error.localizedDescription)")
        }
    }

    /// Whether this daemon already hosts the session (attach directly);
    /// `none` means on-disk-unhosted (needs open), held-by-other means a
    /// different host owns it (open answers SESSION_OWNED).
    public func isHosted(_ session: Wire.SessionSummary) -> Bool {
        session.owner == .thisServer
    }

    /// Chat view entry point (user action): register the persistent
    /// view owner — the driver attaches. `SESSION_NOT_HOSTED` is opened
    /// Identity of one concrete chat-surface appearance. Ownership is
    /// identity-based: a quick A→A re-entry is a different owner even
    /// though the session id is unchanged.
    public final class ChatViewLease: Hashable {
        public static func == (lhs: ChatViewLease, rhs: ChatViewLease) -> Bool { lhs === rhs }
        public func hash(into hasher: inout Hasher) { hasher.combine(ObjectIdentifier(self)) }
        fileprivate var released = false
    }

    private var chatViewLeases: [String: ChatViewLease] = [:]

    /// Synchronously claim this appearance before its asynchronous view
    /// work starts. The same lease must be passed to view and leave.
    @discardableResult
    public func beginChatViewLease(sessionId: String) -> ChatViewLease {
        let lease = ChatViewLease()
        chatViewLeases[sessionId] = lease
        return lease
    }

    public func isCurrentChatViewLease(sessionId: String, lease: ChatViewLease) -> Bool {
        chatViewLeases[sessionId] === lease && !lease.released
    }

    public func sessionDisplayTitle(sessionId: String, fallback: String,
                                    abbreviated: Bool = false) -> String {
        let title = sessionRowsById[sessionId]?.title ?? fallback
        guard title.isEmpty else { return title }
        return abbreviated ? String(sessionId.prefix(8)) : sessionId
    }

    /// User retry of one failed hidden-session summary read. The retry is
    /// scoped to this session, its project, grant and live connection;
    /// it does not open a window or restart automatic notification reads.
    public func retryHiddenSessionSummary(sessionId: String) async {
        guard hiddenSessionRetryTokens[sessionId] == nil,
              hiddenSessionFailedIds.contains(sessionId),
              let projectKey = hiddenSessionErrorProjects[sessionId] ?? projectOf[sessionId],
              let client,
              grantVerified.contains(projectKey) else { return }
        let retryToken = UUID()
        hiddenSessionRetryTokens[sessionId] = retryToken
        defer {
            if hiddenSessionRetryTokens[sessionId] == retryToken {
                hiddenSessionRetryTokens.removeValue(forKey: sessionId)
            }
        }
        // Keep the failed-id latch in place while this explicit read is in
        // flight. Notice-driven hidden target reads therefore remain gated
        // and cannot duplicate or erase this retry surface; the exact direct
        // read below is not gated by hiddenSessionFailedIds and success
        // clears the latch through the existing completion path.
        await readHiddenCatalogSessions(projectKey: projectKey,
                                        sessionIds: [sessionId],
                                        client: client)
    }

    /// at most once per user action; automatic paths (afterConnect,
    /// resync, lagged) never open (T3). A re-view after a plain leave
    /// ALWAYS re-reads the newest history: rows persisted while the
    /// user was away must appear (run4-reproduced staleness).
    public func view(session: Wire.SessionSummary, projectKey: String) async {
        await view(session: session, projectKey: projectKey, lease: nil)
    }

    /// Owner-scoped production UI entry. A stale asynchronous continuation
    /// re-verifies its lease after every suspension and never registers or
    /// replaces state for the newer appearance.
    public func view(session: Wire.SessionSummary, projectKey: String,
                     lease: ChatViewLease?) async {
        if let lease {
            guard isCurrentChatViewLease(sessionId: session.id, lease: lease) else { return }
        }
        var session = session
        if visibleProjects.contains(projectKey),
           directoryOrderMembership[projectKey]?.contains(session.id) == true,
           sessionDirectoryFreshIds[projectKey]?.contains(session.id) != true {
            guard let verified = await resolveSessionForNavigation(
                projectKey: projectKey, sessionId: session.id),
                verified.id == session.id else { return }
            session = verified
            if let lease {
                guard isCurrentChatViewLease(sessionId: session.id, lease: lease) else { return }
            }
        }
        viewedSessions.insert(session.id)
        projectOf[session.id] = projectKey
        // 直达会话 ≠ 列表打开 (§3): viewing a session does NOT register
        // its project as visible — the list screen's own lifecycle owns
        // that. Recovery/re-arm facts come from the snapshot the view
        // itself installs.
        // Same-connection re-view may paint the cached rows first
        // (marked stale); a connection or identity switch hides/clears
        // them until the grant verifies (§3.7/T4 — the adopt path
        // clears them, so anything present here is same-connection).
        historyStale.insert(session.id)
        var sub = subs[session.id] ?? SubState()
        sub.owners["view"] = true
        // The create intent is handed to the view owner exactly once —
        // the subscription itself is never interrupted (§2.2).
        sub.owners.removeValue(forKey: "create")
        sub.terminal = nil
                sub.terminalKind = nil
        sub.failures = 0
        subs[session.id] = sub

        if isHosted(session) {
            evaluateSub(sessionId: session.id)
        }
        // The open decision is part of THIS user action: hosted sessions
        // attach directly through the driver; UNHOSTED sessions are
        // opened at most once HERE (user action), then the driver
        // attaches — the driver's own NOT_HOSTED path never opens (T3).
        // The open decision reads the authoritative row alone — never
        // the engine cache: an engine is live-subscription truth, and
        // a stale cached one (an abandoned create, a dead surface)
        // must never impersonate hosting (不能因旧 engine
        // 跳过 open).
        if !isHosted(session) {
            await openSession(projectKey: projectKey, sessionId: session.id)
        }
        if let lease {
            guard isCurrentChatViewLease(sessionId: session.id, lease: lease) else { return }
        }
        requestNewestHistory(sessionId: session.id)
        if let lease {
            guard isCurrentChatViewLease(sessionId: session.id, lease: lease) else { return }
        }
        if let draft = draft(for: session.id), !draft.pending.isEmpty {
            unknownBySession[session.id] = draft.pending
        }
    }

    // MARK: subscription driver (plan §2)

    /// Evaluate one session's driver at every event point (owner
    /// change, RPC reply, connection generation switch): at most one
    /// subscription RPC per session is in flight, and intent reversals
    /// wait for the in-flight reply before re-evaluating — never
    /// stacking inverse commands.
    private func evaluateSub(sessionId: String) {
        var sub = subs[sessionId] ?? SubState()
        subs[sessionId] = sub
        // Guards: no live client means settle to detached state only;
        // a session whose project grant is not yet verified on this
        // connection never issues subscription RPCs (T4).
        let online = client != nil
        let verified = projectOf[sessionId].map { grantVerified.contains($0) } ?? false
        let desired = !sub.owners.isEmpty && online && verified
        switch sub.actual {
        case .detached:
            if desired, sub.terminal == nil, sub.failures < 2 {
                sub.actual = .attaching
                subs[sessionId] = sub
                Task { await self.startAttach(sessionId: sessionId) }
            }
        case .attached:
            if !desired {
                sub.actual = .detaching
                subs[sessionId] = sub
                Task { await self.startDetach(sessionId: sessionId) }
            } else if sub.snapshotNeeds > 0 {
                // Consume the outstanding demand ENTIRELY at dispatch —
                // anything raised during this flight re-marks it, and
                // the reply's evaluation triggers at most one follow-up.
                sub.snapshotNeeds = 0
                sub.actual = .attaching
                subs[sessionId] = sub
                Task { await self.startAttach(sessionId: sessionId) }
            }
        case .attaching, .detaching:
            break
        }
        settleWaiters(sessionId: sessionId)
    }

    /// Evaluate every session that has any driver state.
    private func evaluateAllSubs() {
        for sessionId in subs.keys.sorted() {
            evaluateSub(sessionId: sessionId)
        }
    }

    private func startAttach(sessionId: String) async {
        guard let client else {
            subs[sessionId]?.actual = .detached
            evaluateSub(sessionId: sessionId)
            return
        }
        let epoch = connEpoch
        let operation = UUID()
        attaching[sessionId, default: []].insert(operation)
        defer {
            attaching[sessionId]?.remove(operation)
            if attaching[sessionId]?.isEmpty == true {
                attaching.removeValue(forKey: sessionId)
            }
            release(sessionId)
        }
        do {
            let snapshot = try await client.request(
                method: "session/attach",
                params: Wire.SessionIdParams(sessionId: sessionId),
                as: Wire.Snapshot.self)
            // The reply must belong to THIS exact operation on THIS
            // connection: a revoke dropped the token set entirely, so a
            // pre-revocation reply arriving after a re-grant can never
            // install state into the re-granted session — `self.client
            // === client` alone does not cover same-connection
            // revoke/re-grant.
            guard self.client === client, epoch == connEpoch,
                  attaching[sessionId]?.contains(operation) == true else { return }
            var sub = subs[sessionId] ?? SubState()
            sub.failures = 0
            // The owner set the reply sees decides the outcome. An
            // EMPTY owner set must never install a snapshot — the old
            // probeOnly/allSatisfy bug made vacuous truth install
            // engines nobody wanted (including on already-cancelled
            // grants). Probe/audit owners DO install (their snapshot is
            // the evidence) and release right after.
            let hadProbe = sub.owners.keys.contains { $0 == "probe" || $0.hasPrefix("audit:") }
            let hadPersistent = sub.owners.keys.contains { $0 != "probe" && !$0.hasPrefix("audit:") }
            let wanted = hadPersistent || hadProbe
            if hadProbe, !hadPersistent {
                sub.owners = sub.owners.filter { !$0.key.hasPrefix("audit:") && $0.key != "probe" }
            }
            if wanted {
                sub.actual = .attached
                subs[sessionId] = sub
                // Same-cause success clears the session's attach error.
                if let kind = sessionErrors[sessionId]?.kind, kind != .historyReadFailed {
                    sessionErrors.removeValue(forKey: sessionId)
                }
                installSnapshot(snapshot)
            } else {
                sub.actual = .detaching
                subs[sessionId] = sub
                // The subscription is live server-side but unwanted:
                // tear it down — never install its engine.
                Task { await self.startDetach(sessionId: sessionId) }
                return
            }
            evaluateSub(sessionId: sessionId)
        } catch let KernelError.rpc(_, message, data) {
            guard self.client === client,
                  attaching[sessionId]?.contains(operation) == true else { return }
            var sub = subs[sessionId] ?? SubState()
            sub.actual = .detached
            let dataCode = data?.code.rawValue
            if dataCode == "SESSION_OWNED" {
                // Terminal display fact, not an error spinner. The
                // ownership fact can only change server-side: while
                // the session stays viewed, its project's catalog
                // reads owe the re-arm evidence — releasing the other
                // process's hold is proven by the next list truth
                // (§8.3 订阅恢复).
                sub.terminal = "该会话正被其他进程持有"
                sub.terminalKind = .ownedByOtherProcess
                sub.owners = [:]
                // No fact-read bookkeeping: every catalog pass already
                // carries kernel/status — the daemon's own hosting
                // truth. The pass re-arms a still-viewed terminal the
                // moment that truth changes (§8.3 订阅恢复: kernel
                // 事实驱动, 不是一次性全表读标志).
            } else if dataCode == "SESSION_NOT_HOSTED" {
                // Never auto-opened here: the user-action view flow owns
                // the single open; automatic paths land on the terminal
                // state with a manual open button (T3). Owners SURVIVE:
                // the terminal flag is what stops retries — a user open/
                // retry re-arms the very same intent.
                sub.terminal = "会话未在 Mac 上打开"
                sub.terminalKind = .notHostedOnMac
            } else {
                sub.failures += 1
                if sub.failures >= 2 {
                    sub.terminal = message
                    sub.terminalKind = .other
                }
            }
            subs[sessionId] = sub
            if let terminal = sub.terminal {
                sessionErrors[sessionId] = SessionError(
                    kind: sub.terminalKind ?? .other, text: terminal)
            }
            evaluateSub(sessionId: sessionId)
        } catch {
            // disconnected / malformed reply: the OUTCOME IS UNKNOWN —
            // the whole connection is torn down (plan §2.4), never a
            // re-issued attach on the same socket.
            guard self.client === client,
                  attaching[sessionId]?.contains(operation) == true else { return }
            subs[sessionId]?.actual = .detached
            socketDropped(client)
        }
    }

    private func startDetach(sessionId: String) async {
        guard let client else {
            subs[sessionId]?.actual = .detached
            evaluateSub(sessionId: sessionId)
            return
        }
        let operation = UUID()
        detaching[sessionId, default: []].insert(operation)
        defer {
            detaching[sessionId]?.remove(operation)
            if detaching[sessionId]?.isEmpty == true {
                detaching.removeValue(forKey: sessionId)
            }
        }
        do {
            _ = try await client.request(
                method: "session/detach",
                params: Wire.SessionIdParams(sessionId: sessionId),
                as: Wire.SessionIdResult.self)
            guard self.client === client,
                  detaching[sessionId]?.contains(operation) == true else { return }
            subs[sessionId]?.actual = .detached
            evaluateSub(sessionId: sessionId)
        } catch KernelError.rpc {
            guard self.client === client,
                  detaching[sessionId]?.contains(operation) == true else { return }
            // "not subscribed"/"not hosted" answers count as detached:
            // the subscription does not exist either way (plan §2.5).
            subs[sessionId]?.actual = .detached
            evaluateSub(sessionId: sessionId)
        } catch {
            guard self.client === client,
                  detaching[sessionId]?.contains(operation) == true else { return }
            subs[sessionId]?.actual = .detached
            socketDropped(client)
        }
    }

    /// resync/lagged raise one fresh-snapshot demand; the driver
    /// consumes it with a replacement attach even while `actual` is
    /// already attached — after `session/lagged` the server-side
    /// forwarder is dead and nothing arrives otherwise (T2/B2).
    private func wantSnapshot(sessionId: String) {
        // A snapshot demand IS a subscription break (lagged forwarder
        // dead / seq gap / epoch change): events may have been missed,
        // so the next page after the replacement must replace, never
        // merge across the gap.
        var window = windows[sessionId] ?? HistWindow()
        bumpWindowRevision(sessionId: sessionId, &window)
        window.forceReplace = true
        windows[sessionId] = window
        var sub = subs[sessionId] ?? SubState()
        // N lagged events during one in-flight replacement collapse into
        // at most ONE follow-up: the counter is a capped boolean+one,
        // never an unbounded queue (each dispatched attach consumes the
        // outstanding demand entirely).
        sub.snapshotNeeds = min(sub.snapshotNeeds + 1, 2)
        // A lagged subscription is factually dead server-side: the
        // driver's engine must not be trusted as current.
        sub.terminal = nil
                sub.terminalKind = nil
        sub.failures = 0
        subs[sessionId] = sub
        evaluateSub(sessionId: sessionId)
    }

    /// One-shot audit probe (T8): a session already attached with a
    /// live engine is read directly with ZERO RPC; otherwise a one-shot
    /// owner drives the state machine and the probe reads ONLY the
    /// snapshot the machine installed — never a direct attach RPC,
    /// never an open, never any write.
    private func auditEngine(sessionId: String, opId: String,
                             client: any ServerConnection) async -> SyncEngine? {
        if let engine = engines[sessionId],
           subs[sessionId]?.actual == .attached,
           !engine.stale {
            return engine
        }
        var sub = subs[sessionId] ?? SubState()
        sub.owners["audit:" + opId] = true
        subs[sessionId] = sub
        evaluateSub(sessionId: sessionId)
        _ = try? await attach(sessionId: sessionId)
        if var sub = subs[sessionId] {
            sub.owners.removeValue(forKey: "audit:" + opId)
            subs[sessionId] = sub
            evaluateSub(sessionId: sessionId)
        }
        guard self.client === client else { return nil }
        return engines[sessionId]
    }

    /// User retry of a terminally failed subscription: re-arms the
    /// driver once (manual action — never automatic).
    public func retrySession(sessionId: String) {
        let wasUnhosted = subs[sessionId]?.terminalKind == .notHostedOnMac
        var sub = subs[sessionId] ?? SubState()
        sub.terminal = nil
                sub.terminalKind = nil
        sub.failures = 0
        sub.owners["view"] = true
        subs[sessionId] = sub
        if wasUnhosted, let projectKey = projectOf[sessionId] {
            // A bare re-attach of an unhosted session can only fail
            // again — the user retry IS the open action.
            Task { await openSession(projectKey: projectKey, sessionId: sessionId) }
        } else {
            evaluateSub(sessionId: sessionId)
        }
    }

    /// The created session's navigation never happened (catalog lag
    /// dismissed the sheet) or the user backed out to the list while
    /// the project is still visible: the create intent releases — the
    /// driver detaches when nothing else holds the session (§2.2/B3).
    /// When the create owner WAS the last one, the engine installed
    /// for the handoff is released together with it (最后一
    /// 个 create owner 放弃时释放本次交接的 engine 等状态): a stale
    /// handoff engine would otherwise make the next tap on the very
    /// same authoritative row look like an old live subscription —
    /// one open, two newest reads. Real owners that are not the
    /// create handoff are untouched, the confirmed draft settlement
    /// is never reverted, and nothing here touches the connection.
    public func abandonCreatedSession(_ sessionId: String) {
        guard var sub = subs[sessionId] else { return }
        sub.owners.removeValue(forKey: "create")
        if sub.owners.isEmpty {
            // Nobody owns this session anymore — release everything
            // the handoff installed, exactly like the abandonment at
            // the create reply itself. The window invalidates so no
            // rows merge across the subscription break.
            harvestEngineEntries(engines[sessionId], sessionId: sessionId,
                                 kind: .reconnect)
            engines.removeValue(forKey: sessionId)
            var window = windows[sessionId] ?? HistWindow()
            bumpWindowRevision(sessionId: sessionId, &window)
            window.forceReplace = true
            windows[sessionId] = window
        }
        subs[sessionId] = sub
        evaluateSub(sessionId: sessionId)
    }

    /// Waiters of the test/public `attach` hook, resumed the moment the
    /// driver settles — continuations, never sleep/poll loops (T12).
    private var attachWaiters: [String: [(SubState) -> Void]] = [:]

    private func settleWaiters(sessionId: String) {
        guard let sub = subs[sessionId],
              sub.actual != .attaching, sub.actual != .detaching,
              let waiters = attachWaiters.removeValue(forKey: sessionId)
        else { return }
        for waiter in waiters { waiter(sub) }
    }

    /// Public/test hook: drive a session to the attached state through
    /// the same single-flight machine (never a parallel direct RPC).
    public func attach(sessionId: String, projectKey: String? = nil) async throws {
        if let projectKey { projectOf[sessionId] = projectKey }
        var sub = subs[sessionId] ?? SubState()
        if sub.owners.isEmpty && sub.actual == .detached {
            // A bare attach without a view owner is a one-shot probe:
            // register a transient owner the caller must release.
            sub.owners["probe"] = true
        }
        sub.terminal = nil
                sub.terminalKind = nil
        sub.failures = 0
        subs[sessionId] = sub
        evaluateSub(sessionId: sessionId)
        let settled: SubState = await withCheckedContinuation { continuation in
            if let current = subs[sessionId],
               current.actual != .attaching, current.actual != .detaching {
                continuation.resume(returning: current)
                return
            }
            var boxed: CheckedContinuation<SubState, Never>? = continuation
            attachWaiters[sessionId, default: []].append { state in
                boxed?.resume(returning: state)
                boxed = nil
            }
        }
        guard settled.actual == .attached, engines[sessionId] != nil else {
            throw KernelError.disconnected
        }
    }

    private func installSnapshot(_ snapshot: Wire.Snapshot) {
        let hadEngineBeforeInstall = engines[snapshot.session.id] != nil
        // 重连分段 (§6): before the replacement discards them, every
        // worker's already-received entries close into the archive as
        // 重连前. The fresh snapshot's entries become the new OPEN
        // segment (the live engine itself) — nothing is deduped by
        // text, nothing is dropped; the breakpoint between the segments
        // says the two may overlap or have a gap.
        if hadEngineBeforeInstall {
            harvestEngineEntries(engines[snapshot.session.id],
                                 sessionId: snapshot.session.id,
                                 kind: .reconnect)
        }
        // The reinstall may have missed lifecycle events in the gap:
        // every detail of this session is one revision behind until a
        // refetch proves otherwise.
        if hadEngineBeforeInstall,
           let existing = workerDetails[snapshot.session.id] {
            var details = existing
            for key in details.keys {
                details[key]?.revision += 1
                let hasDetail = details[key]?.data != nil
                if hasDetail { details[key]?.stale = true }
            }
            workerDetails[snapshot.session.id] = details
        }
        engines[snapshot.session.id] = SyncEngine(snapshot: snapshot)
        projectOf[snapshot.session.id] = snapshot.session.projectKey
        if snapshot.activeTurn != nil {
            runningSessions.insert(snapshot.session.id)
        } else {
            runningSessions.remove(snapshot.session.id)
        }
        // A break exists only for a RE-install over an existing
        // subscription (lagged, resync, recovery re-attach): events may
        // have been missed in the gap, so rows loaded under the old
        // subscription never merge across it. The FIRST install breaks
        // nothing — history reads are subscription-independent truth,
        // and invalidating the in-flight first page would only cost the
        // redundant double-read the review forbids. Leave/re-view breaks
        // are already invalidated by leave() itself.
        var window = windows[snapshot.session.id] ?? HistWindow()
        let reinstall = hadEngineBeforeInstall
        if reinstall {
            bumpWindowRevision(sessionId: snapshot.session.id, &window)
            window.forceReplace = true
            windows[snapshot.session.id] = window
        }
        markWorkersStale(snapshot.session.id)
        workerCardsInvalidate(sessionId: snapshot.session.id)
        staleMemoryCache.insert(snapshot.session.id)
        if let keys = Optional(panelData[snapshot.session.id] ?? [:])
            .map({ Set($0.keys.filter { $0.hasPrefix("worker:") }.map { String($0.dropFirst("worker:".count)) }) }) {
            staleWorkerDetails[snapshot.session.id] = keys
        }
        // Only a break needs the post-break truth: events missed in
        // the gap may have written rows. The FIRST install of a fresh
        // view is covered by the view path's own newest read — a second
        // read here would be exactly the redundant double-read the
        // review forbids. `forceReplace` marks every break boundary
        // (adopt/leave/resync/lagged), so a recovery re-attach — which
        // has no fresh view() call — still re-reads exactly once.
        if reinstall || window.forceReplace {
            requestNewestHistory(sessionId: snapshot.session.id)
        }
        // attach 落地：打开中的任务详情补读一次 — the revision bumps
        // of the reinstall already marked them stale, and open overlays
        // converge without the user re-tapping.
        if reinstall {
            refreshOpenWorkerDetails(sessionId: snapshot.session.id)
        }
        // The panel pass has the same break rule as the fullscreen
        // details: a reinstall may have missed membership facts, so the
        // live panel owes one coalesced zero-row reconcile plus the
        // visible/open point re-reads. The first install reconciles
        // nothing — no pass exists yet.
        if reinstall {
            reconcileWorkerWindowMembership(sessionId: snapshot.session.id)
        }
        // The install invalidated occupancy above. Give the currently
        // mounted surface exactly one asynchronous pass through its
        // existing sampling path so fixed rows under a static viewport
        // re-register without scrolling.
        kickWorkerCardsForCurrentSurface(sessionId: snapshot.session.id)
    }

    /// Reuse the post-snapshot measurement kick for another production
    /// invalidation. The asynchronous pass re-checks the exact surface
    /// token, live engine and visibility before touching sampling.
    private func kickWorkerCardsForCurrentSurface(sessionId: String) {
        if let installed = olderInputValidators[sessionId],
           let kick = installed.workerCardsKick {
            let token = installed.token
            Task { @MainActor [weak self] in
                guard let self,
                      self.olderInputValidators[sessionId]?.token === token,
                      self.engines[sessionId] != nil,
                      self.isTranscriptSurfaceVisible(sessionId: sessionId)
                else { return }
                kick()
            }
        }
    }

    /// Held events for a just-attached session; the engine's seq<=seq
    /// dedup drops what the snapshot already contained. Events lost to
    /// the cap force a resync — a partial replay is worse than none.
    private func release(_ sessionId: String) {
        let mine = held.filter { $0.sessionId == sessionId }
        held.removeAll { $0.sessionId == sessionId }
        for event in mine { ingestEvent(event) }
        if lostEvents.remove(sessionId) != nil {
            resync(sessionId: sessionId)
        }
    }

    /// Leaving a chat view: release the view owner — the driver
    /// detaches when no owner remains (nothing else: no stop, no close;
    /// the daemon keeps running). The engine drops so a re-view never
    /// trusts rows of a dead subscription.
    public func leave(sessionId: String) async {
        await leave(sessionId: sessionId, lease: nil)
    }

    /// Owner-scoped leave. A late disappearance of a superseded appearance
    /// is a no-op; only the still-current appearance revokes visibility,
    /// input validation, worker-card demand, engine and view ownership.
    public func leave(sessionId: String, lease: ChatViewLease?) async {
        if let lease {
            guard chatViewLeases[sessionId] === lease else { return }
            lease.released = true
            chatViewLeases.removeValue(forKey: sessionId)
        }
        viewedSessions.remove(sessionId)
        // Leaving IS a visibility transition of the single source
        // (§8.3): queued older demands of this surface die even if the
        // transcript's own disappearance report never arrives.
        if transcriptSurfaceVisible.removeValue(forKey: sessionId) != nil {
            transcriptVisibilityEpochs[sessionId, default: 0] += 1
            cancelUnsentOlderDemandSync(sessionId: sessionId)
            // Leaving occludes the surface even without a SwiftUI
            // callback: in-flight tickets die, slots release.
            workerCardsOccluded(sessionId: sessionId)
        }
        // 离开会话无条件作废旧在途回看并推进曝光代 —— 不依赖聊天
        // 可见性键是否存在: 活动页有自己的曝光生命周期。
        for taskId in (workerLookbacks[sessionId] ?? [:]).keys {
            let key = Self.workerLookbackKey(sessionId, taskId)
            workerLookbackExposed[key] = false
        }
        voidWorkerLookbackInFlights(sessionId: sessionId)
        // The verdict of the surface backing this session belongs to
        // the surface's lifecycle — a genuine leave must never strand
        // it in the model (退出聊天不留输入验证器). The
        // surface's own token-scoped uninstall still pairs normally;
        // ordering between the two is irrelevant by the token guard.
        olderInputValidators.removeValue(forKey: sessionId)
        harvestEngineEntries(engines[sessionId], sessionId: sessionId, kind: .reconnect)
        engines.removeValue(forKey: sessionId)
        // The subscription break invalidates installed worker details:
        // they keep rendering (cached, honestly) but re-verify on the
        // next attach instead of passing as current truth.
        if var details = workerDetails[sessionId] {
            for key in details.keys where details[key]?.data != nil {
                details[key]?.revision += 1
                details[key]?.stale = true
            }
            workerDetails[sessionId] = details
        }
        // Leaving detaches the subscription: the window invalidates —
        // cached rows may paint on re-view (stale-marked) but must never
        // merge with post-break pages as if continuous.
        var window = windows[sessionId] ?? HistWindow()
        bumpWindowRevision(sessionId: sessionId, &window)
        window.forceReplace = true
        windows[sessionId] = window
        guard var sub = subs[sessionId] else { return }
        sub.owners.removeValue(forKey: "view")
        subs[sessionId] = sub
        evaluateSub(sessionId: sessionId)
    }

    // MARK: history paging — window machine (plan §3)

    /// Per-session history window: one monotonically increasing
    /// revision, at most one in-flight page request, older/newest dirty
    /// flags tracked separately. A reply is only accepted with the
    /// revision and token it was dispatched with — a late page of a
    /// superseded window can never land over a newer truth.
    struct HistWindow {
        var revision = 0
        var inFlight: Int?
        var inFlightKind: String?
        /// The cursor the in-flight older page was dispatched with —
        /// a demand re-registered for the exact same cursor coalesces
        /// into this flight instead of queueing a duplicate (§8.3:
        /// 手动与自动共用同一个在途游标).
        var inFlightCursor: UInt64?
        var dirtyNewest = false
        /// Older-page demand, bound to the exact cursor it was
        /// registered for. A demand can dispatch ONLY while the window
        /// still sits at that cursor, the revision is unchanged and the
        /// session is still viewed — a re-registered demand for a
        /// cursor already in flight or already answered is satisfied,
        /// never re-sent.
        var olderDemandCursor: UInt64?
        /// The transcript visibility epoch the demand was decided
        /// under (nil for an epoch-less manual registration). Anything
        /// that hides or reshows the surface — panels, sheets, alerts,
        /// the worker fullscreen, backgrounding, verification, leaving
        /// — advances the epoch, so a queued demand decided BEFORE the
        /// occlusion can never dispatch after it, however the async
        /// registration task interleaves (§8.3: 已排队操作用实时可见
        /// epoch 保护).
        var olderDemandEpoch: Int?
        /// Whether the demand is automatic (prefetch machine) — only
        /// automatic demands are re-validated against the input
        /// validator at send time: a deliberate button press survives
        /// the gesture ending (§8.3: 不误取消按钮).
        var olderDemandAutomatic = true
        /// The immutable input identity of the exact act that decided
        /// an automatic demand (登记携带独立、不可变、含来源
        /// 的身份): the mount token object + generation + kind of the
        /// deciding act. Validation never compares bare numbers — the
        /// token object must still be the session's installed validator
        /// and the generation still current within it. nil for the
        /// manual button, which no input lifecycle cancels.
        var olderDemandTicket: OlderInputTicket?
        var replaceableReservation: Int?
        /// The revision the older demand was registered under — a
        /// break (leave/undo/reconnect) voids the demand with the
        /// window itself.
        var olderDemandRevision = 0
        /// A `turn/finished` arrived while a newest page was in flight:
        /// the turn's persisted messages may postdate the server-side
        /// sample of that flight, so its completion owes EXACTLY ONE
        /// trailing newest read (§4 跟随) — never zero, never more:
        /// the trailing read IS the newest page of every finish that
        /// arrived during its own flight.
        var finishedTrailing = false
        /// The next accepted newest page is an authoritative FULL
        /// replacement: set on every subscription-break boundary
        /// (snapshot install, stream gap, undo) — merging across a break
        /// would keep rows the server no longer has (review §4).
        var forceReplace = false
        /// Keyed merge rows of the accepted pages (§5.5.4: the items
        /// live inside the window whose truth they are — a dropped
        /// window can never leave its rows behind).
        var items: [HistItem]?
        /// The end the most recent historyReadFailed failure belongs to.
        var failureEnd: String?
        /// Raw message bounds of the accepted pages (§8.3: 已读窗口保留
        /// 原始边界). Display rows cannot represent folded tool-result
        /// messages — only these bounds can prove or disprove continuity
        /// of a re-read newest page.
        var pageBounds: (lo: UInt64, hi: UInt64)?
    }
    /// Internal (not private) so the acceptance tests can prove a dropped
    /// event leaves the window revision untouched (M2 D3).
    var windows: [String: HistWindow] = [:]
    /// The window revision per session — published so the prefetch
    /// machine can invalidate its single-flight latch when a break
    /// voids the in-flight page it fired. Bumped exactly where
    /// `HistWindow.revision` is.
    @Published public var historyWindowRevisions: [String: Int] = [:]

    /// Which ends ("newest"/"older") currently carry a failed read.
    /// The ends are INDEPENDENT: one end failing, retrying or
    /// succeeding never affects the other end's failure state (§8.3:
    /// 两端失败各自的重试都保留). The displayed error/retitle follows
    /// the most recent failure (`historyFailureEnds`).
    @Published private var historyFailedEnds: [String: Set<String>] = [:]
    /// The end the most recent historyReadFailed failure belongs to —
    /// the retitle of the single error banner and the end the manual
    /// retry re-arms. Projection of the per-session window units (§5.5.4).
    private var historyFailureEnds: [String: String] {
        get {
            var out: [String: String] = [:]
            for (key, window) in windows {
                if let end = window.failureEnd { out[key] = end }
            }
            return out
        }
        set {
            var keys = Set(windows.keys)
            keys.formUnion(newValue.keys)
            for key in keys {
                if windows[key] == nil, newValue[key] != nil {
                    windows[key] = HistWindow()
                }
                windows[key]?.failureEnd = newValue[key]
            }
        }
    }

    /// The end this session's historyReadFailed error belongs to, or
    /// nil when no such error is displayed.
    public func historyFailureEnd(_ sessionId: String) -> String? {
        guard sessionErrors[sessionId]?.kind == .historyReadFailed else { return nil }
        return historyFailureEnds[sessionId] ?? "older"
    }

    /// Whether the given end still carries an unresolved failed read —
    /// the UI's per-end retry surface (the newest-end banner retry vs
    /// the top button's retry).
    public func historyEndFailed(_ sessionId: String, end: String) -> Bool {
        historyFailedEnds[sessionId]?.contains(end) == true
    }

    private func bumpWindowRevision(sessionId: String, _ window: inout HistWindow) {
        window.revision += 1
        window.replaceableReservation = nil
        window.inFlight = nil
        window.inFlightKind = nil
        // Invalidation discards the demands of the dead window whole —
        // §8.3 audit: a finishedTrailing or dirty flag owed to the old
        // truth must not survive into the replacement (undo + fresh
        // newest read must not drag an old trailing read behind it).
        // Whatever re-read the caller requests afterwards dirties the
        // new window on its own authority, right here in sequence.
        window.finishedTrailing = false
        window.dirtyNewest = false
        window.olderDemandCursor = nil
        window.olderDemandEpoch = nil
        window.olderDemandAutomatic = true
        window.olderDemandTicket = nil
        window.inFlightCursor = nil
        window.forceReplace = false
        historyWindowRevisions[sessionId] = window.revision
        // Failure state belongs to the window's truth: invalidating
        // the window retires the per-end failure latches and the
        // displayed read error with it — a re-grant/undo/reconnect
        // fresh window never inherits a dead window's failure
        // (§8.3: 失效窗口清本窗口错误).
        if sessionErrors[sessionId]?.kind == .historyReadFailed {
            sessionErrors.removeValue(forKey: sessionId)
        }
        historyFailedEnds.removeValue(forKey: sessionId)
        historyFailureEnds.removeValue(forKey: sessionId)
    }
    /// The one teardown of a session's transcript scope (§5.5.4): the
    /// window unit — merge rows, failure record and raw page bounds
    /// inside it — plus every published projection. Subscription input
    /// validators, visibility epochs and the connection identity are
    /// deliberately NOT part of the transcript and stay independent.
    private func dropTranscript(sessionId: String) {
        windows.removeValue(forKey: sessionId)
        history.removeValue(forKey: sessionId)
        historyCursors.removeValue(forKey: sessionId)
        historyHasMore.removeValue(forKey: sessionId)
        historyFailedEnds.removeValue(forKey: sessionId)
        historyWindowRevisions.removeValue(forKey: sessionId)
        historyStale.remove(sessionId)
    }

    private var windowToken = 0
    /// Rows of a same-connection leave/re-view paint first but are
    /// marked stale until the authoritative newest page lands.
    @Published public var historyStale: Set<String> = []
    /// T7: any new snapshot is a subscription-break boundary — worker
    /// and memory caches go stale once and re-fetch once when visible.
    @Published public var staleWorkerCache: Set<String> = []
    /// Bumped every time the workers cache is marked stale: a fetch that
    /// captured revision N and completes at revision N consumed the
    /// staleness; completing at a NEWER revision means a lifecycle event
    /// dirtied the cache mid-flight and the fresh data is already behind.
    public private(set) var workerCacheRevision: [String: Int] = [:]
    private func markWorkersStale(_ sessionId: String) {
        staleWorkerCache.insert(sessionId)
        workerCacheRevision[sessionId, default: 0] += 1
    }
    /// Per-task delegation-card summaries: the center is a plain state
    /// container; cards observe their own per-task object, so a single
    /// row update never copies or republishes any table.
    public let workerCards = WorkerCardSummaryCenter()
    @Published public var staleMemoryCache: Set<String> = []
    /// T4: same-identity history/panel caches survive a connection
    /// switch, but nothing renders before the project's grant is
    /// verified on the new connection. Keys are project keys.
    @Published public var grantVerified: Set<String> = []
    /// Bumped on every connection switch: panel and history-window
    /// replies from before the switch are void even if the client
    /// object comparison races (T4).
    private var panelEpoch = 0
    /// `project/list` answered on this connection (even with zero
    /// grants — an empty answer is still proof). Gates the recovery
    /// cycle accounting.
    private var catalogReady = false

    /// Register demand for the authoritative newest page: re-view,
    /// attach completion, turn/finished. Continuity decides merge vs
    /// full replacement at reply time — never a blind min-cursor mix.
    func requestNewestHistory(sessionId: String) {
        var window = windows[sessionId] ?? HistWindow()
        // Dedupe: the in-flight newest page already IS the answer to
        // this demand, and a queued dirty flag needs no second entry —
        // re-view plus installSnapshot must cost one read, not two.
        if window.inFlight == nil || window.inFlightKind != "newest" {
            window.dirtyNewest = true
        }
        windows[sessionId] = window
        pumpHistory(sessionId: sessionId)
    }

    /// turn/undone rewrites the window: delete the range rows and
    /// invalidate everything in flight, then re-read the newest page.
    private func undoRewrite(sessionId: String, range: (UInt64, UInt64)?) {
        if let range, var items = historyItems[sessionId] {
            items.removeAll { item in
                guard let id = item.row.messageId else { return false }
                return id >= range.0 && id <= range.1
            }
            historyItems[sessionId] = items
            history[sessionId] = items.map(\.row)
        }
        var window = windows[sessionId] ?? HistWindow()
        bumpWindowRevision(sessionId: sessionId, &window)
        windows[sessionId] = window
        requestNewestHistory(sessionId: sessionId)
    }

    /// Older-page demand. Two callers share it: the intent-driven
    /// prefetch machine and the manual load/retry button (§4 — the
    /// button always reaches the earliest, even after the per-intent
    /// continuation cap). It is a one-shot demand, never re-armed
    /// automatically after a failure: retries are explicit.
    public func loadOlderHistory(sessionId: String) async {
        // The demand belongs to the reading surface: a session whose
        // chat the user LEFT never accepts new paging demands — the
        // re-view itself re-reads the newest truth, and an older page
        // for a surface nobody reads is pure waste (§8.3: 离开不再投入).
        guard viewedSessions.contains(sessionId) else { return }
        registerOlderDemand(sessionId: sessionId,
                            epoch: transcriptVisibilityEpochs[sessionId] ?? 0, automatic: false)
    }

    /// The single registration path of older-page demand, callable
    /// synchronously from the reading surface: the decision and the
    /// registration are one synchronous sequence, and `epoch` pins the
    /// visibility generation the decision was made under. An epoch
    /// mismatch means the surface occluded between decision and
    /// registration — the demand is dead on arrival.
    public func registerOlderDemand(sessionId: String, epoch: Int?,
                                    automatic: Bool = true,
                                    ticket: OlderInputTicket? = nil) {
        guard viewedSessions.contains(sessionId) else { return }
        // The older end's own failure latch blocks automatic AND plain
        // manual re-entry: retryHistoryRead (the retry button) is the
        // only way back — a newest-end failure never blocks the older
        // end, and an older-end failure is never bypassed by re-issued
        // ordinary demand (§8.3: 入口不能绕过其本端失败).
        guard !historyEndFailed(sessionId, end: "older") else { return }
        guard historyHasMore[sessionId] == true,
              let cursor = historyCursors[sessionId] else { return }
        // Real-time visibility protection: a surface that already
        // reported itself occluded NEVER accepts new demands — a
        // registration that only lands after the occlusion (the
        // button's Task hop included) is dead on arrival.
        if transcriptSurfaceVisible[sessionId] == false { return }
        // Epoch protection: a demand decided before the surface hid
        // never registers after it (§8.3).
        if let epoch, epoch != transcriptVisibilityEpochs[sessionId] ?? 0 {
            return
        }
        if automatic {
            guard let verdict = olderInputVerdict(sessionId, ticket: ticket),
                  verdict.generationMatch, verdict.ongoing else { return }
        }
        var window = windows[sessionId] ?? HistWindow()
        if window.olderDemandCursor == cursor, !window.olderDemandAutomatic { return }
        if window.inFlightKind == "older", window.inFlightCursor == cursor {
            guard let reservation = window.replaceableReservation,
                  reservation == window.inFlight else { return }
            window.inFlight = nil
            window.inFlightKind = nil
            window.inFlightCursor = nil
            window.replaceableReservation = nil
        }
        window.olderDemandCursor = cursor
        window.olderDemandRevision = window.revision
        window.olderDemandEpoch = epoch
        window.olderDemandAutomatic = automatic
        window.olderDemandTicket = automatic ? ticket : nil
        windows[sessionId] = window
        pumpHistory(sessionId: sessionId)
    }

    /// Identity of ONE mounted transcript surface — the validator
    /// install/uninstall contract keys on it: an old surface can never
    /// uninstall the validator of the surface that replaced it, and
    /// each mount owns exactly one paired lifecycle (按页面
    /// 实例 mount token 成对安装/卸载).
    public final class TranscriptSurfaceToken: @unchecked Sendable {}

    /// The reading surface's synchronous verdict whether the input
    /// that decided an AUTOMATIC older demand is still alive (§8.3
    /// 手势意图结束时同步取消未发自动): each mounted surface installs
    /// one closure under its mount token; send-time re-validation
    /// consults it in the SAME synchronous sequence as the connection/
    /// revision/visibility checks. Manual button demands never consult
    /// it. The closure must capture the surface's facts WEAKLY — the
    /// model holding it must never keep a surface alive ().
    /// The verdict carries whether the input is CONTINUOUS (touch pan /
    /// inertia, VoiceOver focus resting): continuous inputs are
    /// re-validated at the wire, because a hand lifting before the send
    /// is a real cancellation (). Discrete VoiceOver paging
    /// actions validate at dispatch only: the platform's paging
    /// animation finishing afterwards is completion, not cancellation
    /// ().
    /// The verdict closure answers for ONE ticket — the immutable
    /// input identity carried by the demand being validated (/// 派发和到线验证指定 token), never "the current input" — a
    /// superseded demand's ticket fails its generation check even when
    /// a newer input happens to be alive.
    private var olderInputValidators: [String: (token: TranscriptSurfaceToken,
                                                verdict: (OlderInputTicket) -> (generationMatch: Bool, ongoing: Bool, continuous: Bool),
                                                workerCardsKick: (() -> Void)?)] = [:]

    /// Install the input validator for this mount, returning nothing —
    /// the token IS the handle. Re-installing under a new token
    /// replaces the verdict (the new surface owns the session now).
    /// The verdict carries three facts (§8.3b): whether the input
    /// GENERATION the demand was decided in is still the current one
    /// (a lift, a reversal out of the zone, an occlusion or a newer
    /// input ends it; a VoiceOver action's normal completion does
    /// not — completion is not cancellation); whether the input is
    /// provably ONGOING at this instant (the fire's own synchronous
    /// pass, or the real-time native truth read now); and whether the
    /// input is CONTINUOUS — continuous inputs re-validate their
    /// liveness at the wire, discrete paging actions validate it once
    /// at dispatch and are bound afterwards by the generation/epoch/
    /// visibility re-checks alone.
    public func installOlderInputValidator(sessionId: String,
                                           token: TranscriptSurfaceToken,
                                           workerCardsKick: (() -> Void)? = nil,
                                           verdict: @escaping (OlderInputTicket) -> (generationMatch: Bool, ongoing: Bool, continuous: Bool)) {
        if let installedValidator = olderInputValidators[sessionId], installedValidator.0 !== token {
            workerCardsOccluded(sessionId: sessionId)
        }
        olderInputValidators[sessionId] = (token, verdict, workerCardsKick)
    }

    /// Uninstall exactly the validator this token installed — a stale
    /// surface's disappearance (or a wrong ordering) never strips the
    /// replacement surface's verdict.
    public func uninstallOlderInputValidator(sessionId: String,
                                             token: TranscriptSurfaceToken) {
        guard olderInputValidators[sessionId]?.token === token else { return }
        olderInputValidators.removeValue(forKey: sessionId)
    }

    /// Whether THIS token is the session's currently installed surface
    /// token. The worker-card measurement pass is evidence of exposure
    /// only from the surface that owns the mount now — a replaced or
    /// never-mounted surface's callback (same session id, quick remount)
    /// never registers demand and never matches a newly re-entered id.
    public func transcriptSurfaceTokenIsCurrent(sessionId: String,
                                                token: TranscriptSurfaceToken) -> Bool {
        olderInputValidators[sessionId]?.token === token
    }

    /// The synchronous verdict consulted at dispatch AND at the wire
    /// (发送瞬间复核输入身份与活性).
    ///
    /// An automatic demand is validatable ONLY by the surface whose
    /// mount token object its ticket carries, and only while that
    /// exact token is the session's installed validator — a
    /// replacement mount never validates a predecessor's demand, and
    /// a session with no validator at all has no automatic input
    /// evidence: the automatic demand fails validation outright
    private func olderInputVerdict(_ sessionId: String,
                                   ticket: OlderInputTicket?) -> (generationMatch: Bool, ongoing: Bool, continuous: Bool)? {
        guard let ticket, let installed = olderInputValidators[sessionId],
              installed.token === ticket.surface else { return nil }
        return installed.verdict(ticket)
    }

    /// Whether `cursor`'s older read is live truth for the machine:
    /// dispatched-in-flight or registered-and-unsent. The prefetch
    /// machine cross-checks its own latch against this at decision
    /// time — a demand cancelled before dispatch (occlusion, leaving)
    /// must never block the cursor forever, while a dispatched read
    /// must never duplicate (§8.3).
    public func olderReadOutstanding(sessionId: String, cursor: UInt64) -> Bool {
        guard let window = windows[sessionId] else { return false }
        if window.inFlightKind == "older", window.inFlightCursor == cursor {
            return true
        }
        return window.olderDemandCursor == cursor
    }

    /// The dispatched-in-flight truth alone (区分尚未发送登记
    /// 与真的在途). An in-flight read is verified truth whose reply
    /// lands; a not-yet-sent registration is only a queued wish — a
    /// valid NEWER input may take the same cursor over.
    public func olderReadInFlight(sessionId: String, cursor: UInt64) -> Bool {
        guard let window = windows[sessionId] else { return false }
        return window.inFlightKind == "older" && window.inFlightCursor == cursor
    }

    /// The single visibility source of the reading surface (§8.3
    /// 动作5): the view folds panel, worker fullscreen, every sheet
    /// and alert, grant verification, scene phase and leaving into ONE
    /// input and reports it here synchronously. Every transition bumps
    /// the per-session epoch — queued older demands carry the epoch
    /// they were decided under and die if it moved on.
    public private(set) var transcriptVisibilityEpochs: [String: Int] = [:]
    private var transcriptSurfaceVisible: [String: Bool] = [:]

    /// Whether the CURRENTLY installed transcript surface of this
    /// session is exposed. The flag is absent until the surface makes
    /// its first synchronous report, and absence means hidden. A
    /// session without a live view owner is never exposed, regardless
    /// of what an old surface reported before disappearing.
    public func isTranscriptSurfaceVisible(sessionId: String) -> Bool {
        viewedSessions.contains(sessionId)
            && (transcriptSurfaceVisible[sessionId] ?? false)
    }

    /// Synchronous visibility report from the transcript surface.
    /// Hiding cancels every older demand not yet dispatched — an
    /// in-flight read is verified history truth and lands normally.
    /// Returns whether an unsent demand was actually cancelled: only
    /// then does the surface release its machine's cursor latch (a
    /// dispatched read keeps it — the reply is verified truth).
    @discardableResult
    public func syncTranscriptVisibility(sessionId: String, visible: Bool) -> Bool {
        let was = transcriptSurfaceVisible[sessionId] ?? false
        guard was != visible else { return false }
        transcriptSurfaceVisible[sessionId] = visible
        transcriptVisibilityEpochs[sessionId, default: 0] += 1
        if !visible {
            // Occlusion voids worker-card tickets in the same breath:
            // no reply of the hidden surface may write afterwards, and
            // nothing reads while the model says occluded.
            workerCardsOccluded(sessionId: sessionId)
            // In-flight lookback reads of this session void the same
            // way (8 日方案 §4 共同约束: 遮挡作废释放在途位, 不算确定
            // 错误); already-merged content stays.
            voidWorkerLookbackInFlights(sessionId: sessionId)
            return cancelUnsentOlderDemandSync(sessionId: sessionId)
        }
        return false
    }

    /// The synchronous half of demand cancellation — the reading
    /// surface calls it inside its own visibility transition so the
    /// cancel and the latch release share one synchronous sequence
    /// (§8.3: 取消未发与机器闩锁同点).
    @discardableResult
    public func cancelUnsentOlderDemandSync(sessionId: String) -> Bool {
        var window = windows[sessionId] ?? HistWindow()
        guard window.olderDemandCursor != nil else { return false }
        window.olderDemandCursor = nil
        window.olderDemandEpoch = nil
        window.olderDemandAutomatic = true
        window.olderDemandTicket = nil
        windows[sessionId] = window
        return true
    }

    /// Clear one end's failure latch plus the shared presentation
    /// state when nothing remains — the single bookkeeping shape used
    /// by the send path (latch retires at the wire) and by the landing
    /// path (same-cause success). §8.3a: 只影响本端历史 — the shared
    /// banner/kind are touched ONLY when they currently display a
    /// history read failure; an open error (heldByOther), a
    /// subscription error or a command failure of the same session is
    /// never wiped by history bookkeeping.
    private func clearHistoryFailureLatch(sessionId: String, end: String) {
        guard historyFailedEnds[sessionId]?.contains(end) == true else { return }
        historyFailedEnds[sessionId]?.remove(end)
        if let remaining = historyFailedEnds[sessionId], !remaining.isEmpty {
            if historyFailureEnds[sessionId] == end {
                historyFailureEnds[sessionId] = remaining.first
            }
        } else {
            historyFailedEnds.removeValue(forKey: sessionId)
            historyFailureEnds.removeValue(forKey: sessionId)
        }
        if sessionErrors[sessionId]?.kind == .historyReadFailed {
            if let remaining = historyFailedEnds[sessionId], !remaining.isEmpty {
                // The banner retitles to the surviving end's failure —
                // the kind stays historyReadFailed either way.
            } else {
                sessionErrors.removeValue(forKey: sessionId)
            }
        }
    }

    /// Manual retry after a failed history read (the button): re-arms
    /// exactly the end the state still owes — the newest page when
    /// nothing is loaded yet (or a replacement is pending), the older
    /// page when a cursor exists. Never automatic, never speculative.
    public func retryHistoryRead(sessionId: String) async {
        await retryHistoryRead(sessionId: sessionId, end: nil)
    }

    /// Retry one explicit end when given (`end` non-nil): the top
    /// button retries the OLDER end even when the shared banner
    /// currently retitles the newest end, and the banner retries the
    /// end it displays. Both ends keep their own failure state
    /// independently (§8.3: 两端失败各自的重试都保留).
    public func retryHistoryRead(sessionId: String, end requestedEnd: String?,
                                 epoch: Int? = nil) async {
        // Retry re-arms exactly the end the caller addresses (explicit)
        // or the end the DISPLAYED error belongs to (banner default).
        // The per-end failure record is the ONLY authority here — the
        // shared banner being dismissed changes presentation, never
        // retry reachability (§8.3: 关 banner 不清 per-end retry).
        let end = requestedEnd ?? historyFailureEnds[sessionId] ?? "older"
        guard historyEndFailed(sessionId, end: end) else { return }
        // A surface that already reported occlusion never registers
        // new demand — the button's own Task hop included.
        if transcriptSurfaceVisible[sessionId] == false { return }
        // When the caller carries the decision instant's visibility
        // epoch, a mismatch means the press predates an occlusion.
        if let epoch, epoch != transcriptVisibilityEpochs[sessionId] ?? 0 { return }
        // §8.3: the failure latch is NOT released at registration —
        // it retires exactly at the moment the retried read is
        // actually SENT (see the send path below). A retry cancelled
        // before the wire (occluded, invalidated, superseded) never
        // unlocked the failed cursor, so the retry button stays the
        // only way back and a later ordinary drag can never silently
        // fire the failed end.
        var window = windows[sessionId] ?? HistWindow()
        if end == "older", viewedSessions.contains(sessionId),
           let cursor = historyCursors[sessionId],
           historyHasMore[sessionId] == true {
            window.olderDemandCursor = cursor
            window.olderDemandRevision = window.revision
            // The button press pins the click instant's visibility
            // epoch when the caller carried one — decision and
            // registration share it (§8.3). A nil epoch still cannot
            // outlive occlusion: the visibility-state guard above and
            // the send-time re-validation both apply.
            window.olderDemandEpoch = epoch
            // A deliberate button press is MANUAL input: gesture-end
            // cancellation must never take it down, only occlusion
            // (visibility epoch/state) or invalidation may.
            window.olderDemandAutomatic = false
            window.olderDemandTicket = nil
        } else if end != "older" {
            window.dirtyNewest = true
        }
        windows[sessionId] = window
        pumpHistory(sessionId: sessionId)
    }

    /// §8.3: occlusion or leaving cancels the older demand that has not
    /// been dispatched yet. An in-flight read is NOT cancelled — its
    /// reply is verified history truth and merges normally; what dies
    /// is only the not-yet-sent demand of a surface the user cannot
    /// see. The failed-end latch is untouched: retry stays manual.
    /// Returns true when an unsent demand actually existed and was
    /// cancelled — the view resets the prefetch machine's cursor latch
    /// only then (a dispatched in-flight read keeps its latch, since
    /// its reply is verified truth that still lands).
    @discardableResult
    public func cancelUnsentOlderDemand(sessionId: String) async -> Bool {
        cancelUnsentOlderDemandSync(sessionId: sessionId)
    }

    /// `turn/finished` demands the newest page; when one is already in
    /// flight the demand CANNOT merge into it — the flight's server-side
    /// sample may predate the turn's persisted rows. Exactly one
    /// trailing read is owed (§4 跟随), delivered at the flight's end.
    private func demandNewestAfterFinish(sessionId: String) {
        var window = windows[sessionId] ?? HistWindow()
        if window.inFlightKind == "newest" {
            window.finishedTrailing = true
        } else {
            window.dirtyNewest = true
        }
        windows[sessionId] = window
        pumpHistory(sessionId: sessionId)
    }

    /// Back-compat entry points (tests/previews): the machine serves
    /// them through the same serialized window.
    public func loadNewestHistory(sessionId: String) async {
        requestNewestHistory(sessionId: sessionId)
    }
    public func refreshNewestHistory(sessionId: String) async {
        requestNewestHistory(sessionId: sessionId)
    }

    /// The synchronous send-time check every in-flight page request
    /// passes immediately before hitting the wire: connection identity
    /// (a superseded socket never sends), window revision and token
    /// (an invalidated window never sends), and — for older pages —
    /// the cursor/visibility facts the demand was decided under plus
    /// the automatic input's liveness (§8.3). On failure the in-flight
    /// marks clear so a newer truth is free to pump again.
    private func validateHistorySend(sessionId: String,
                                     client: any ServerConnection,
                                     revision: Int, token: Int, kind: String,
                                     cursor: UInt64?, demandEpoch: Int?,
                                     automatic: Bool,
                                     demandTicket: OlderInputTicket? = nil) -> Bool {
        var valid = self.client === client
        var window = windows[sessionId] ?? HistWindow()
        valid = valid && window.revision == revision && window.inFlight == token
        if valid, kind == "older", let cursor {
            valid = viewedSessions.contains(sessionId)
                && historyHasMore[sessionId] == true
                && historyCursors[sessionId] == cursor
                && transcriptSurfaceVisible[sessionId] != false
                && (demandEpoch == nil
                    || demandEpoch == transcriptVisibilityEpochs[sessionId] ?? 0)
            // §8.3: 预留 ≠ 已发. Marking the demand in-flight at
            // dispatch is only a RESERVATION — the final input
            // verdict is re-checked HERE, in the same synchronous
            // sequence as the connection/revision checks, moments
            // before the connection is actually called. An automatic
            // input that ended between dispatch and send kills the
            // send; whatever passes IS the sent request whose reply
            // lands normally, never cancelled after the fact.
            if valid, automatic {
                // The input GENERATION is always re-validated: a lift,
                // a reversal out of the zone, an occlusion or a newer
                // input since dispatch voids the send. A VoiceOver
                // action that completed NORMALLY keeps its generation
                // — completion is not cancellation (§8.3b). Continuous
                // inputs additionally re-validate their liveness: a
                // hand that lifted or a focus that moved on before
                // the send kills it. Discrete paging actions validated
                // their liveness once at dispatch.
                // The demand's OWN immutable ticket — never "the
                // current input": a superseded registration's ticket
                // fails the generation check even when a newer input
                // is alive (到线验证指定 token). Continuous
                // inputs (touch, resting focus) additionally
                // re-validate liveness — a hand lifting before the
                // send is a real cancellation. A discrete paging
                // action validated its liveness once at dispatch;
                // its animation completing normally afterwards is
                // completion, not cancellation.
                let verdict = olderInputVerdict(sessionId,
                                                ticket: demandTicket)
                valid = verdict?.generationMatch == true
                    && (!(verdict?.continuous ?? true) || verdict?.ongoing == true)
            }
        }
        if valid {
            if window.replaceableReservation == token {
                window.replaceableReservation = nil
                windows[sessionId] = window
            }
            return true
        }
        if window.inFlight == token {
            window.replaceableReservation = nil
            window.inFlight = nil
            window.inFlightKind = nil
            window.inFlightCursor = nil
            windows[sessionId] = window
            pumpHistory(sessionId: sessionId)
        }
        return false
    }

    private func pumpHistory(sessionId: String) {
        guard let client,
              let projectKey = projectOf[sessionId],
              // Cached rows never render AND no history reads go out
              // before this project's grant is verified on the current
              // connection (T4).
              grantVerified.contains(projectKey) else { return }
        var window = windows[sessionId] ?? HistWindow()
        guard window.inFlight == nil else { return }
        let kind: String
        let before: UInt64?
        var demandEpoch: Int?
        var demandAutomatic = true
        var demandTicket: OlderInputTicket?
        if window.dirtyNewest {
            window.dirtyNewest = false
            kind = "newest"
            before = nil
        } else if let demandCursor = window.olderDemandCursor {
            // Demand validation at dispatch — cursor, revision,
            // visibility epoch AND current viewing must still be
            // exactly what the demand was registered under. Anything
            // else drops the demand whole: a stale cursor is answered
            // truth already, a dead revision belongs to a window that
            // no longer exists, an epoch mismatch means the surface
            // occluded after the decision, and an unviewed session is
            // not a reading surface.
            let inputVerdictNow = olderInputVerdict(
                sessionId, ticket: window.olderDemandTicket)
            // A nil verdict means the automatic demand is unvalidatable
            // — no validator, or the ticket's mount is no longer the
            // installed surface: automatic input evidence is absent
            // and the demand dies (没有 validator 不允许自动发).
            let inputAlive = !window.olderDemandAutomatic
                || (inputVerdictNow?.generationMatch == true && inputVerdictNow?.ongoing == true)
            guard viewedSessions.contains(sessionId),
                  window.olderDemandRevision == window.revision,
                  window.olderDemandEpoch == nil
                    || window.olderDemandEpoch == (transcriptVisibilityEpochs[sessionId] ?? 0),
                  transcriptSurfaceVisible[sessionId] != false,
                  inputAlive,
                  historyHasMore[sessionId] == true,
                  historyCursors[sessionId] == demandCursor else {
                window.olderDemandCursor = nil
                window.olderDemandEpoch = nil
                window.olderDemandAutomatic = true
                window.olderDemandTicket = nil
                windows[sessionId] = window
                return
            }
            demandEpoch = window.olderDemandEpoch
            demandAutomatic = window.olderDemandAutomatic
            demandTicket = window.olderDemandTicket
            window.olderDemandCursor = nil
            window.olderDemandEpoch = nil
            window.olderDemandAutomatic = true
            window.olderDemandTicket = nil
            kind = "older"
            before = demandCursor
        } else {
            windows[sessionId] = window
            return
        }
        windowToken += 1
        let token = windowToken
        window.inFlight = token
        window.inFlightKind = kind
        window.inFlightCursor = before
        window.replaceableReservation = kind == "older" && demandAutomatic ? token : nil
        windows[sessionId] = window
        let revision = window.revision
        Task { [self] in
            // Send-time re-validation (§8.3): marking the demand
            // in-flight above and actually ISSUING the request here
            // are two different moments — occlusion, gesture end,
            // invalidation or a connection switch landing in between
            // must stop the send. Whatever passes this point is a
            // genuinely sent request: its reply is verified truth and
            // lands normally, never cancelled after the fact.
            if !validateHistorySend(sessionId: sessionId, client: client,
                                    revision: revision, token: token, kind: kind,
                                    cursor: before, demandEpoch: demandEpoch,
                                    automatic: demandAutomatic,
                                    demandTicket: demandTicket) {
                return
            }
            // The read IS being sent now — the failure latch of the
            // end this page reads retires exactly here (发送
            // 瞬间释放闩锁). Token/revision already validated above,
            // so this clear belongs to the live window; a failure of
            // THIS read re-inserts the latch in the error path, and a
            // successful landing clears it again idempotently.
            clearHistoryFailureLatch(sessionId: sessionId, end: kind)
            do {
                let page = try await client.request(
                    method: "session/history",
                    params: Wire.SessionHistoryParams(
                        projectKey: projectKey, sessionId: sessionId,
                        beforeMessageId: before, limit: 100),
                    as: Wire.SessionHistoryResult.self)
                guard self.client === client else { return }
                acceptPage(sessionId: sessionId, page: page,
                           revision: revision, token: token, kind: kind)
            } catch KernelError.disconnected {
                guard self.client === client else { return }
                socketDropped(client)
            } catch {
                guard self.client === client else { return }
                // §4 失败: no automatic retry. The error write is inside
                // the TOKEN guard — a reply of an invalidated window
                // (revision bumped in flight) must never stamp an error
                // onto the new truth. An older failure clears the older
                // demand entirely: the button (now a retry) is the only
                // way back, and it always reaches the earliest. A
                // finish-owed trailing read survives the failure — it
                // is the consequence of a real event, not a retry.
                var window = windows[sessionId] ?? HistWindow()
                guard window.inFlight == token else { return }
                window.inFlight = nil
                window.inFlightKind = nil
                window.inFlightCursor = nil
                // The failed read's demand dies with it: §4 — no
                // automatic retry, even when a second manual click
                // re-marked it mid-flight (§8.3 counterexample). The
                // button is now a retry and always reaches the
                // earliest. A finish-owed trailing read survives the
                // failure — it is the consequence of a real event, not
                // a retry.
                window.olderDemandCursor = nil
                if window.finishedTrailing {
                    window.finishedTrailing = false
                    window.dirtyNewest = true
                }
                // The failure record commits BEFORE the error publish:
                // the window carries its failed end first, the per-end
                // latch inserts second, and only then does sessionErrors
                // fire — an observer of the error publication can always
                // read the failure end synchronously (§M4-1: publishing
                // the error ahead of the end let listeners observe a
                // stale, not-yet-written failure end).
                window.failureEnd = kind
                windows[sessionId] = window
                historyFailedEnds[sessionId, default: []].insert(kind)
                sessionErrors[sessionId] = SessionError(
                    kind: .historyReadFailed,
                    text: "读取历史失败：\(error.localizedDescription)")
                // §8.3a v3: the failure itself is the retry evidence —
                // the in-chat affordance keys on the per-end latch and
                // the empty cursor directly. `historyHasMore` stays
                // server paging truth: a failed read writes NOTHING
                // into it (首次 newest 失败不写假 hasMore).
                pumpHistory(sessionId: sessionId)
            }
        }
    }

    private func acceptPage(sessionId: String, page: Wire.SessionHistoryResult,
                            revision: Int, token: Int, kind: String) {
        var window = windows[sessionId] ?? HistWindow()
        // Stale replies (superseded window revision or token) drop whole.
        guard window.revision == revision, window.inFlight == token else { return }
        window.inFlight = nil
        window.inFlightKind = nil
        window.inFlightCursor = nil
        let replacing = window.forceReplace && kind == "newest"
        // forceReplace is consumed ONLY by the newest page that
        // actually re-establishes the newest end. An older page
        // answering first is incremental paging — accepting it must
        // not launder the pending replacement demand away (§8.3: 重连
        // 先 newest 的合同不因一页 older 而失效).
        if kind == "newest" {
            window.forceReplace = false
        }
        // The finish-owed trailing read (§4): exactly one, delivered at
        // this flight's end regardless of its outcome.
        if window.finishedTrailing {
            window.finishedTrailing = false
            window.dirtyNewest = true
        }
        windows[sessionId] = window
        let incoming = projectRows(page.rows)
        let existing = historyItems[sessionId] ?? []
        let ids = existing.compactMap { $0.row.messageId }
        if kind == "newest" {
            // A truly empty page has no messages at all — rows can be
            // empty while folded tool results still carry messages, so
            // the emptiness test is the page bounds, never row count.
            if page.firstMessageId == nil {
                // The authoritative empty page is legal: the session was
                // cleared or undone to zero — wipe rows, cursor, tails.
                historyItems[sessionId] = []
                history[sessionId] = []
                historyCursors.removeValue(forKey: sessionId)
                historyHasMore[sessionId] = false
                historyPageBounds.removeValue(forKey: sessionId)
                clearAllTails(sessionId: sessionId)
            } else {
                var pageReplaced = true
                let overlap: Bool
                if let first = page.firstMessageId, let last = page.lastMessageId,
                   let bounds = loadedRawBounds(sessionId) {
                    // Continuity is judged on the ACCEPTED PAGES' RAW
                    // message bounds — never on display rows: folded
                    // tool-result messages project no rows, so a
                    // display-row based test would misread a fully
                    // overlapped window as disjoint and wipe the
                    // already-read history (§8.3 audit: 已读窗口保留
                    // 原始边界). Message ids are dense per session:
                    // exact overlap or the newest end advancing by one
                    // message both prove the same session timeline.
                    overlap = first <= bounds.hi + 1 && last >= bounds.lo
                } else {
                    overlap = false
                }
                if overlap && !replacing {
                    // Incremental merge ONLY across proven continuity
                    // (no subscription break since these rows loaded):
                    // keyed union, incoming wins on rewrites; the
                    // exhausted hasMore of the oldest end is NEVER
                    // overwritten by a refresh page.
                    historyItems[sessionId] = mergeHistory(existing, incoming)
                    pageReplaced = false
                } else {
                    // Disjoint (a turn can exceed one page, or long gaps):
                    // authoritative full replacement, cursor/hasMore
                    // reset from the new page — never hard-merged.
                    historyItems[sessionId] = incoming
                    historyCursors[sessionId] = page.firstMessageId
                    historyHasMore[sessionId] = page.hasMoreBefore
                    replaceTails(sessionId: sessionId, page: page)
                }
                history[sessionId] = historyItems[sessionId]?.map(\.row) ?? []
                noteAcceptedPageBounds(sessionId: sessionId, page: page,
                                       replacing: pageReplaced)
            }
            historyStale.remove(sessionId)
        } else {
            // Older page: keyed union, cursor/hasMore of the OLDEST end
            // advance only from this page.
            historyItems[sessionId] = mergeHistory(existing, incoming)
            history[sessionId] = historyItems[sessionId]?.map(\.row) ?? []
            if let first = page.firstMessageId {
                historyCursors[sessionId] = first
            }
            historyHasMore[sessionId] = page.hasMoreBefore
            noteAcceptedPageBounds(sessionId: sessionId, page: page,
                                   replacing: false)
        }
        dropCoveredTails(sessionId: sessionId, page: page, replaced: kind == "newest")
        // Same-cause success clears the failure of the end THIS page
        // read — never the other end's (§8.3: 两端失败各自保留). The
        // displayed banner retitles to the surviving end; the error
        // itself clears only when no end carries a failure anymore.
        // (Usually already clear: the latch retired when this read was
        // sent — idempotent.)
        if sessionErrors[sessionId]?.kind == .historyReadFailed {
            clearHistoryFailureLatch(sessionId: sessionId, end: kind)
        }
        pumpHistory(sessionId: sessionId)
    }

    /// Raw message bounds of the accepted pages, per session
    /// (§8.3: 已读窗口保留原始边界). Display rows cannot represent
    /// folded tool-result messages — only these bounds can prove or
    /// disprove continuity of a re-read newest page. Projection of the
    /// per-session window units (§5.5.4): cleared wherever the window's
    /// rows are dropped wholesale, destroyed with the window itself.
    private var historyPageBounds: [String: (lo: UInt64, hi: UInt64)] {
        get {
            var out: [String: (lo: UInt64, hi: UInt64)] = [:]
            for (key, window) in windows {
                if let bounds = window.pageBounds { out[key] = bounds }
            }
            return out
        }
        set {
            var keys = Set(windows.keys)
            keys.formUnion(newValue.keys)
            for key in keys {
                if windows[key] == nil, newValue[key] != nil {
                    windows[key] = HistWindow()
                }
                windows[key]?.pageBounds = newValue[key]
            }
        }
    }

    private func loadedRawBounds(_ sessionId: String) -> (lo: UInt64, hi: UInt64)? {
        historyPageBounds[sessionId]
    }

    /// Fold one accepted page's raw bounds into the loaded window —
    /// union on merge, replacement on a disjoint/full-replacement page.
    /// Pages whose bounds are absent (old kernels) never widen the
    /// record: they cannot prove anything about coverage.
    private func noteAcceptedPageBounds(sessionId: String,
                                        page: Wire.SessionHistoryResult,
                                        replacing: Bool) {
        guard let first = page.firstMessageId, let last = page.lastMessageId else {
            if replacing { historyPageBounds.removeValue(forKey: sessionId) }
            return
        }
        if replacing {
            historyPageBounds[sessionId] = (min(first, last), max(first, last))
            return
        }
        if let existing = historyPageBounds[sessionId] {
            historyPageBounds[sessionId] = (
                min(existing.lo, first, last), max(existing.hi, first, last))
        } else {
            historyPageBounds[sessionId] = (min(first, last), max(first, last))
        }
    }

    /// One history row's merge identity (desktop `history.ts`): a key
    /// (`m:<messageId>:<occurrence>` / `c:<blockId>`) plus a sort
    /// position so pages order rows without comparing content.
    struct HistItem {
        let key: String
        let sort: Double
        let row: Wire.HistoryRow
    }

    /// Rows of one message share the id — their index within the same
    /// message keeps them ordered and distinct (desktop SCALE=… per-row
    /// index); a compression point sorts just before the next message.
    private func projectRows(_ rows: [Wire.HistoryRow]) -> [HistItem] {
        struct Pending {
            var key: String
            var sort: Double
            var row: Wire.HistoryRow
        }
        var occurrences: [UInt64: Int] = [:]
        var out: [Pending] = []
        for row in rows {
            switch row {
            case let .compressionPoint(blockId, _, _, _):
                out.append(Pending(key: "c:\(blockId)", sort: -1, row: row))
            default:
                guard let id = row.messageId else { continue }
                let index = (occurrences[id] ?? 0)
                occurrences[id] = index + 1
                out.append(Pending(
                    key: "m:\(id):\(index)",
                    sort: Double(id) * 1024 + Double(index),
                    row: row))
            }
        }
        // Compression points take the position of the message that
        // follows them (desktop puts them at the block's sort slot).
        var result: [HistItem] = []
        for (index, pending) in out.enumerated() {
            var sort = pending.sort
            if sort < 0 {
                let next = out[(index + 1)...].first(where: { $0.sort >= 0 })
                sort = (next?.sort ?? (out.last?.sort ?? 0) + 1) - 0.5
            }
            result.append(HistItem(key: pending.key, sort: sort, row: pending.row))
        }
        return result.sorted { $0.sort < $1.sort }
    }

    /// Desktop `mergeHistory`: keyed union, incoming wins, order by sort.
    /// Preview/test support: install history rows through the same keyed
    /// projection `loadNewestHistory` uses. Production never calls this.
    public func installHistoryForPreview(sessionId: String, rows: [Wire.HistoryRow]) {
        historyItems[sessionId] = mergeHistory(historyItems[sessionId] ?? [], projectRows(rows))
        history[sessionId] = rows
    }

    private func mergeHistory(_ existing: [HistItem], _ incoming: [HistItem]) -> [HistItem] {
        var byKey = Dictionary(uniqueKeysWithValues: existing.map { ($0.key, $0) })
        for item in incoming { byKey[item.key] = item }
        return byKey.values.sorted { $0.sort < $1.sort }
    }

    /// T6: a page drops a finished turn's live tail only when it PROVES
    /// coverage — `firstMessageId ≤ range.from` AND `lastMessageId ≥
    /// range.to`. Without `lastMessageId` (an older kernel) no merge
    /// page drops anything; only a full replacement may, conservatively
    /// clearing all tails of that window. Tails without a range are
    /// failure notices — dropped only on connection end or revocation,
    /// never by ordinary pages.
    private func dropCoveredTails(sessionId: String, page: Wire.SessionHistoryResult,
                                  replaced: Bool) {
        guard var engine = engines[sessionId],
              let first = page.firstMessageId else { return }
        for turnId in engine.finishedTurns {
            if let range = engine.finishedRanges[turnId] {
                let covered: Bool
                if let last = page.lastMessageId {
                    covered = first <= range.from && last >= range.to
                } else if replaced {
                    // No bound to prove: the full replacement covers
                    // everything the server has; older kernels lose the
                    // incremental guarantee here (T6).
                    covered = true
                } else {
                    covered = false
                }
                if covered { engine.dropLiveTurn(turnId) }
            }
        }
        engines[sessionId] = engine
    }

    /// Full window replacement: drop tails provably covered by the new
    /// page (`range.to ≤ lastMessageId` or `range.to < firstMessageId`);
    /// without `lastMessageId` all tails clear — they can never hang
    /// forever (T6).
    private func replaceTails(sessionId: String, page: Wire.SessionHistoryResult) {
        guard var engine = engines[sessionId] else { return }
        for turnId in engine.finishedTurns {
            guard let range = engine.finishedRanges[turnId] else { continue }
            if let last = page.lastMessageId, let first = page.firstMessageId {
                if range.to <= last || range.to < first {
                    engine.dropLiveTurn(turnId)
                }
            } else {
                engine.dropLiveTurn(turnId)
            }
        }
        engines[sessionId] = engine
    }

    /// The authoritative empty page wipes every tail of the window.
    private func clearAllTails(sessionId: String) {
        guard var engine = engines[sessionId] else { return }
        for turnId in engine.finishedTurns {
            engine.dropLiveTurn(turnId)
        }
        engines[sessionId] = engine
    }

    /// Rows to render: history rows, then live items whose turn hasn't
    /// persisted yet, then the in-flight stream — all identity-keyed.
    /// History rows take their MERGE key (with the same-message
    /// occurrence index), never the bare message id — two rows of one
    /// message are legal and must not collapse in the list diff.
    /// Same-identity caches may paint before verification ONLY as the
    /// restoring-shell is over and the project's grant verified — T4.
    public func rowsVisible(sessionId: String) -> Bool {
        guard let projectKey = projectOf[sessionId] else {
            // Unknown scope: the catalog has not proven anything yet.
            return false
        }
        return grantVerified.contains(projectKey)
    }

    public func rows(for sessionId: String) -> [ChatRow] {
        guard rowsVisible(sessionId: sessionId) else { return [] }
        var rows = (historyItems[sessionId] ?? []).map {
            ChatRow.history($0.row, key: $0.key)
        }
        if rows.isEmpty, let fallback = history[sessionId] {
            // historyItems is the source of truth; this branch only
            // covers an older snapshot shape where it was not filled.
            rows = fallback.map { ChatRow.history($0, key: $0.stableId) }
        }
        if let engine = engines[sessionId] {
            // The live list is ONE first-appearance ordered list: message
            // deltas occupy their arrival position among durable rows and
            // completions update in place — tools never bunch before
            // thinking, and completed rows never move (plan §4).
            rows += engine.durable.map(ChatRow.live)
        }
        return rows
    }

    // MARK: terminal-state local alerts (unconfigured APNs only)

    /// The delivery seam of local alerts. Production posts a real
    /// UNUserNotificationCenter request (app target installs it);
    /// tests inject a recording sink. The closure receives the
    /// stable id, the generic body and the opaque locator ids —
    /// never user or model content.
    public var localAlertSink: ((String, String, String, String) -> Void)?

    // MARK: notify/event — the daemon's live foreground channel

    /// Handles one live terminal notice (protocol v7, errata round 2).
    /// The DAEMON already decided routing per device: an event only
    /// arrives here when no APNs push is carrying this notice for this
    /// device (unconfigured/unavailable/registration missing) — so
    /// every arrival is displayed exactly once, deduped by the shared
    /// notice id. This is a FOREGROUND surface: it rides the app's own
    /// websocket and cannot deliver anything while the app is suspended
    /// (only APNs can) — the UI copy says so explicitly.
    private func handleNotifyEvent(_ notice: Wire.Notice) {
        guard seenNoticeIds.insert(notice.id).inserted else { return }
        // Only while the system allows local alerts at all: a denied
        // permission must produce nothing (the settings row reports it).
        guard notificationPermission == "authorized"
            || notificationPermission == "provisional"
            || notificationPermission == "ephemeral" else { return }
        let body: String
        switch notice.kind {
        case "turnCompleted": body = "一个会话的工作已完成"
        case "turnStopped": body = "一个会话的工作已被停止"
        case "turnFailed": body = "一个会话的工作失败"
        case "turnRefused": body = "一个会话被模型拒绝"
        case "turnFatal": body = "一个会话遇到不可恢复的错误"
        case "workerRunCompleted": body = "一个委派任务已完成"
        case "workerRunFailed": body = "一个委派任务失败"
        case "workerRunNeedsReview": body = "一个委派任务需要检查"
        case "inputRequested": body = "一个 worker 需要你的输入或批准"
        case "recovered": body = "一个会话从异常退出中恢复（非实时事件）"
        default: body = "一个会话的工作已结束"
        }
        // Foreground-only surface: in the background nothing is
        // presented locally — a registered device has its APNs banner,
        // and the deterministic-failure fallback deliberately reaches
        // only the foreground (v3 product decision). The notice id is
        // still marked seen: reconnecting must never replay it into a
        // foreground surface later either — the daemon sent it once.
        guard !sceneInBackground else { return }
        localAlertSink?(notice.id, body, notice.projectKey, notice.sessionId)
    }

    /// Notice ids already surfaced — dedupe across reconnects: the
    /// daemon never replays, but a token-refresh re-registration or a
    /// reconnect boundary must never double a banner. Published (and
    /// internal) so tests can await a notice's CONSUMPTION causally:
    /// the id is marked before any presentation decision, even for a
    /// notice the permission or the scene state suppresses.
    @Published internal private(set) var seenNoticeIds: Set<String> = []

    // MARK: notification intake

    // MARK: catalog/changed targeted reconciliation

    /// Coalesced notification facts. Sessions are keyed by id so repeated
    /// change notices collapse before any RPC is issued; project-only keys
    /// remain separate because they carry no session shape on the wire.
    private var catalogChangedPending = false
    private var catalogChangedTask: Task<Void, Never>?
    private var catalogChangedOwner: ObjectIdentifier?
    private var hiddenSessionFailedIds = Set<String>()
    private var hiddenSessionRetryTokens: [String: UUID] = [:]
    private var hiddenSessionErrorProjects: [String: String] = [:]

    private func enqueueCatalogChanged(_ change: Wire.CatalogChanged,
                                       client: any ServerConnection) {
        let owner = ObjectIdentifier(client)
        catalogChangedPending = true
        guard catalogChangedOwner == owner,
              catalogChangedTask != nil else {
            catalogChangedTask?.cancel()
            catalogChangedOwner = owner
            catalogChangedTask = Task { [self] in
                await drainCatalogChanged(client: client)
            }
            return
        }
    }

    /// One active reconciliation and at most one coalesced trailing batch;
    /// every batch, including an empty one, re-reads live catalog truth.
    private func drainCatalogChanged(client: any ServerConnection) async {
        while self.client === client {
            if Task.isCancelled { return }
            guard catalogChangedPending else { break }
            catalogChangedPending = false
            await refreshCatalog(client, mode: .notification)
            guard self.client === client else { return }
        }
        if catalogChangedOwner == ObjectIdentifier(client) {
            catalogChangedTask = nil
            catalogChangedOwner = nil
        }
    }

    private func catalogSubscriptionActive(_ sessionId: String) -> Bool {
        guard let sub = subs[sessionId] else { return false }
        return !sub.owners.isEmpty
    }


    /// The visible-project notification read: rows:0 is deliberately a
    /// membership check, never a full catalog body fanout. Acceptance is
    /// scoped to the same connection, grant, project read generation and
    /// still-visible surface that existed when the request was issued.
    private func readCatalogMembershipWindow(
        projectKey: String,
        client: any ServerConnection
    ) async {
        let generation = { _ = ensureProjectDirectoryUnit(projectKey); return projectReadGeneration[projectKey] ?? 0 }()
        let createWatermark = directoryCreateClock
        directoryWindowReadClock += 1
        let windowOrder = directoryWindowReadClock
        do {
            let window = try await client.request(
                method: "session/window",
                params: Wire.SessionWindowParams(projectKey: projectKey, rows: 0),
                as: Wire.SessionWindowResult.self)
            guard self.client === client,
                  grantVerified.contains(projectKey),
                  visibleProjects.contains(projectKey),
                  (projectReadGeneration[projectKey] ?? 0) == generation else { return }
            // Compare membership immediately before accepting this window.
            // A cold window leaves discovery to the warmer full-window read,
            // while an ordered project can recover rows introduced by this
            // accepted window even if it was dispatched before notification.
            let hadOrdering = sessionOrder[projectKey] != nil
            let priorMembership = directoryOrderMembership[projectKey]
                ?? Set(sessionOrder[projectKey] ?? [])
            // The layout application below may clear the currently reported
            // rows. Preserve that demand, and the create serials observed for
            // this dispatch, before membership is advanced.
            let reportedVisible = Set(directoryVisibleRows[projectKey] ?? [])
            let dispatchedCreateSerials = directoryCreateSerials[projectKey] ?? [:]
            applySessionWindow(projectKey: projectKey,
                               ids: window.ids,
                               rows: window.rows,
                               createWatermark: createWatermark,
                               windowOrder: windowOrder)
            if directoryPageFailedProjects[projectKey] == nil,
               !projectWindowErrorProjects.contains(projectKey) {
                projectListErrors.removeValue(forKey: projectKey)
            }
            let order = sessionOrder[projectKey] ?? window.ids
            let fresh = sessionDirectoryFreshIds[projectKey] ?? []
            let failed = directoryRowFailedIds[projectKey] ?? []
            let createRecoveryExcludedIds = createRecoveryExcludedSessionIds(projectKey: projectKey)
            var targets: [String] = []
            var seen = Set<String>()
            for sessionId in order {
                let newlyDiscovered = hadOrdering
                    && !priorMembership.contains(sessionId)
                let wanted = reportedVisible.contains(sessionId)
                    || newlyDiscovered
                    || catalogSubscriptionActive(sessionId)
                let createdAfterDispatch = (dispatchedCreateSerials[sessionId] ?? 0) > createWatermark
                let retryRead = directoryRowReadTasks[sessionId]
                let supersedesExplicitRetry = failed.contains(sessionId)
                    && retryRead?.explicit == true
                    && retryRead?.generation == generation
                    && (retryRead?.readOrder ?? Int.max) < windowOrder
                guard wanted,
                      seen.insert(sessionId).inserted,
                      (!failed.contains(sessionId) || supersedesExplicitRetry),
                      !fresh.contains(sessionId),
                      !createdAfterDispatch,
                      !createRecoveryExcludedIds.contains(sessionId) else { continue }
                targets.append(sessionId)
            }
            // startSessionRowRead batches to the existing 30-id directory
            // contract (below the protocol maximum of 50), dedupes with
            // current point-read tickets and never rereads failed ids.
            var start = 0
            while start < targets.count {
                let end = min(start + 30, targets.count)
                _ = startSessionRowRead(projectKey: projectKey,
                                        requestedIds: Array(targets[start..<end]),
                                        client: client)
                start = end
            }
        } catch {
            guard self.client === client,
                  grantVerified.contains(projectKey),
                  visibleProjects.contains(projectKey),
                  (projectReadGeneration[projectKey] ?? 0) == generation else { return }
            if case KernelError.disconnected = error {
                socketDropped(client)
            } else if directoryPageFailedProjects[projectKey] == nil,
                      !projectWindowErrorProjects.contains(projectKey) {
                // A bounded request timeout is a scoped read failure, not
                // proof that the shared socket is dead. It is recoverable
                // exactly like the other read errors and is fenced by the
                // current grant, visibility and generation.
                projectListErrors[projectKey] =
                    directoryFailureText(title: "会话目录更新失败", error: error)
            }
        }
    }

    private func readHiddenCatalogTargets(
        projectKeys: Set<String>,
        client: any ServerConnection
    ) async {
        var targets: [String: [String]] = [:]
        for (sessionId, sub) in subs where !sub.owners.isEmpty {
            guard !hiddenSessionFailedIds.contains(sessionId),
                  let projectKey = projectOf[sessionId]
                      ?? hiddenSessionErrorProjects[sessionId],
                  projectKeys.contains(projectKey),
                  !visibleProjects.contains(projectKey) else { continue }
            targets[projectKey, default: []].append(sessionId)
        }
        for projectKey in targets.keys.sorted() {
            guard self.client === client else { return }
            guard grantVerified.contains(projectKey) else { continue }
            await readHiddenCatalogSessions(projectKey: projectKey,
                                            sessionIds: targets[projectKey]?.sorted() ?? [],
                                            client: client)
        }
    }

    /// Targeted hidden-chat summary read. It is strictly session/list with
    /// explicit ids, at most 50 per RPC, and never a membership window.
    private func readHiddenCatalogSessions(
        projectKey: String,
        sessionIds: [String],
        client: any ServerConnection
    ) async {
        let createRecoveryExcludedIds = createRecoveryExcludedSessionIds(projectKey: projectKey)
        var unique: [String] = []
        var seen = Set<String>()
        for sessionId in sessionIds
        where seen.insert(sessionId).inserted
            && catalogSubscriptionActive(sessionId)
            && !createRecoveryExcludedIds.contains(sessionId) {
            unique.append(sessionId)
        }
        guard !unique.isEmpty else { return }
        var start = 0
        while start < unique.count {
            let end = min(start + 50, unique.count)
            let batch = Array(unique[start..<end])
            start = end
            let readGeneration = { _ = ensureProjectDirectoryUnit(projectKey); return projectReadGeneration[projectKey] ?? 0 }()
            let writeGeneration = projectWriteGeneration[projectKey] ?? 0
            var leases: [String: UUID] = [:]
            for sessionId in batch {
                leases[sessionId] = subs[sessionId]?.lease
            }
            func baseValid() -> Bool {
                self.client === client
                    && grantVerified.contains(projectKey)
                    && (projectReadGeneration[projectKey] ?? 0) == readGeneration
                    && (projectWriteGeneration[projectKey] ?? 0) == writeGeneration
                    && !visibleProjects.contains(projectKey)
            }
            func rowValid(_ sessionId: String) -> Bool {
                baseValid()
                    && catalogSubscriptionActive(sessionId)
                    && subs[sessionId]?.lease == leases[sessionId]
            }
            guard baseValid() else { return }
            directoryWindowReadClock += 1
            let readOrder = directoryWindowReadClock
            do {
                let rows = try await client.request(
                    method: "session/list",
                    params: Wire.SessionListParams(projectKey: projectKey,
                                                   sessionIds: batch),
                    as: [Wire.SessionSummary].self)
                guard baseValid() else { return }
                // Validate the payload BEFORE consuming anything: rows must
                // be a unique subset of this exact batch. An alien or
                // duplicated id makes omission untrustworthy, so no absence
                // may ever be inferred from such a reply.
                let requested = Set(batch)
                var payloadIds = Set<String>()
                var payloadValid = true
                for row in rows {
                    if !requested.contains(row.id)
                        || !payloadIds.insert(row.id).inserted {
                        payloadValid = false
                        break
                    }
                }
                guard payloadValid else {
                    let text = directoryFailureText(
                        title: "后台会话读取失败",
                        error: NSError(domain: "RuagentMobile.HiddenCatalog",
                                       code: 1,
                                       userInfo: [NSLocalizedDescriptionKey: "invalid session/list payload"]))
                    for sessionId in batch where rowValid(sessionId) {
                        hiddenSessionErrors[sessionId] = text
                        hiddenSessionErrorProjects[sessionId] = projectKey
                        hiddenSessionFailedIds.insert(sessionId)
                    }
                    continue
                }
                // Split the batch: ids that are members of the authoritative
                // directory ordering go through applySessionDirectoryPage so
                // a trustworthy omission installs the resurrection fences
                // and adjusts the order; hidden subscriptions with no
                // directory membership keep the single-id cache path.
                let membership = directoryOrderMembership[projectKey]
                    ?? Set(sessionOrder[projectKey] ?? [])
                var directoryIds: [String] = []
                var cacheIds: [String] = []
                for sessionId in batch where rowValid(sessionId) {
                    if membership.contains(sessionId) {
                        directoryIds.append(sessionId)
                    } else {
                        cacheIds.append(sessionId)
                    }
                }
                if !directoryIds.isEmpty {
                    let directoryIdSet = Set(directoryIds)
                    let validRows = rows.filter {
                        directoryIdSet.contains($0.id) && rowValid($0.id)
                    }
                    // Exactly one authoritative page application per batch:
                    // it owns omission fencing, order adjustment, projection
                    // repair and error resolution for the requested subset.
                    applySessionDirectoryPage(projectKey: projectKey,
                                              requestedIds: directoryIds,
                                              rows: validRows,
                                              bodyOrder: readOrder)
                    for sessionId in directoryIds where rowValid(sessionId) {
                        hiddenSessionErrors.removeValue(forKey: sessionId)
                        hiddenSessionErrorProjects.removeValue(forKey: sessionId)
                        hiddenSessionFailedIds.remove(sessionId)
                    }
                }
                for sessionId in cacheIds {
                    guard rowValid(sessionId) else { continue }
                    hiddenSessionErrors.removeValue(forKey: sessionId)
                    hiddenSessionErrorProjects.removeValue(forKey: sessionId)
                    hiddenSessionFailedIds.remove(sessionId)
                    if let row = rows.first(where: { $0.id == sessionId }) {
                        sessionRowsById[sessionId] = row
                        projectOf[sessionId] = projectKey
                    } else {
                        // The subscription is live and the reply is
                        // trustworthy but carries no row: drop only the
                        // cached summary body. projectOf is kept — this
                        // chat is still owned by the project — and the
                        // transcript cache is never touched.
                        sessionRowsById.removeValue(forKey: sessionId)
                    }
                }
            } catch {
                guard self.client === client else { return }
                // A bounded request timeout is scoped to this read rather
                // than evidence of a dead shared socket. Surface it only if
                // the connection, grant, generations and at least one
                // original still-owned subscription lease remain current.
                guard baseValid(), batch.contains(where: rowValid) else { continue }
                if case KernelError.disconnected = error {
                    socketDropped(client)
                    return
                }
                let text = directoryFailureText(title: "后台会话读取失败", error: error)
                for sessionId in batch where rowValid(sessionId) {
                    hiddenSessionErrors[sessionId] = text
                    hiddenSessionErrorProjects[sessionId] = projectKey
                    hiddenSessionFailedIds.insert(sessionId)
                }
            }
        }
    }

    private func subscribeNotifications(_ client: any ServerConnection) {
        notifyTask?.cancel()
        notifyTask = Task { [weak self] in
            for await note in client.notifications {
                guard let self, self.client === client else { return }
                self.handle(note, client: client)
            }
            await MainActor.run { self?.socketDroppedIfCurrent(client) }
        }
    }

    private func socketDroppedIfCurrent(_ client: any ServerConnection) {
        socketDropped(client)
    }

    /// Cap on buffered pre-snapshot events. A connection forwarding
    /// into `held` forever would grow without bound; past the cap the
    /// buffer is dropped wholesale and every affected session resyncs
    /// from a fresh snapshot (the loss is recovered, never silent).
    private static let heldLimit = 512
    /// Sessions whose held events were dropped by the cap — they must
    /// resync even if their later snapshot installed cleanly.
    private var lostEvents: Set<String> = []

    private func handle(_ note: KernelClient.Notification, client: any ServerConnection) {
        switch note {
        case let .sessionEvent(event):
            // Hold events whose engine isn't installed yet (mid-attach or
            // mid-create) — replayed by release/installSnapshot.
            if attaching[event.sessionId] != nil
                || (creating > 0 && engines[event.sessionId] == nil)
                || (engines[event.sessionId] == nil
                    && viewedSessions.contains(event.sessionId)) {
                if held.count >= Self.heldLimit {
                    lostEvents.formUnion(held.map(\.sessionId))
                    lostEvents.insert(event.sessionId)
                    held.removeAll()
                }
                held.append(event)
            } else if engines[event.sessionId] == nil {
                // Events for a session we never displayed still update
                // the badges; body events are ignored.
                trackBadges(event)
            } else {
                ingestEvent(event)
            }
        case let .notifyEvent(notice):
            handleNotifyEvent(notice)
        case let .lagged(lagged):
            resync(sessionId: lagged.sessionId)
        case let .catalogChanged(change):
            // Catalog notices are facts of their exact project/session
            // scope. Coalesce them and reconcile visible membership or
            // still-subscribed hidden chats without a full catalog pass.
            enqueueCatalogChanged(change, client: client)
        case .other:
            break
        }
    }

    private func trackBadges(_ event: Wire.SessionEventNotification) {
        if event.kind == "turn/started" { runningSessions.insert(event.sessionId) }
        if event.kind == "turn/finished" { runningSessions.remove(event.sessionId) }
    }

    private func ingestEvent(_ event: Wire.SessionEventNotification) {
        guard var engine = engines[event.sessionId] else {
            trackBadges(event)
            return
        }
        // Re-queue of a task: the previous round's entries close so
        // nothing already received is lost (§6 分段，不清除) — but only
        // for an ACCEPTED event: a duplicate redelivery of the same
        // queued (seq already covered) is not a new round and closes
        // nothing. The entries are captured pre-ingest, the close
        // happens post-acceptance.
        var queuedClose: (taskId: String, entries: [Wire.WorkerActivityEntry], truncated: Bool?)?
        if event.kind == "worker/queued",
           let taskId = event.payload?["taskId"]?.string,
           let worker = engine.workers[taskId], !worker.entries.isEmpty {
            queuedClose = (taskId, worker.entries, worker.activityTruncated)
        }
        let outcome = engine.ingest(event)
        engines[event.sessionId] = engine
        switch outcome {
        case .needsResync:
            // The window break bookkeeping lives in wantSnapshot — the
            // single funnel for gap/epoch/lagged resyncs.
            resync(sessionId: event.sessionId)
            return
        case .ignored:
            // Nothing new: a duplicate redelivery is not a fact about
            // the world — it proves nothing twice, and NO side effect
            // may follow it (M2 D3).
            return
        case .accepted:
            break
        }
        if let close = queuedClose {
            archiveClose(sessionId: event.sessionId, taskId: close.taskId,
                         kind: .previousRound, entries: close.entries,
                         truncated: close.truncated)
        }
        trackBadges(event)
        // Lifecycle side effects (cache dirties, detail revisions,
        // trailing reads) fire only for events the engine ACCEPTED as
        // new: a replayed durable event (seq already covered) is not a
        // fact about the world — it proves nothing twice.
        if event.kind == "worker/finished" || event.kind == "worker/failed"
            || event.kind == "worker/queued" || event.kind == "worker/started" {
            // A NEW delegation mid-session must reach the cached
            // worker/list too: delegation cards read profile/createdAtMs
            // from it, so queued joins the lifecycle events that dirty it.
            markWorkersStale(event.sessionId)
            // Detail revision machine (§5 数据与晚回): every lifecycle
            // event of THIS task bumps its revision; only the OPEN task
            // chases its own terminal state with a trailing read.
            if let taskId = event.payload?["taskId"]?.string {
                noteWorkerLifecycle(sessionId: event.sessionId, taskId: taskId,
                                    terminal: event.kind == "worker/finished"
                                        || event.kind == "worker/failed")
                // The lifecycle event updates THIS id alone: one
                // single-id re-read, and only while the card is
                // actually demanded by the visible transcript.
                workerCardsLifecycle(sessionId: event.sessionId, taskId: taskId)
                // The panel window mirrors the same rule: queued inserts
                // the head once, started/terminal refresh in place — never
                // a whole-table re-read (§3).
                workerWindowLifecycle(sessionId: event.sessionId, taskId: taskId,
                                      kind: event.kind)
            }
        }
        if event.kind == "turn/finished" {
            // The turn's messages now exist in history — merge so
            // persisted rows replace the live tail (identity-based).
            // A newest page already in flight CANNOT satisfy this
            // demand: its server-side sample may predate this turn, so
            // the finish routes through the exactly-one trailing read
            // (§4 跟随).
            demandNewestAfterFinish(sessionId: event.sessionId)
        }
        if event.kind == "turn/undone" {
            let ids = event.payload?["messageIds"]
            if let from = ids?["from"]?.number.map(UInt64.init),
               let to = ids?["to"]?.number.map(UInt64.init) {
                undoRewrite(sessionId: event.sessionId, range: (from, to))
            } else {
                undoRewrite(sessionId: event.sessionId, range: nil)
            }
            // Undo invalidates every pending/in-flight ticket and the
            // old occupancy. A still-mounted visible surface gets the
            // same single measurement kick used after a replacement
            // snapshot; only rows still measured then can register.
            workerCardsInvalidate(sessionId: event.sessionId)
            kickWorkerCardsForCurrentSurface(sessionId: event.sessionId)
            // The workers panel pass reconciles membership once (zero-row
            // window) and point-re-reads the visible rows and open tasks;
            // open fullscreen details refetch through their own machine.
            reconcileWorkerWindowMembership(sessionId: event.sessionId)
            refreshOpenWorkerDetails(sessionId: event.sessionId)
        }
    }

    /// seq gap / epoch change / lagged: one fresh-snapshot demand —
    /// the driver replaces the attach even when `actual` is attached
    /// (a lagged forwarder is dead server-side), and a replacement
    /// snapshot marks the window's caches stale (T7).
    private func resync(sessionId: String) {
        wantSnapshot(sessionId: sessionId)
    }

    // MARK: the phone's commands

    private func draftKey(_ sessionId: String) -> DraftKey? {
        guard let projectKey = projectOf[sessionId] else { return nil }
        return DraftKey(serverHost: serverHost,
                        deviceId: device?.deviceId ?? "",
                        projectKey: projectKey, sessionId: sessionId)
    }

    /// A user action whose scope is not yet known MUST NOT silently
    /// vanish: after a reconnect/adopt the catalog rebuilds
    /// asynchronously, so projectOf can be empty while the session
    /// already exists server-side. One bounded refresh resolves it;
    /// if the scope is still unknown the error is explicit — never a
    /// silent no-op that leaves the running turn untouched.
    private func resolveDraftKey(_ sessionId: String,
                                 client: any ServerConnection) async -> DraftKey? {
        if let key = draftKey(sessionId) { return key }
        await refreshCatalog(client)
        guard self.client === client else { return nil }
        return draftKey(sessionId)
    }

    /// Send a turn. The pending record lands BEFORE the request so a
    /// kill mid-flight still shows 结果未知; the record carries the sent
    /// text for verify + resend. `keepDraft` = resend path: don't touch
    /// the user's edit buffer. `reusing` reissues a stored op record
    /// instead of registering a new one.
    ///
    /// The ORIGINAL text is sent verbatim — whitespace is only trimmed
    /// for the emptiness check, never rewritten on the wire.
    public func send(sessionId: String, text: String,
                     keepDraft: Bool = false,
                     reusing existing: PendingOp? = nil) async {
        guard let client else { return }
        guard !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else { return }
        guard let key = await resolveDraftKey(sessionId, client: client) else {
            opErrors[sessionId] = "会话项目未知，消息未发送"
            return
        }
        // Backstop against rapid double submission of the SAME text:
        // an identical pending turnStart (in flight or unknown) must
        // not be re-issued as a new op — the duplicate decision belongs
        // to the user (confirm-resend of the stored op). Different
        // text always goes through as a new message.
        if existing == nil,
           let current = drafts.load(key),
           current.pending.contains(where: {
               $0.kind == .turnStart && $0.text == text
           }) {
            return
        }
        let op = existing ?? drafts.markPending(
            key, PendingOp(kind: .turnStart, text: text))
        inFlight.insert(op.id)
        defer { inFlight.remove(op.id) }
        refreshUnknown(from: key)
        do {
            _ = try await client.request(
                method: "turn/start",
                params: Wire.TurnStartParams(sessionId: sessionId, text: text),
                as: Wire.TurnStartResult.self)
            guard self.client === client else { return }
            drafts.clearPending(key, opId: op.id)
            // Clear the compose text only if it still equals the sent
            // payload — a new draft typed mid-flight stays, and the
            // updateText path keeps other ops' pending records intact.
            if !keepDraft, drafts.load(key)?.text == text {
                drafts.updateText(key, text: "")
            }
            refreshUnknown(from: key)
        } catch let KernelError.rpc(_, message, data) {
            // A definite server answer — the op was NOT admitted (or the
            // server proved it): the record drops either way. Epoch
            // first: a superseded client never touches the new UI.
            guard self.client === client else { return }
            drafts.clearPending(key, opId: op.id)
            refreshUnknown(from: key)
            opErrors[sessionId] = data?.code.rawValue == "TURN_RUNNING"
                ? "该会话已有回合在运行" : message
        } catch {
            // disconnected AND every non-rpc failure (bad/missing reply,
            // decode failure): the server outcome is UNKNOWN — the
            // record persists as 结果未知 (§8.3). Clearing it here would
            // claim a failure the client never proved.
        }
    }

    /// Targeted stop: `turnId` from the live engine (snapshot+events) —
    /// or an explicit id for a pending resend.
    public func stop(sessionId: String, turnId: String? = nil,
                     reusing existing: PendingOp? = nil) async {
        guard let client else { return }
        guard let target = turnId ?? engines[sessionId]?.activeTurnId else {
            opErrors[sessionId] = "当前没有运行中的回合"
            return
        }
        guard let key = await resolveDraftKey(sessionId, client: client) else {
            opErrors[sessionId] = "会话项目未知，停止未发送"
            return
        }
        let op = existing ?? drafts.markPending(
            key, PendingOp(kind: .turnStop, targetId: target))
        inFlight.insert(op.id)
        defer { inFlight.remove(op.id) }
        refreshUnknown(from: key)
        do {
            _ = try await client.request(
                method: "turn/stop",
                params: JSONValue(encoding: Wire.TurnStopParams(
                    sessionId: sessionId, target: .turn(target))))
            guard self.client === client else { return }
            drafts.clearPending(key, opId: op.id)
            refreshUnknown(from: key)
        } catch let KernelError.rpc(_, message, data) {
            // Definite server answer (incl. TURN_MISMATCH — the target
            // is not what the user aimed at anymore). Guard the epoch:
            // a stale client must not stamp the NEW connection's UI.
            guard self.client === client else { return }
            drafts.clearPending(key, opId: op.id)
            refreshUnknown(from: key)
            opErrors[sessionId] = data?.code.rawValue == "TURN_MISMATCH"
                ? "停止目标已变化，回合可能已结束" : message
        } catch {
            // disconnected/bad reply: unknown — record persists.
        }
    }

    /// Answer a worker question — `worker/answer{sessionId, address,
    /// requestId, answer}`; the composite key (taskId+generation+
    /// requestId) picks the address.
    public func answerWorker(sessionId: String, key questionKey: Wire.QuestionKey,
                             answer: Wire.WorkerAnswer,
                             reusing existing: PendingOp? = nil) async {
        guard let client else { return }
        guard let address = engines[sessionId]?.questionAddresses[questionKey]
                ?? (questionKey.generation.isEmpty ? nil : questionKey.addressIfSelf) else {
            opErrors[sessionId] = "提问已失效"
            return
        }
        guard let draft = await resolveDraftKey(sessionId, client: client) else {
            opErrors[sessionId] = "会话项目未知，回答未发送"
            return
        }
        let op = existing ?? drafts.markPending(
            draft,
            PendingOp(
                kind: .workerAnswer,
                targetId: questionKey.storageId,
                payload: try? JSONValue(encoding: answer)))
        inFlight.insert(op.id)
        defer { inFlight.remove(op.id) }
        refreshUnknown(from: draft)
        do {
            _ = try await client.request(
                method: "worker/answer",
                params: JSONValue(encoding: Wire.WorkerAnswerParams(
                    sessionId: sessionId, address: address,
                    requestId: questionKey.requestId, answer: answer)))
            guard self.client === client else { return }
            drafts.clearPending(draft, opId: op.id)
            refreshUnknown(from: draft)
        } catch let KernelError.rpc(_, message, _) {
            // Definite server answer (question gone, generation
            // changed): the record drops, the message says why.
            guard self.client === client else { return }
            drafts.clearPending(draft, opId: op.id)
            refreshUnknown(from: draft)
            opErrors[sessionId] = message
        } catch {
            // disconnected/bad reply: unknown — record persists.
        }
    }

    /// Draft compose text (persisted on every edit, pending preserved).
    public func draft(for sessionId: String) -> Draft? {
        draftKey(sessionId).flatMap { drafts.load($0) }
    }

    /// The pending-create draft for a project (first prompt + record).
    public func createDraft(for projectKey: String) -> Draft? {
        drafts.load(createDraftKey(projectKey))
    }

    public func saveDraft(sessionId: String, text: String) {
        guard let key = draftKey(sessionId) else { return }
        drafts.updateText(key, text: text)
    }

    @discardableResult
    public func saveDraft(sessionId: String, text: String, lease: ChatViewLease) -> Bool {
        guard isCurrentChatViewLease(sessionId: sessionId, lease: lease) else { return false }
        saveDraft(sessionId: sessionId, text: text)
        return true
    }

    @discardableResult
    public func saveDraftAndEndChatViewLease(sessionId: String, text: String, lease: ChatViewLease) -> Bool {
        guard isCurrentChatViewLease(sessionId: sessionId, lease: lease) else { return false }
        saveDraft(sessionId: sessionId, text: text)
        lease.released = true
        return true
    }

    public func saveCreateDraft(projectKey: String, text: String) {
        drafts.updateText(createDraftKey(projectKey), text: text)
    }

    // MARK: current-session model switch (iphone-brand-and-model-1127)

    /// `model/list` of the CURRENT hosted session — bounded read, always
    /// freshly fetched (never a cached/stale list: the current marker
    /// must reflect the live identity). Epoch-guarded: a reply of a
    /// dead connection is void.
    public func modelList(sessionId: String) async throws -> [Wire.ModelOption] {
        guard let client else { throw KernelError.disconnected }
        guard rowsVisible(sessionId: sessionId) else {
            throw KernelError.rpc(code: -32000, message: "授权未核验", data: nil)
        }
        let epoch = connEpoch
        let options = try await client.request(
            method: "model/list",
            params: Wire.SessionIdParams(sessionId: sessionId),
            as: [Wire.ModelOption].self)
        guard epoch == connEpoch, self.client === client else {
            throw KernelError.disconnected
        }
        return options
    }

    /// `model/switch` — a WRITE: no client deadline, never auto-resent.
    /// The reply reaching us after a connection switch is VOID (the
    /// outcome is already the server's fact either way; the UI recovers
    /// truth from `model/changed` / the next snapshot — it never
    /// optimistically applies this reply). Returns the confirmed
    /// identity; throws the server's business errors verbatim (busy
    /// TURN_RUNNING, CONFIRMATION_REQUIRED with impact counts,
    /// NotAuthorized for a daemon that does not open the surface).
    public func modelSwitch(sessionId: String, providerId: String,
                            modelId: String, confirmed: Bool) async throws -> Wire.ModelIdentity {
        guard let client else { throw KernelError.disconnected }
        // Not just "any connected socket": the write may only leave
        // for a session whose project grant verified on THIS
        // connection — a dropped/unverified session cannot be switched
        // through a barely-alive connection.
        guard rowsVisible(sessionId: sessionId) else {
            throw KernelError.rpc(code: -32000, message: "授权未核验", data: nil)
        }
        let epoch = connEpoch
        let result = try await client.request(
            method: "model/switch",
            params: Wire.ModelSwitchParams(
                sessionId: sessionId, providerId: providerId,
                modelId: modelId, confirmed: confirmed),
            as: Wire.ModelChangeResult.self)
        // The reply is validated, not applied: even a stale reply can
        // only CONFIRM what the server already decided, and the visible
        // label follows the durable event/snapshot. Returning it to a
        // live sheet of the same session is safe; cross-connection the
        // sheet itself is voided by its own epoch/identity checks.
        guard epoch == connEpoch, self.client === client else {
            throw KernelError.disconnected
        }
        return result.identity
    }

    /// `model/setEffort` — same write discipline as modelSwitch
    /// (iphone-effort-1127): grant gate, no client deadline, never
    /// auto-resent, epoch-guarded, late replies void. The label
    /// converges via the durable model/changed — never optimistically.
    public func modelSetEffort(sessionId: String,
                               effort: String?) async throws -> Wire.ModelIdentity {
        guard let client else { throw KernelError.disconnected }
        guard rowsVisible(sessionId: sessionId) else {
            throw KernelError.rpc(code: -32000, message: "授权未核验", data: nil)
        }
        let epoch = connEpoch
        let result = try await client.request(
            method: "model/setEffort",
            params: Wire.ModelSetEffortParams(sessionId: sessionId, effort: effort),
            as: Wire.ModelChangeResult.self)
        guard epoch == connEpoch, self.client === client else {
            throw KernelError.disconnected
        }
        return result.identity
    }

    // MARK: worker fullscreen detail (iphone-loading-design-20261203 §5/§6)

    /// In-flight fullscreen `worker/get` per `sessionId/taskId`: the
    /// NON-REUSABLE nonce the request was dispatched with plus the
    /// revision captured at dispatch. Cleared wherever panel request
    /// tokens are cleared — a reply of a pre-revocation/pre-drop
    /// request can never land (§5/§1 撤权).
    var workerDetailRevisionsInFlight: [String: (nonce: UUID, revision: UInt64)] = [:]
    /// Tasks whose fullscreen overlay is currently OPEN (the trailing
    /// read chases terminal events only for these — §5: 只有打开中的
    /// 任务遇到自己的终态才追读). Keys are sessionId, values taskIds.
    var openWorkerTasks: [String: Set<String>] = [:]
    /// Per-(session, task, tab) reading memory: stable block anchors
    /// and the activity follow state. Not published — writes never
    /// re-render; readers are the pages themselves at mount time.
    var workerPageMemoryStore: [String: WorkerPageMemory] = [:]
    /// Live worker-activity stream identities: allocated once when a
    /// task's stream opens, retired when it closes into the archive —
    /// which stamps the SAME id onto the segment, so rows never change
    /// identity across the boundary.
    private var workerLiveStreamIds: [String: Int] = [:]
    private var nextWorkerStreamId = 1

    private static func workerDetailKey(_ sessionId: String, _ taskId: String) -> String {
        sessionId + "/" + taskId
    }

    /// ChatView fullscreen lifecycle hooks — the single funnel through
    /// which "open" is known to the model (opening also runs the detail
    /// logic; closing only drops the visibility mark, never the data).
    public func workerFullscreenOpened(sessionId: String, taskId: String,
                                       statusHint: String? = nil) {
        var tasks = openWorkerTasks[sessionId] ?? []
        tasks.insert(taskId)
        openWorkerTasks[sessionId] = tasks
        openWorkerDetail(sessionId: sessionId, taskId: taskId, statusHint: statusHint)
    }

    public func workerFullscreenClosed(sessionId: String, taskId: String) {
        openWorkerTasks[sessionId]?.remove(taskId)
    }

    /// Open of a task's fullscreen: create the entry and run the
    /// initial pick ONLY from evidence already at hand — the caller's
    /// row status first (entry cards and rows know what they render),
    /// the live engine second. Nothing known stays UNSET: the first
    /// successful detail read performs the pick then. A manual user
    /// choice is never overridden by either path.
    public func openWorkerDetail(sessionId: String, taskId: String,
                                 statusHint: String? = nil) {
        var entry = workerDetails[sessionId]?[taskId] ?? WorkerDetailEntry()
        if entry.tabSelection == .unset {
            let status = statusHint
                ?? engines[sessionId].flatMap { engine in
                    engine.workers[taskId].map {
                        WorkerFullscreenOverlay.phaseText(
                            $0.phase, waiting: engine.waitingForInput(taskId))
                    }
                }
                ?? entry.data?.detail.summary?.status
            let hasQuestion = engines[sessionId]?.questionOrder.contains { $0.taskId == taskId } ?? false
            if let pick = WorkerDetailLogic.initialTab(
                hasPendingQuestion: hasQuestion, status: status) {
                entry.tabSelection = .auto(pick)
            }
        }
        upsertWorkerDetail(sessionId: sessionId, taskId: taskId, entry)
        Task { await fetchWorkerDetail(sessionId: sessionId, taskId: taskId) }
    }

    /// Tab switch: pure local state, zero RPC. The choice is MANUAL
    /// from here on — neither lifecycle events nor late detail reads
    /// re-pick the page. Opening the result page consumes its unread
    /// badge.
    public func selectWorkerTab(sessionId: String, taskId: String, tab: WorkerDetailTab) {
        var entry = workerDetails[sessionId]?[taskId] ?? WorkerDetailEntry()
        entry.tabSelection = .manual(tab)
        if tab == .result { entry.resultUnread = false }
        upsertWorkerDetail(sessionId: sessionId, taskId: taskId, entry)
    }

    /// Reading memory of one page (mount-time restore input).
    public func workerPageMemory(sessionId: String, taskId: String,
                                 tab: WorkerDetailTab) -> WorkerPageMemory? {
        workerPageMemoryStore["\(sessionId)/\(taskId)/\(tab.rawValue)"]
    }

    /// Page-leave capture: the stable block anchor plus the follow
    /// state. Called when the page switches away or the overlay closes
    /// — never on every scroll frame.
    public func saveWorkerPageMemory(sessionId: String, taskId: String,
                                     tab: WorkerDetailTab, memory: WorkerPageMemory) {
        workerPageMemoryStore["\(sessionId)/\(taskId)/\(tab.rawValue)"] = memory
    }

    private func upsertWorkerDetail(sessionId: String, taskId: String, _ entry: WorkerDetailEntry) {
        var entries = workerDetails[sessionId] ?? [:]
        entries[taskId] = entry
        workerDetails[sessionId] = entries
    }

    /// Lifecycle of one task, observed from the event funnel AFTER the
    /// event was accepted: bump the revision so any in-flight reply
    /// knows it is behind; a terminal event is an observed terminal
    /// fact (permanent). Only the OPEN task chases its own terminal
    /// state with a trailing read — and it always does, cached detail
    /// or not. Closing the overlay or switching to another task stops
    /// the chase: nothing here is triggered for a closed task.
    func noteWorkerLifecycle(sessionId: String, taskId: String, terminal: Bool) {
        guard var entry = workerDetails[sessionId]?[taskId] else { return }
        entry.revision += 1
        if terminal {
            entry.observedTerminal = true
            if entry.tab != .result { entry.resultUnread = true }
        }
        upsertWorkerDetail(sessionId: sessionId, taskId: taskId, entry)
        if terminal, openWorkerTasks[sessionId]?.contains(taskId) == true {
            Task { await fetchWorkerDetail(sessionId: sessionId, taskId: taskId) }
        }
    }

    /// Grant state of this session's project on the CURRENT connection:
    /// the dispatch-time authorization input for fullscreen detail
    /// reads — identical in kind to the panels' rowsVisible gate.
    private func workerDetailAuthorized(sessionId: String) -> Bool {
        guard let projectKey = projectOf[sessionId] else { return false }
        return grantVerified.contains(projectKey)
    }

    /// The revision-guarded `worker/get` machine. Single-flight per
    /// task; a reply whose captured revision no longer matches is SAVED
    /// but marked stale, followed by exactly one trailing read per
    /// observed divergence — the loop ends when a reply matches its
    /// dispatch revision (or an error stops it), never at an arbitrary
    /// count: each additional round is proof of a real interleaving
    /// event, and events are finite facts. Dispatch, success and
    /// failure all verify the CURRENT client, the project's grant on
    /// this connection and the non-reusable nonce — a reply composed
    /// before a revocation or a connection switch can never write back,
    /// even after a re-grant mints a same-shaped new entry.
    public func fetchWorkerDetail(sessionId: String, taskId: String) async {
        guard let client else { return }
        let key = Self.workerDetailKey(sessionId, taskId)
        if workerDetailRevisionsInFlight[key] != nil { return }
        // Dispatch authorization: no verified grant on the current
        // connection, no read — the error is honest, the retry is the
        // next open/refresh after verification lands.
        guard workerDetailAuthorized(sessionId: sessionId) else {
            var entry = workerDetails[sessionId]?[taskId] ?? WorkerDetailEntry()
            entry.loading = false
            entry.error = "项目授权尚未核验，未读取"
            upsertWorkerDetail(sessionId: sessionId, taskId: taskId, entry)
            return
        }
        // Cache-fresh reads cost nothing: an unstale detail re-opens
        // with zero RPCs.
        let existing = workerDetails[sessionId]?[taskId]
        if let existing, existing.data != nil, !existing.stale, !existing.loading,
           existing.installedRevision == existing.revision {
            return
        }
        var entry = workerDetails[sessionId]?[taskId] ?? WorkerDetailEntry()
        while true {
            let capturedRevision = entry.revision
            entry.loading = true
            upsertWorkerDetail(sessionId: sessionId, taskId: taskId, entry)
            let nonce = UUID()
            workerDetailRevisionsInFlight[key] = (nonce, capturedRevision)
            do {
                let value = try await client.request(
                    method: "worker/get",
                    params: JSONValue.object([
                        "sessionId": .string(sessionId),
                        "taskId": .string(taskId)
                    ]))
                // Success authorization: current client + nonce + the
                // grant must still hold — all three, always.
                guard self.client === client,
                      workerDetailRevisionsInFlight[key]?.nonce == nonce,
                      workerDetailAuthorized(sessionId: sessionId)
                else { return }
                workerDetailRevisionsInFlight.removeValue(forKey: key)
                var current = workerDetails[sessionId]?[taskId] ?? WorkerDetailEntry()
                current.loading = false
                // A non-terminal reply never covers an observed terminal
                // fact — including the first-running reply composed
                // before the finish event but landing after it.
                let installed = current.install(reply: value)
                if installed {
                    current.installedRevision = capturedRevision
                    // First successful read with no user choice yet:
                    // the initial pick happens HERE for tasks whose
                    // status was unknown at open (historical rows).
                    if current.tabSelection == .unset,
                       let status = current.data?.detail.summary?.status {
                        let hasQuestion = engines[sessionId]?.questionOrder
                            .contains { $0.taskId == taskId } ?? false
                        if let pick = WorkerDetailLogic.initialTab(
                            hasPendingQuestion: hasQuestion, status: status) {
                            current.tabSelection = .auto(pick)
                        }
                    }
                }
                if current.revision != capturedRevision {
                    // 回包时 revision 已变: save the data, mark stale,
                    // exactly one trailing read per divergence — and
                    // only while the task's overlay is still OPEN. A
                    // close mid-flight ends the machine here: the next
                    // open refetches through the same revision logic.
                    current.stale = true
                    entry = current
                    upsertWorkerDetail(sessionId: sessionId, taskId: taskId, current)
                    guard openWorkerTasks[sessionId]?.contains(taskId) == true
                    else { return }
                    continue
                }
                current.stale = false
                upsertWorkerDetail(sessionId: sessionId, taskId: taskId, current)
                return
            } catch {
                // Failure authorization: same triple check — a failure
                // of a dead connection/revoked grant writes nothing.
                guard self.client === client,
                      workerDetailRevisionsInFlight[key]?.nonce == nonce,
                      workerDetailAuthorized(sessionId: sessionId)
                else { return }
                workerDetailRevisionsInFlight.removeValue(forKey: key)
                var current = workerDetails[sessionId]?[taskId] ?? WorkerDetailEntry()
                current.loading = false
                // Errors never auto-retry; cached data keeps rendering
                // beside the honest error.
                current.error = error.localizedDescription
                upsertWorkerDetail(sessionId: sessionId, taskId: taskId, current)
                return
            }
        }
    }

    /// A verified grant (or a fresh attach) just landed for this
    /// session: details of OPEN tasks refetch once — entries blocked
    /// at the authorization gate converge without the user re-opening.
    func refreshOpenWorkerDetails(sessionId: String) {
        guard let tasks = openWorkerTasks[sessionId] else { return }
        for taskId in tasks {
            Task { await fetchWorkerDetail(sessionId: sessionId, taskId: taskId) }
        }
    }

    /// Void in-flight detail reads and unstick their loading flags —
    /// connection replacement and drop paths. The entries keep their
    /// last data; the next visible refresh refetches.
    func voidWorkerDetailRequests() {
        let keys = workerDetailRevisionsInFlight.keys
        workerDetailRevisionsInFlight = [:]
        for composite in keys {
            let parts = composite.split(separator: "/", maxSplits: 1)
            guard parts.count == 2 else { continue }
            let sessionId = String(parts[0]), taskId = String(parts[1])
            guard var entry = workerDetails[sessionId]?[taskId] else { continue }
            entry.loading = false
            upsertWorkerDetail(sessionId: sessionId, taskId: taskId, entry)
        }
    }

    /// The open stream's identity for one task: allocated on first
    /// ask, stable until the stream closes. Deterministic per stream,
    /// never per render.
    public func workerStreamId(sessionId: String, taskId: String) -> Int {
        let key = Self.workerDetailKey(sessionId, taskId)
        if let existing = workerLiveStreamIds[key] { return existing }
        let allocated = nextWorkerStreamId
        nextWorkerStreamId += 1
        workerLiveStreamIds[key] = allocated
        return allocated
    }

    // MARK: worker activity lookback (iphone-loading-remaining-20261208 §4)

    /// 按需回看 §6 的手机端状态与调度。只在用户显式触发（上翻意图或
    /// 按钮）时请求；首次进入活动页、切页签、布局变化都是 0 次
    /// `worker/activity` RPC。合并规则与请求决策的纯机器在
    /// `WorkerActivityLookback.swift` —— 这里只做连接身份、授权、
    /// 单飞和生命周期清除。

    /// Per-(session, task) lookback state, published so the activity
    /// page re-renders on every accepted page, error and in-flight
    /// transition.
    public struct WorkerLookbackState: Sendable {
        /// The pure merge machine (derived generation, lines, interval,
        /// end facts).
        public var merger = WorkerActivityMerger()
        /// The projected entries of the current merge — recomputed
        /// atomically with every accepted page; empty while
        /// unestablished or when nothing displayable exists. **The
        /// merger and the entries only ever move together**: pages are
        /// merged and projected on a temporary copy and committed in
        /// one write, so a projection violation or a malformed new
        /// generation can never poison what was already read.
        public var entries: [WorkerLookbackEntry] = []
        /// The determinate read error currently displayed (RPC
        /// business error, malformed page, projection violation). The
        /// merged content survives beside it; only the explicit 重试
        /// clears it — never an automatic retry.
        public var error: String?
        /// The direction of the failed read — retry re-issues the
        /// natural next request of that direction.
        public var failedDirection: WorkerLookbackDirection?
        /// Whether retrying the failed direction verbatim is hopeless
        /// and the retry must restart from the current end instead:
        /// the server's typed INVALID_PARAMS verdict (the rebuilt
        /// generation's `before` can never page again), a malformed
        /// page, a projection violation, or a stalled tail-fill chain —
        /// re-reading the same corrupt bytes would only reproduce the
        /// same error.
        public var failureNeedsFreshTail = false
        /// The in-flight request, if any: the non-reusable nonce it was
        /// dispatched with, its before/direction, its requestSeq, the
        /// project's write-authorization generation and the activity
        /// page's exposure epoch captured at dispatch. Landing verifies
        /// all three still hold — a revocation, a backgrounding or a
        /// leave composed between dispatch and reply kills the reply.
        public var inFlight: (nonce: UUID, before: UInt64?,
                              direction: WorkerLookbackDirection, seq: UInt64,
                              writeGeneration: Int, exposureEpoch: Int)?

        public init() {}
    }

    /// Lookback states keyed sessionId → taskId. Lifecycle follows the
    /// fullscreen detail caches exactly (cleared on revocation and
    /// cross-identity switches; same-identity breaks void only the
    /// in-flight reads).
    @Published public private(set) var workerLookbacks: [String: [String: WorkerLookbackState]] = [:]
    /// The monotonically increasing request-dispatch clock. The merge
    /// machine's generation rule is ordered by DISPATCH, never arrival
    /// — the seq stamped at dispatch is the whole truth.
    private var workerLookbackClock: UInt64 = 0
    /// 活动页独立的曝光代与曝光状态, keyed `sessionId/taskId` —— 与
    /// 聊天的 transcriptSurfaceVisible 无关(复审: 不依赖聊天键是否
    /// 存在)。页面消失、退后台、离开会话、连接作废都推进代并作
    /// 废在途; 落地核对派发时捕获的代, 退后台或离开后的回包绝不
    /// 落地、绝不继续自动尾补。
    private var workerLookbackExposureEpochs: [String: Int] = [:]
    private var workerLookbackExposed: [String: Bool] = [:]
    /// 每个有回看状态的会话归属的项目 —— dropProject 的兜底清理
    /// 按它反查(目录先移除行也不漏)。
    private var workerLookbackProjects: [String: String] = [:]
    /// 最近一次派发的回看请求任务句柄, keyed `sessionId/taskId`
    /// (终审必修 3): 测试可确定性 await 旧请求真正走完模型落地或
    /// 发送前退出 —— 不再依赖「后派发请求的 FIFO」间接推断。句柄
    /// 在任务自身完成时按 nonce 自清; 派发新请求覆盖。只读访问,
    /// 不影响任何生产决策。
    private var workerLookbackTasks: [String: (nonce: UUID, task: Task<Void, Never>)] = [:]

    /// The latest dispatched lookback task of one task, if any. The
    /// handle outlives slot voiding exactly as long as the task itself
    /// — awaiting it is the deterministic completion point of the old
    /// request's model processing.
    public func workerLookbackInFlightTask(sessionId: String, taskId: String) -> Task<Void, Never>? {
        workerLookbackTasks[Self.workerLookbackKey(sessionId, taskId)]?.task
    }
    /// 系统前/后台事实(scenePhase): `.inactive` 与 `.background`
    /// 都算不活跃 —— 派发与落地双重校验, 退后台/调起控制中心
    /// 期间既不发出新请求, 也不让任何回包落地或续尾补。
    private var sceneIsActive = true

    private static func workerLookbackKey(_ sessionId: String, _ taskId: String) -> String {
        sessionId + "/" + taskId
    }

    private func upsertWorkerLookback(sessionId: String, taskId: String,
                                      _ state: WorkerLookbackState) {
        var byTask = workerLookbacks[sessionId] ?? [:]
        byTask[taskId] = state
        workerLookbacks[sessionId] = byTask
    }

    /// The published lookback state of one task (nil = never requested).
    public func workerLookback(sessionId: String, taskId: String) -> WorkerLookbackState? {
        workerLookbacks[sessionId]?[taskId]
    }

    /// Release in-flight lookback slots — occlusion, leaving and
    /// connection breaks (8 日方案 §4 共同约束: 遮挡/离场/断连作废
    /// 不算确定错误, 释放在途位, 重开后照常). Already-merged content
    /// and determinate errors are untouched: a determinate error is
    /// the user's to retry, and it does NOT survive a connection
    /// break as auto-traffic — it survives as text. **Every voiding
    /// also advances the exposure epochs of the affected pages**: the
    /// epoch captured at dispatch no longer matches, so even a reply
    /// that somehow outlives the slot release can neither land nor
    /// continue the tail-fill chain.
    func voidWorkerLookbackInFlights(sessionId: String? = nil) {
        let sessions = sessionId.map { [$0] } ?? Array(workerLookbacks.keys)
        for sid in sessions {
            guard var byTask = workerLookbacks[sid] else { continue }
            var changed = false
            for (taskId, var state) in byTask {
                // 曝光代随每次作废旧进 —— 落地侧按代核对, 即使回包
                // 绕过在途位也绝不落地。曝光状态本身不动: 连接断裂
                // 不作废仍挂着的页面, 重连后用户意图照常可发。
                let key = Self.workerLookbackKey(sid, taskId)
                workerLookbackExposureEpochs[key, default: 0] += 1
                guard state.inFlight != nil else { continue }
                state.inFlight = nil
                byTask[taskId] = state
                changed = true
            }
            if changed { workerLookbacks[sid] = byTask }
        }
    }

    /// 应用退后台 (scenePhase != .active): 活动页曝光无条件结束、
    /// 曝光代推进、在途作废 —— 不依赖任何聊天键或视图回调。
    /// 回前台时仍挂着的页面经自身的 scenePhase 观察重新报告
    /// appeared, 曝光恢复; 已合并内容保留。
    private func workerLookbacksBackgrounded() {
        var keys = Set(workerLookbackExposureEpochs.keys)
        keys.formUnion(workerLookbackExposed.keys)
        for (sessionId, byTask) in workerLookbacks {
            for taskId in byTask.keys {
                keys.insert(Self.workerLookbackKey(sessionId, taskId))
            }
        }
        for key in keys {
            workerLookbackExposed[key] = false
            workerLookbackExposureEpochs[key, default: 0] += 1
        }
        voidWorkerLookbackInFlights()
    }

    /// The activity page appeared (mount or foreground return while
    /// mounted): the page is exposed. The epoch does NOT advance here —
    /// appearing invalidates nothing by itself.
    public func workerActivityPageAppeared(sessionId: String, taskId: String) {
        workerLookbackExposed[Self.workerLookbackKey(sessionId, taskId)] = true
    }

    /// The activity page disappeared (tab switch, overlay close,
    /// occlusion unmount): exposure ends, the epoch advances, and the
    /// in-flight read's slot releases — its reply is dead by nonce,
    /// epoch and slot alike.
    public func workerActivityPageDisappeared(sessionId: String, taskId: String) {
        let key = Self.workerLookbackKey(sessionId, taskId)
        // 代推进幂等: 已经未曝光的页面重复报告离场不再推进代 ——
        // 多余的代推进会误杀在旧曝光下合法派发、尚未落地的在途
        // 回包; 但在途位的释放无条件进行(它不依赖曝光事实)。
        if workerLookbackExposed[key] == true {
            workerLookbackExposureEpochs[key, default: 0] += 1
            workerLookbackExposed[key] = false
        }
        guard var state = workerLookbacks[sessionId]?[taskId],
              state.inFlight != nil else { return }
        state.inFlight = nil
        upsertWorkerLookback(sessionId: sessionId, taskId: taskId, state)
    }

    /// The dispatch environment of the decision machines.
    private func lookbackEnv(_ state: WorkerLookbackState?) -> WorkerLookbackDecisionEnv {
        WorkerLookbackDecisionEnv(
            established: state?.merger.established ?? false,
            lo: state?.merger.lo ?? nil,
            hi: state?.merger.hi ?? nil,
            end: state?.merger.end ?? 0,
            complete: state?.merger.complete ?? false,
            inFlight: state?.inFlight != nil,
            hasError: state?.error != nil)
    }

    /// 用户向更早意图（上翻到顶部或点「查看更早的活动」/「加载更早
    /// 的活动」)。发出 0 或 1 次请求 —— 未读过省略 `before`，已有
    /// 区间 `before: lo`，已读到开头/在途/出错都发 0 次。
    public func userLookbackBackwardIntent(sessionId: String, taskId: String) {
        let state = workerLookbacks[sessionId]?[taskId]
        guard let decision = WorkerLookbackLogic.backwardDecision(
            lookbackEnv(state)) else { return }
        dispatchWorkerActivity(sessionId: sessionId, taskId: taskId,
                               before: decision.before,
                               direction: decision.direction)
    }

    /// 用户点「检查新写入的活动」：发一次省略 `before` 的尾部请求。
    public func userLookbackCheckNewIntent(sessionId: String, taskId: String) {
        let state = workerLookbacks[sessionId]?[taskId]
        guard let decision = WorkerLookbackLogic.checkNewDecision(
            lookbackEnv(state)) else { return }
        dispatchWorkerActivity(sessionId: sessionId, taskId: taskId,
                               before: decision.before,
                               direction: decision.direction)
    }

    /// 用户点「重试」：清除确定错误并按失败方向的自然下一发重读
    /// （INVALID_PARAMS 之后从新的 end 重读 —— 旧 `before` 永远
    /// 无效，盲目重放只会循环报错）。这是唯一清除错误的路径，
    /// 绝不自动重试。
    public func userLookbackRetryIntent(sessionId: String, taskId: String) {
        guard var state = workerLookbacks[sessionId]?[taskId],
              state.error != nil else { return }
        let failedDirection = state.failedDirection ?? .backward
        let needsFreshTail = state.failureNeedsFreshTail
        state.error = nil
        state.failedDirection = nil
        state.failureNeedsFreshTail = false
        upsertWorkerLookback(sessionId: sessionId, taskId: taskId, state)
        let env = lookbackEnv(workerLookbacks[sessionId]?[taskId])
        guard let decision = WorkerLookbackLogic.retryDecision(
            failedDirection: failedDirection,
            needsFreshTail: needsFreshTail, env: env) else { return }
        dispatchWorkerActivity(sessionId: sessionId, taskId: taskId,
                               before: decision.before,
                               direction: decision.direction)
    }

    /// The single dispatch path of every lookback request. Dispatch
    /// authorization mirrors the fullscreen detail reads, plus two
    /// lookback-specific bindings: the project's write-authorization
    /// generation is captured (a revocation re-granted on the SAME
    /// connection still kills the old reply — 复审: 授权代绑定), and
    /// the activity page's own exposure epoch is captured (background,
    /// leaving and page disappearance all advance it — a reply composed
    /// across any of them can neither land nor continue the tail-fill
    /// chain). No exposure, no read: user intents only ever originate
    /// from the visible page, and continuations re-verify at landing.
    private func dispatchWorkerActivity(sessionId: String, taskId: String,
                                        before: UInt64?,
                                        direction: WorkerLookbackDirection) {
        guard let client else { return }
        var state = workerLookbacks[sessionId]?[taskId] ?? WorkerLookbackState()
        guard state.inFlight == nil else { return }
        guard workerDetailAuthorized(sessionId: sessionId) else { return }
        // 系统活跃门(复审 P2): `.inactive`/`.background` 期间不派发
        // —— 即使曝光状态因视图报告滞后仍亮着也不发。
        guard sceneIsActive else { return }
        let key = Self.workerLookbackKey(sessionId, taskId)
        guard workerLookbackExposed[key] == true else { return }
        let writeGeneration = projectOf[sessionId]
            .map { projectWriteGeneration[$0] ?? 0 } ?? 0
        let exposureEpoch = workerLookbackExposureEpochs[key] ?? 0
        workerLookbackClock += 1
        let seq = workerLookbackClock
        let nonce = UUID()
        state.inFlight = (nonce, before, direction, seq,
                          writeGeneration, exposureEpoch)
        upsertWorkerLookback(sessionId: sessionId, taskId: taskId, state)
        // 归属项目登记: dropProject 的兜底清理按它反查。
        if let projectKey = projectOf[sessionId] {
            workerLookbackProjects[sessionId] = projectKey
        }
        let dispatchClient = client
        let dispatched = Task { [self] in
            // 发送前复核 (终审 P2): 这个 Task 与派发方在同一
            // MainActor 回合排队, 若页面消失、退后台或授权在回合
            // 内翻转, 槽位已被清理 —— 传输层一字节都不发。复核
            // 条件与落地同源: 连接身份、在途 nonce、系统活跃、
            // 曝光、授权与授权代。
            let preKey = Self.workerLookbackKey(sessionId, taskId)
            let preWriteGeneration = projectOf[sessionId]
                .map { projectWriteGeneration[$0] ?? 0 } ?? 0
            guard self.client === dispatchClient,
                  workerLookbacks[sessionId]?[taskId]?.inFlight?.nonce == nonce,
                  sceneIsActive,
                  workerLookbackExposed[preKey] == true,
                  workerDetailAuthorized(sessionId: sessionId),
                  preWriteGeneration == writeGeneration
            else {
                if workerLookbackTasks[preKey]?.nonce == nonce {
                    workerLookbackTasks.removeValue(forKey: preKey)
                }
                return
            }
            do {
                let result = try await dispatchClient.workerActivity(
                    sessionId: sessionId, taskId: taskId, before: before)
                landWorkerActivity(sessionId: sessionId, taskId: taskId,
                                   nonce: nonce, client: dispatchClient,
                                   beforeSent: before, direction: direction,
                                   seq: seq, result: .success(result))
            } catch {
                landWorkerActivity(sessionId: sessionId, taskId: taskId,
                                   nonce: nonce, client: dispatchClient,
                                   beforeSent: before, direction: direction,
                                   seq: seq, result: .failure(error))
            }
            // 句柄按 nonce 自清 —— 任务完成是不再需要等待证据的
            // 时刻; 下一次派发会覆盖它。
            if workerLookbackTasks[key]?.nonce == nonce {
                workerLookbackTasks.removeValue(forKey: key)
            }
        }
        workerLookbackTasks[key] = (nonce, dispatched)
    }

    /// The landing funnel. Success authorization: current client +
    /// nonce + the grant still holding + the write-authorization
    /// generation captured at dispatch unchanged + the exposure epoch
    /// captured at dispatch unchanged — a reply composed before a
    /// revocation, re-grant, backgrounding, leave, occlusion or
    /// connection switch can never land (复审: 授权代绑定 + 活动页
    /// 独立曝光代).
    ///
    /// 原子提交 (复审必修 1): 合并与投影全部在临时副本上完成, 任何
    /// 一步抛错 —— 格式非法、行冲突/交叠、换代后的坏新代、投影违
    /// 背 —— 原先的 merger 和 entries 原样保留(未建立的仍保持未
    /// 建立, 不显示任何非法投影), 只记录确定错误; 全部通过才一次
    /// 性提交。点「重试」因此永远不会卡在被坏行污染的合并机里。
    private func landWorkerActivity(
        sessionId: String, taskId: String,
        nonce: UUID, client: any ServerConnection,
        beforeSent: UInt64?, direction: WorkerLookbackDirection,
        seq: UInt64,
        result: Result<Wire.WorkerActivityResult, Error>
    ) {
        guard self.client === client,
              var state = workerLookbacks[sessionId]?[taskId],
              let flight = state.inFlight,
              flight.nonce == nonce,
              workerDetailAuthorized(sessionId: sessionId),
              sceneIsActive
        else { return }
        // 授权代与曝光代复核: 撤权后同连接重授权(write 代已变)或
        // 退后台/离开/离场(曝光代已变)之后的回包整份丢弃, 绝不落地,
        // 也绝不驱动自动尾补。
        let key = Self.workerLookbackKey(sessionId, taskId)
        let writeGeneration = projectOf[sessionId]
            .map { projectWriteGeneration[$0] ?? 0 } ?? 0
        guard flight.writeGeneration == writeGeneration,
              flight.exposureEpoch == (workerLookbackExposureEpochs[key] ?? 0)
        else {
            // 代际复核失败的回包与遮挡作废同义: 不是确定错误, 但在途
            // 位必须释放 —— 否则一个绕过清理路径的失代回包会把单飞
            // 槽位永久卡死。
            state.inFlight = nil
            upsertWorkerLookback(sessionId: sessionId, taskId: taskId, state)
            return
        }
        state.inFlight = nil
        switch result {
        case let .success(page):
            // 原子提交: 一切在临时副本上进行 —— 换代判断、页校验、
            // 行冲突/交叠、区间扩展、来源事实采纳、投影。失败则原
            // merger 与 entries 原样保留。
            let previousHi = state.merger.hi
            var candidate = state.merger
            let outcome: WorkerLookbackMergeOutcome
            let projectedEntries: [WorkerLookbackEntry]
            do {
                outcome = try candidate.merge(
                    page, requestSeq: seq,
                    direction: direction, beforeSent: beforeSent)
                if outcome != .droppedStaleGeneration {
                    projectedEntries = try WorkerLookbackProjection.project(
                        lines: candidate.mergedLines())
                } else {
                    projectedEntries = []
                }
            } catch {
                // 格式非法或投影违背的回包是确定错误: **已读的旧状
                // 态原样保留**(换代的清空只发生在副本上), 记录原错,
                // 不自动重试。
                state.error = error.localizedDescription
                state.failedDirection = direction
                // 重试方向 (复审: 向旧页失败应重读该旧页):
                // - 向旧页失败且原合并机保持有效(`lo > 0` 说明确实
                //   有一段已读的合法区间)时, 重试重读失败的同一段
                //   `before: lo` —— 重读本来合法的尾部只会把错误
                //   吞掉却漏读旧页;
                // - `.tail`/`.fill` 方向失败、未建立的首次读失败、
                //   或合并机已读到文件头时, 重试只能从新 end 展开。
                let mergerValid = state.merger.established
                    && (state.merger.lo ?? 0) > 0
                // 同代合并冲突/交叠 (终审 P1): 冲突对象在暂存页里
                // 时 —— 例如尾页单独合法、暂存后切走, 重开同代重读
                // 返回修正后的字节或行边界变化 —— 保留旧暂存会让
                // 每次重试都撞上同一份坏字节。已读连续区间 [lo, hi)
                // 与 entries 原样保留, 但未并入的暂存页连同行整体
                // 丢弃, 且重试从新尾展开: 冲突的形状已经证明旧游
                // 标语义不再可信。
                var isStagedConflict = false
                if case .conflictingLines = error as? WorkerLookbackMergeRejection {
                    isStagedConflict = true
                } else if case .overlappingLines = error as? WorkerLookbackMergeRejection {
                    isStagedConflict = true
                }
                state.failureNeedsFreshTail = isStagedConflict
                    || !(direction == .backward && mergerValid)
                // 桥接级联投影失败时的止损 (复审: 坏暂存不卡同代
                // 重试): 并入区间的每页都过单页校验, 跨边界违背只
                // 能来自「暂存页级联并入」或「区间两端截断相遇」——
                // 原连续区间保持有效, 但未并入的暂存页连同它们的行
                // 整体丢弃, 同代重试得以重新读回那些范围。合并冲突
                // /交叠同样丢弃暂存 (终审 P1): 冲突的一方就在缓存
                // 里, 而并入区间的行经过单页校验与逐位置核对, 可疑
                // 的只剩暂存。
                if error is WorkerLookbackProjectionError || isStagedConflict {
                    var cleaned = state.merger
                    cleaned.discardStaged()
                    state.merger = cleaned
                }
                upsertWorkerLookback(sessionId: sessionId, taskId: taskId, state)
                return
            }
            if outcome == .droppedStaleGeneration {
                // 过期代的迟到回包: 整份丢弃, 不是错误, 也不续链 ——
                // 尾补决定只能由属于当前代的回包驱动。
                upsertWorkerLookback(sessionId: sessionId, taskId: taskId, state)
                return
            }
            // 一次性提交: 合并机与投影条目永远同进同退。
            state.merger = candidate
            state.entries = projectedEntries
            upsertWorkerLookback(sessionId: sessionId, taskId: taskId, state)
            // 尾补(设计 §6: end 大于 hi 时从 end 往前取到某页 b ≤ hi
            // 为止): 跨 hi 的行按位置去重, 续写正文/改写旧序号的工具
            // 新版本/被 hi 截开的单元其余片全部不重不漏并入。合拢判
            // 定用合并前的 previousHi; 一旦接上而 end 仍大, 缺口是读
            // 取期间的新增长 —— 一律 .freshTail 从最新 end 补, 绝不
            // 错往旧端狂翻 (复审必修 2)。
            guard state.error == nil else { return }
            let generationReplaced = outcome == .merged(generationReplaced: true)
            let continuation = WorkerLookbackLogic.fillContinuation(
                response: page, direction: direction, beforeSent: beforeSent,
                end: state.merger.end, hi: state.merger.hi,
                previousHi: previousHi,
                generationReplaced: generationReplaced)
            switch continuation {
            case .none:
                return
            case let .continue(nextBefore):
                dispatchWorkerActivity(sessionId: sessionId, taskId: taskId,
                                       before: nextBefore, direction: .fill)
            case .freshTail:
                dispatchWorkerActivity(sessionId: sessionId, taskId: taskId,
                                       before: nil, direction: .tail)
            case .stuck:
                // 服务器违背了「合法请求只要没到开头就至少返回一行,
                // 分页总能前进」的契约 —— 续发只会原地循环: 按确定
                // 错误处理, 绝不空转; 重试从新尾恢复。
                var stuck = workerLookbacks[sessionId]?[taskId] ?? state
                stuck.error = "回看分页没有推进，已停止（服务器分页契约被违反）"
                stuck.failedDirection = direction
                stuck.failureNeedsFreshTail = true
                upsertWorkerLookback(sessionId: sessionId, taskId: taskId, stuck)
            }
        case let .failure(error):
            // 断连作废不是确定错误: 连接死亡的清理路径已经或即将
            // 释放在途位, 这里的迟到失败直接丢弃 —— 绝不写成确定
            // 错误 (8 日方案 §4 共同约束)。
            if let kernelError = error as? KernelError,
               case .disconnected = kernelError {
                upsertWorkerLookback(sessionId: sessionId, taskId: taskId, state)
                return
            }
            // 超时与 workerRows 等有界读取一致: 半开连接不可信,
            // 触发 socketDropped 走连接恢复 —— 绝不静默吞掉 (复审
            // 必修 5); 在途位已由恢复路径作废, 这里不写确定错误。
            if let kernelError = error as? KernelError,
               case .timedOut = kernelError {
                socketDropped(client)
                return
            }
            // 确定读取错误: 保留已读回看内容, 保存原错误, 按钮变
            // 「重试」, 不自动重试。INVALID_PARAMS 意味着服务器已
            // 重建派生代, 旧 before 永远无效: 重试只能从新 end 重读。
            state.error = error.localizedDescription
            state.failedDirection = direction
            state.failureNeedsFreshTail =
                (error as? KernelError)?.dataCode == Wire.ErrorCode.invalidParams.rawValue
            upsertWorkerLookback(sessionId: sessionId, taskId: taskId, state)
        }
    }

    /// The lookback section's presentation: notes + button facts,
    /// derived from the pure note machine and the decision inputs.
    public func workerLookbackNotes(sessionId: String, taskId: String) -> [WorkerLookbackNote] {
        guard let state = workerLookbacks[sessionId]?[taskId],
              state.merger.established else { return [] }
        return WorkerLookbackNotes.notes(WorkerLookbackNoteEnv(
            readThrough: state.merger.readThrough,
            complete: state.merger.complete,
            lo: state.merger.lo, hi: state.merger.hi,
            end: state.merger.end,
            sourceMissing: state.merger.sourceMissing,
            neverStarted: state.merger.neverStarted,
            sourceLen: state.merger.sourceLen,
            trailingPartial: state.merger.trailingPartial,
            eventsTruncated: state.merger.eventsTruncated,
            sourceGap: state.merger.sourceGap,
            entryCount: state.entries.count,
            hasError: state.error != nil))
    }

    /// What the lookback section's button row offers, given the
    /// current state. The UI renders exactly these facts — the
    /// decisions themselves live in `WorkerLookbackLogic`.
    public struct WorkerLookbackControls: Equatable, Sendable {
        /// 从未触发过回看。
        public var neverRequested = true
        /// 已建立且 lo > 0 —— 提供「加载更早的活动」。
        public var canLoadEarlier = false
        /// !complete —— 提供「检查新写入的活动」。
        public var canCheckNew = false
        /// complete 但 hi < end —— 终态尾补曾被打断(切页签/退后台
        /// 作废旧在途), 提供「补齐剩余活动」恢复补链。
        public var canResumeGap = false
        /// 有确定错误 —— 提供「重试」。
        public var canRetry = false
        /// 有在途请求。
        public var loading = false
        /// 当前代的已读完事实（complete 且 [0, end) 读完）。
        public var reachedEarliest = false

        public init() {}
    }

    public func workerLookbackControls(sessionId: String, taskId: String) -> WorkerLookbackControls {
        var controls = WorkerLookbackControls()
        guard let state = workerLookbacks[sessionId]?[taskId] else { return controls }
        // 展示口径: 在途期间不提供任何按钮 —— 点了也是单飞闸门
        // 下的 0 次, 不如只画进度; 模型决策本身不依赖这个口径。
        controls.neverRequested = !state.merger.established && state.error == nil
            && state.inFlight == nil
        controls.loading = state.inFlight != nil
        controls.canRetry = state.error != nil && state.inFlight == nil
        if state.merger.established {
            let env = lookbackEnv(state)
            controls.canLoadEarlier = (state.merger.lo ?? 0) > 0
                && !env.inFlight && !env.hasError
            let tailEntry = WorkerLookbackLogic.tailEntryOffered(env)
            controls.canCheckNew = tailEntry == .checkNew && !env.inFlight
            controls.canResumeGap = tailEntry == .resumeGap && !env.inFlight
            controls.reachedEarliest = state.merger.complete
                && state.merger.lo == 0
                && (state.merger.hi ?? 0) >= state.merger.end
        }
        return controls
    }

    /// Close already-received entries into the archive (§6 分段): the
    /// segment inherits the live stream's identity so every row keeps
    /// its `s<id>:<index>` name across the boundary; the live id is
    /// retired — the next round/reconnect allocates a fresh stream.
    func archiveClose(sessionId: String, taskId: String,
                      kind: WorkerActivitySegment.Kind,
                      entries: [Wire.WorkerActivityEntry],
                      truncated: Bool? = nil) {
        let key = Self.workerDetailKey(sessionId, taskId)
        // A stream that never rendered still gets an identity from the
        // SAME counter — never a fallback onto the segment id space,
        // so `s<n>` keys are unique across streams and segments alike.
        let streamId = workerLiveStreamIds.removeValue(forKey: key) ?? {
            let allocated = nextWorkerStreamId
            nextWorkerStreamId += 1
            return allocated
        }()
        var byTask = workerArchives[sessionId] ?? [:]
        var archive = byTask[taskId] ?? WorkerArchive()
        archive.close(kind: kind, entries: entries, truncated: truncated,
                      streamId: streamId)
        byTask[taskId] = archive
        workerArchives[sessionId] = byTask
    }

    /// Harvest one engine's worker entries into the archive before the
    /// engine is discarded: reconnects, leaves and connection drops all
    /// close the open segment rather than losing what was received.
    /// The segment carries the stream's own truncation fact.
    func harvestEngineEntries(_ engine: SyncEngine?, sessionId: String,
                              kind: WorkerActivitySegment.Kind) {
        guard let engine else { return }
        for (taskId, worker) in engine.workers where !worker.entries.isEmpty {
            archiveClose(sessionId: sessionId, taskId: taskId, kind: kind,
                         entries: worker.entries,
                         truncated: worker.activityTruncated)
        }
    }

    private func harvestAllEngineEntries(_ engines: [String: SyncEngine]) {
        for (sessionId, engine) in engines {
            harvestEngineEntries(engine, sessionId: sessionId, kind: .reconnect)
        }
    }

    // MARK: workers panel window (iphone-loading-remaining-20261208 §3)

    /// The Workers panel reads one fixed-ordering pass of the session's
    /// member tasks: entry and pull-to-refresh are ONE `worker/window(rows:30)`
    /// carrying the complete ordered ids and the first rows; continuation
    /// batches and every lifecycle/membership update are targeted
    /// `worker/rows` reads of exact ids. The phone never re-sorts the
    /// window: the server's `(createdAtMs desc, taskId desc)` order is the
    /// pass's truth, and lifecycle events move nothing — a genuinely new
    /// task id joins at the head, a started/terminal event refreshes the
    /// row in place. `worker/list` is never used by the panel.

    /// One state unit per session workers-panel scope (M4 §5.5.3).
    /// Single physical store; the tables below are projections of it.
    @Published private(set) var workerWindows: [String: WorkerWindowState] = [:]

    private func workerProjection<V>(_ keyPath: KeyPath<WorkerWindowState, V?>) -> [String: V] {
        var out: [String: V] = [:]
        for (key, unit) in workerWindows {
            if let value = unit[keyPath: keyPath] { out[key] = value }
        }
        return out
    }


    /// Ordered ids of the current pass per session — published so rows
    /// render and the scroll machine reads the boundary projection.
    /// Pure read-only projection of the worker-window units: every write
    /// lands directly on the unit, followed by the write-signal send.
    public var workerWindowOrders: [String: [String]] {
        workerProjection(\.order)
    }
    /// Light row bodies by `(sessionId, taskId)`. A row is present only
    /// after its batch landed; absent ids in the ordering are placeholders.
    public var workerWindowRows: [String: [String: Wire.WorkerRow]] {
        workerProjection(\.rows)
    }
    /// First row without a body after the loaded contiguous prefix,
    /// maintained only while an ordering/row mutation is already applied.
    public var workerWindowBoundaries: [String: SessionDirectoryBoundary] {
        workerProjection(\.boundary)
    }
    /// Whether every id of the ordering carries a body.
    public var workerWindowComplete: [String: Bool] {
        workerProjection(\.complete)
    }
    private var workerWindowOrderMembership: [String: Set<String>] {
        workerProjection(\.orderMembership)
    }
    /// Per-id monotonic body order: a read accepted later beats everything
    /// dispatched before it, regardless of completion order.
    private var workerRowBodyOrders: [String: [String: Int]] {
        workerProjection(\.rowBodyOrders)
    }
    /// Dispatch order of the newest ACCEPTED window per session; older
    /// windows never rewrite the ordering.
    private var workerWindowAcceptedOrders: [String: Int] {
        workerProjection(\.acceptedOrder)
    }
    /// Monotonic dispatch clock shared by window, page and point reads.
    private var workerWindowReadClock = 0
    /// Watermark clock of locally observed task additions and proven
    /// omissions; a window dispatched before them must not remove or
    /// resurrect what it cannot know.
    private var workerWindowFactClock = 0
    private var workerWindowAdditionSerials: [String: [String: Int]] {
        workerProjection(\.additionSerials)
    }
    private var workerWindowOmissionSerials: [String: [String: Int]] {
        workerProjection(\.omissionSerials)
    }
    /// One in-flight window read per session: token plus its completion
    /// task (the completion INCLUDES the authoritative install).
    private var workerWindowInFlight: [String: (token: UUID, task: Task<Void, Never>, rows: UInt32)] {
        workerProjection(\.windowRead)
    }
    /// Per-id targeted row reads: token, batch task, dispatch order. A row
    /// is covered by at most one batch at a time.
    private var workerRowReadTasks: [String: [String: (token: UUID, task: Task<[Wire.WorkerRow], Error>, ids: [String], readOrder: Int)]] {
        var out: [String: [String: (token: UUID, task: Task<[Wire.WorkerRow], Error>, ids: [String], readOrder: Int)]] = [:]
        for (key, unit) in workerWindows where !unit.rowReads.isEmpty {
            out[key] = unit.rowReads
        }
        return out
    }
    /// Pagination pass per session: any fresh window bumps it, fencing
    /// older page completions.
    private var workerWindowPagePass: [String: Int] {
        workerProjection(\.pagePass)
    }
    private var workerWindowPageInFlight: [String: UUID] {
        workerProjection(\.pageInFlight)
    }
    private var workerWindowPageReadTasks: [String: (token: UUID, task: Task<[Wire.WorkerRow], Error>, ids: [String], pagePass: Int)] {
        workerProjection(\.pageRead)
    }
    /// Outstanding ids of the latest failed pagination batch, in original
    /// order — the retry target of the explicit panel retry.
    private var workerWindowPageFailed: [String: [String]] {
        workerProjection(\.pageFailed)
    }
    /// Ids whose latest targeted read ended in a business error: sticky,
    /// never auto-retried, retried only by the row's explicit retry.
    private var workerWindowRowFailedIds: [String: Set<String>] {
        workerProjection(\.rowFailedIds)
    }
    /// Lifecycle event serial per (session, task): a row read that lands
    /// behind a newer event of its task owes exactly one trailing refresh.
    private var workerWindowEventSerials: [String: [String: Int]] {
        workerProjection(\.eventSerials)
    }
    private var workerWindowEventClocks: [String: Int] {
        workerProjection(\.eventClock)
    }
    /// Panel surface lifecycle: the synchronous owner token and the read
    /// generation invalidated when the surface leaves.
    private var workerPanelSurfaceOwners: [String: String] {
        workerProjection(\.surfaceOwner)
    }
    /// Exposure of the MOUNTED panel: the fullscreen worker overlay, a
    /// sheet/alert or a non-active scene covers the list without
    /// unmounting it. Absent means exposed — the mounted-but-covered
    /// state is the only thing ever stored, so tests and previews that
    /// never report coverage keep the established default. While covered,
    /// the panel keeps its ordering and scroll state but issues no reads.
    private var workerPanelExposed: [String: Bool] {
        workerProjection(\.exposed)
    }
    /// Lifecycle point-read obligations recorded while the panel was
    /// covered: trailing refreshes owed by in-flight reads, member
    /// lifecycle updates and queued head-insertions whose read was
    /// suppressed. Replayed once, batched, on re-exposure.
    private var workerWindowOccludedPendingReads: [String: Set<String>] {
        workerProjection(\.occludedPendingReads)
    }
    /// Unknown non-queued lifecycle ids with the read clock of their
    /// recording: membership uncertainty that survives until an
    /// authoritative window verdict — a window containing the id proves
    /// membership; a window dispatched after the recording proves absence;
    /// anything else owes the zero-row membership check.
    private var workerWindowUncertainIds: [String: [String: Int]] {
        workerProjection(\.uncertainIds)
    }
    /// Highest lifecycle event serial per task already covered by a read
    /// dispatched after that event — a window completion's trailing
    /// refresh must not duplicate what a post-event read already bills.
    private var workerWindowCoveredEventSerials: [String: [String: Int]] {
        workerProjection(\.coveredEventSerials)
    }
    /// Tasks whose head position is OPTIMISTIC — a worker/queued insertion
    /// not yet confirmed by any server window. Only these ids may ever
    /// move: when their real createdAtMs arrives by targeted read, the
    /// exact server ordering `(createdAtMs desc, taskId desc)` places them
    /// relative to the following rows whose timestamps are known; a window
    /// confirmation retires the mark and the position freezes forever.
    private var workerWindowOptimisticHeadIds: [String: Set<String>] {
        workerProjection(\.optimisticHeadIds)
    }
    /// Read generation per session, minted from the never-reset global
    /// worker-window clock: re-minting invalidates a dead scope's reads,
    /// and a destroyed-then-recreated unit never collides with a captured
    /// value of the dead one.
    private var workerWindowGenerations: [String: Int] {
        var out: [String: Int] = [:]
        for (key, unit) in workerWindows { out[key] = unit.generation }
        return out
    }
    /// Visible row ids as reported by the mounted panel — input to the
    /// post-undo/snapshot membership reconcile, never a prefetch source.
    private var workerWindowVisibleRows: [String: Set<String>] {
        workerProjection(\.visibleRows)
    }
    private var workerWindowVisibleRowOwners: [String: String] {
        workerProjection(\.visibleRowOwner)
    }
    /// Layout stamps minted from one process-wide monotonic clock: geometry
    /// of a dead arrangement never matches a fresh arrangement.
    private var workerWindowLayoutClock = 0
    internal var workerWindowLayoutStamps: [String: Int] {
        workerProjection(\.layoutStamp)
    }
    /// Membership-reconcile demand serials: undo/snapshot and the unknown-id
    /// lifecycle race each owe exactly one coalesced `window(0)` pass.
    private var workerWindowReconcileDemands: [String: Int] {
        workerProjection(\.reconcileDemand)
    }
    private var workerWindowReconcileCovered: [String: Int] {
        workerProjection(\.reconcileCovered)
    }
    private var workerWindowReconcileTasks: [String: (token: UUID, task: Task<Void, Never>)] {
        workerProjection(\.reconcile)
    }

    public func workerWindowOrder(sessionId: String) -> [String] {
        workerWindowOrders[sessionId] ?? []
    }

    public func workerRow(sessionId: String, taskId: String) -> Wire.WorkerRow? {
        workerWindowRows[sessionId]?[taskId]
    }

    /// Row-level business failure text shown next to the row's painted
    /// body — sticky, retried only by the explicit row retry.
    public func workerRowError(sessionId: String, taskId: String) -> String? {
        workerWindowRowFailedIds[sessionId]?.contains(taskId) == true
            ? panelErrors[sessionId]?["workerRow:" + taskId]
            : nil
    }

    /// Whether the workers panel of this session is currently EXPOSED:
    /// mounted AND not covered by the fullscreen worker overlay, a sheet,
    /// an alert or a non-active scene. Lifecycle point updates, reconciles,
    /// window reads and automatic paging only happen while it is — the
    /// covered panel keeps its list and scroll state but reads nothing.
    public func workerPanelVisible(sessionId: String) -> Bool {
        workerPanelSurfaceOwners[sessionId] != nil
            && workerPanelExposed[sessionId] != false
    }

    /// Whether the panel is mounted at all — exposed or covered. The
    /// covered panel still owns its demand facts, so occluded lifecycle
    /// and undo/snapshot events are recorded for the re-exposure replay
    /// rather than dropped like a fully hidden panel's.
    public func workerPanelMounted(sessionId: String) -> Bool {
        workerPanelSurfaceOwners[sessionId] != nil
    }

    /// The mounted panel reports its exposure. Only the false-to-true
    /// edge replays the bounded occluded backlog: no pass yet means the
    /// normal entry window; an existing pass kicks the reconcile service
    /// for any recorded demand and re-reads the pending lifecycle targets
    /// of still-members in one batch. Nothing is read while covered.
    public func setWorkerPanelExposed(sessionId: String, owner: String, exposed: Bool) {
        guard workerPanelSurfaceOwners[sessionId] == owner else { return }
        let wasExposed = workerPanelExposed[sessionId] != false
        // Absent means exposed: re-exposure clears the field, covering
        // stores the only explicit value ever written.
        workerWindows[sessionId]?.exposed = exposed ? nil : false
        guard exposed, !wasExposed else { return }
        guard workerDetailAuthorized(sessionId: sessionId), client != nil else { return }
        if workerWindowAcceptedOrders[sessionId] == nil {
            // No authoritative server window was ever accepted for this
            // pass — even if an occluded queued head-insert already
            // created a local ordering stub, the entry window is still
            // owed: re-exposure is the first genuine exposure. A showing
            // window error is the user's alone to retry, never replayed
            // implicitly.
            guard panelErrors[sessionId]?["workers"] == nil else { return }
            Task { [self] in
                await loadWorkersPanel(sessionId: sessionId)
                replayOccludedWorkerPanelReads(sessionId: sessionId)
            }
            return
        }
        replayOccludedWorkerPanelReads(sessionId: sessionId)
    }

    /// The re-exposure replay: recorded membership uncertainty joins the
    /// coalesced reconcile, then every pending lifecycle point-read
    /// obligation of still-member, non-failed tasks reads in consecutive
    /// batches of at most 50. No-op while covered — obligations are
    /// consumed only when they can actually be served.
    private func replayOccludedWorkerPanelReads(sessionId: String) {
        guard workerPanelVisible(sessionId: sessionId),
              workerDetailAuthorized(sessionId: sessionId),
              let client else { return }
        if workerWindowUncertainIds[sessionId]?.isEmpty == false {
            reconcileWorkerWindowMembership(sessionId: sessionId)
        }
        kickWorkerReconcileService(sessionId: sessionId)
        guard let pending = workerWindowOccludedPendingReads[sessionId],
              !pending.isEmpty else { return }
        workerWindows[sessionId]?.occludedPendingReads = nil
        let membership = workerWindowOrderMembership[sessionId] ?? []
        let failed = workerWindowRowFailedIds[sessionId] ?? []
        let targets = pending.filter {
            membership.contains($0) && !failed.contains($0)
        }.sorted()
        guard !targets.isEmpty else { return }
        startWorkerRowReads(sessionId: sessionId,
                            requestedIds: targets,
                            client: client)
    }

    public func claimWorkerPanelSurface(sessionId: String, owner: String) {
        // Claiming the panel surface is one explicit activation entry of
        // the unit: without it the lifecycle facts of this scope could
        // never belong anywhere.
        _ = ensureWorkerWindowUnit(sessionId)
        workerWindows[sessionId]?.surfaceOwner = owner
    }

    public func isWorkerPanelSurfaceOwner(sessionId: String, owner: String) -> Bool {
        workerPanelSurfaceOwners[sessionId] == owner
    }

    /// The surface left the hierarchy: visibility demand dies, in-flight
    /// reads of this appearance are voided by generation, and the next
    /// appearance re-reads through the normal entry window.
    public func endWorkerPanelSurface(sessionId: String, owner: String) {
        guard workerPanelSurfaceOwners[sessionId] == owner else { return }
        workerWindows[sessionId]?.surfaceOwner = nil
        workerWindows[sessionId]?.exposed = nil
        _ = ensureWorkerWindowUnit(sessionId)
        workerWindows[sessionId]?.generation = mintWorkerWindowGeneration()
        // A truly hidden panel owes nothing: its re-entry re-reads the
        // pass whole, so occluded-era obligations and membership
        // uncertainty die with the surface instead of double-reading.
        workerWindows[sessionId]?.occludedPendingReads = nil
        workerWindows[sessionId]?.uncertainIds = nil
        workerWindows[sessionId]?.coveredEventSerials = nil
        workerWindows[sessionId]?.reconcileDemand = nil
        workerWindows[sessionId]?.reconcileCovered = nil
        workerWindows[sessionId]?.optimisticHeadIds = nil
        // The accepted-window mark is pass-scoped, and the pass dies with
        // the surface: a re-mounted panel owes the whole entry read again
        // even when its first appearance is covered — without this, the
        // re-exposure path would mistake the old pass's window for its own.
        workerWindows[sessionId]?.acceptedOrder = nil
        if workerWindowVisibleRowOwners[sessionId] == owner {
            workerWindows[sessionId]?.visibleRows = nil
            workerWindows[sessionId]?.visibleRowOwner = nil
        }
        // Read tasks die with the surface through the unit itself —
        // including the window read and the reconcile loop, which the
        // baseline merely orphaned: a cancelled loop can never write
        // into the scope again, and a re-entry dispatches its own fresh
        // pass instead of joining a completion that can never install.
        if workerWindows[sessionId] != nil {
            let cancellers = workerWindows[sessionId]?.detachSurfaceReads() ?? []
            for cancel in cancellers { cancel() }
        }
        if var loading = panelLoading[sessionId] {
            loading.remove("workers")
            panelLoading[sessionId] = loading
        }
    }

    /// The mounted panel reports exactly the rows intersecting its viewport.
    /// Consumed ONLY by the post-invalidation reconcile — never by the
    /// scroll machine, which reads mounted geometry directly.
    public func setVisibleWorkerRows(sessionId: String, owner: String, ids: Set<String>) {
        guard workerPanelSurfaceOwners[sessionId] == owner else { return }
        workerWindows[sessionId]?.visibleRows = ids.isEmpty ? nil : ids
        workerWindows[sessionId]?.visibleRowOwner = owner
    }

    private func advanceWorkerWindowLayoutStamp(sessionId: String) {
        workerWindowLayoutClock += 1
        workerWindows[sessionId]?.layoutStamp = workerWindowLayoutClock
    }

    /// Recompute the loaded-prefix boundary after an ordering or row-body
    /// mutation. Returns true when the published geometry moved — the only
    /// condition under which a layout stamp advances.
    @discardableResult
    private func publishWorkerWindowProjection(sessionId: String) -> Bool {
        guard let order = workerWindowOrders[sessionId] else {
            let hadGeometry = workerWindowBoundaries[sessionId] != nil
                || workerWindowComplete[sessionId] != nil
            workerWindows[sessionId]?.boundary = nil
            workerWindows[sessionId]?.complete = nil
            return hadGeometry
        }
        let rows = workerWindowRows[sessionId] ?? [:]
        var loaded = 0
        var precedingTaskId: String?
        var boundary: SessionDirectoryBoundary?
        for (ordinal, taskId) in order.enumerated() {
            if rows[taskId] != nil {
                loaded += 1
            } else if boundary == nil {
                boundary = SessionDirectoryBoundary(rowId: taskId,
                                                    precedingRowId: precedingTaskId,
                                                    ordinal: ordinal)
            }
            precedingTaskId = taskId
        }
        let oldBoundary = workerWindowBoundaries[sessionId]
        let oldComplete = workerWindowComplete[sessionId]
        let complete = loaded >= order.count
        workerWindows[sessionId]?.boundary = boundary
        workerWindows[sessionId]?.complete = complete
        return oldBoundary != boundary || oldComplete != complete
    }

    /// The reply half of one window read. `eventWatermarks` is the
    /// lifecycle serial table at dispatch: any member task whose serial
    /// advanced past it while the window flew owes exactly one trailing
    /// point read — the scan that produced this window may predate that
    /// event, cold first windows included.
    private struct WorkerWindowRead {
        var ids: [String]
        var rows: [Wire.WorkerRow]
        var additionWatermark: Int
        var windowOrder: Int
        var eventWatermarks: [String: Int]
    }

    /// Install one authoritative window answer. The id list is the whole
    /// ordering truth for facts no newer than its dispatch watermark;
    /// rows are only the bounded leading prefix carried by that reply.
    /// Locally observed newer additions survive at the head and proven
    /// newer omissions stay removed. The server's ordering is immutable,
    /// so survivors are applied verbatim — nothing re-sorts mid-pass.
    private func applyWorkerWindow(sessionId: String,
                                   read: WorkerWindowRead) {
        var ids: [String] = []
        var seenIds = Set<String>()
        for taskId in read.ids where seenIds.insert(taskId).inserted {
            ids.append(taskId)
        }
        var idSet = Set(ids)
        // Only explicit facts newer than this window's dispatch watermark
        // fence it: additions stay prepended at the head, omissions stay
        // removed. Accepted windows are ordered by the accepted-order
        // watermark, never expanded into cumulative membership proofs.
        let additions = workerWindowAdditionSerials[sessionId] ?? [:]
        let omissions = workerWindowOmissionSerials[sessionId] ?? [:]
        ids.removeAll { taskId in
            let omitted = omissions[taskId] ?? 0
            return omitted > read.additionWatermark
                && omitted > (additions[taskId] ?? 0)
        }
        let survivors = additions
            .filter { $0.value > read.additionWatermark }
            .sorted { lhs, rhs in
                lhs.value == rhs.value ? lhs.key < rhs.key : lhs.value < rhs.value
            }
        for addition in survivors where !ids.contains(addition.key)
            && (omissions[addition.key] ?? 0) < addition.value {
            ids.insert(addition.key, at: 0)
        }
        idSet = Set(ids)

        let orderBefore = workerWindowOrders[sessionId] ?? []
        let latestAccepted = workerWindowAcceptedOrders[sessionId] ?? 0
        if read.windowOrder < latestAccepted {
            // A newer window already landed. This delayed reply contributes
            // only real bodies, and only for currently proven members with
            // no newer dispatched read or newer omission behind them.
            let liveMembership = workerWindowOrderMembership[sessionId] ?? Set(orderBefore)
            let existingBodyOrders = workerRowBodyOrders[sessionId] ?? [:]
            var acceptedRows: [Wire.WorkerRow] = []
            for row in read.rows where liveMembership.contains(row.taskId) {
                if (omissions[row.taskId] ?? 0) > read.additionWatermark { continue }
                if (workerRowReadTasks[sessionId]?[row.taskId]?.readOrder ?? 0) > read.windowOrder { continue }
                if (existingBodyOrders[row.taskId] ?? 0) > read.windowOrder { continue }
                acceptedRows.append(row)
            }
            if !acceptedRows.isEmpty {
                applyWorkerRowsPage(sessionId: sessionId,
                                    requestedIds: acceptedRows.map(\.taskId),
                                    rows: acceptedRows,
                                    bodyOrder: read.windowOrder)
            }
            return
        }
        workerWindows[sessionId]?.acceptedOrder = max(latestAccepted, read.windowOrder)

        var bodyOrders = workerRowBodyOrders[sessionId] ?? [:]
        var rowFailed = workerWindowRowFailedIds[sessionId] ?? []
        // Rows accumulate in one local copy and write back ONCE: the
        // published dictionary must not copy-and-emit per row of a
        // 30-row leading window.
        var sessionRows = workerWindowRows[sessionId] ?? [:]
        var adoptedIds: [String] = []
        for row in read.rows where idSet.contains(row.taskId) {
            let newerPointOrder = workerRowReadTasks[sessionId]?[row.taskId]?.readOrder ?? 0
            let settledBodyOrder = bodyOrders[row.taskId] ?? 0
            guard newerPointOrder <= read.windowOrder,
                  settledBodyOrder <= read.windowOrder else { continue }
            sessionRows[row.taskId] = row
            bodyOrders[row.taskId] = read.windowOrder
            rowFailed.remove(row.taskId)
            clearWorkerRowError(sessionId: sessionId, taskId: row.taskId)
            adoptedIds.append(row.taskId)
        }
        // A content-carrying window restarts the pass's truth for the
        // rows it does NOT carry: a stale cached body beyond the leading
        // prefix (an earlier pass's page) must not pose as current — it
        // returns to placeholder state and re-reads fresh on demand.
        // Reads dispatched after this window already bill fresher truth
        // and survive; zero-row membership checks evict nothing.
        if !read.rows.isEmpty {
            let carriedIds = Set(read.rows.map(\.taskId))
            let staleIds = bodyOrders.compactMap { cachedId, cachedOrder -> String? in
                guard !carriedIds.contains(cachedId),
                      cachedOrder <= read.windowOrder,
                      sessionRows[cachedId] != nil else { return nil }
                return cachedId
            }
            for staleId in staleIds {
                sessionRows.removeValue(forKey: staleId)
                bodyOrders.removeValue(forKey: staleId)
            }
        }
        workerWindows[sessionId]?.rows = sessionRows
        workerWindowRowsWriteSignal.send()
        workerWindows[sessionId]?.rowBodyOrders = bodyOrders
        workerWindows[sessionId]?.rowFailedIds = rowFailed.isEmpty ? nil : rowFailed
        // A body this window itself adopted IS the point read its
        // occluded obligation was waiting for — but only when no event
        // of that task postdates the window's dispatch (the scan may
        // predate anything newer). Obligations the window never covered,
        // or whose tasks moved after dispatch, stay owed to the replay.
        if !adoptedIds.isEmpty,
           var pending = workerWindowOccludedPendingReads[sessionId] {
            let serialsNow = workerWindowEventSerials[sessionId] ?? [:]
            for adopted in adoptedIds
            where (serialsNow[adopted] ?? 0) <= (read.eventWatermarks[adopted] ?? 0) {
                pending.remove(adopted)
            }
            workerWindows[sessionId]?.occludedPendingReads = pending.isEmpty ? nil : pending
        }

        // The window resolves every per-id ticket it covers — supplied
        // authoritatively or omitted from the ordering — whose read was
        // dispatched before it. Other ids of a shared batch keep their
        // ticket; removal is irrevocable.
        // Per-id tickets of proven NON-members retire here — the newest
        // accepted window is definitive membership truth, their reads can
        // never install again. Member tickets survive even when the window
        // already supplied the row: the read may be newer than the scan,
        // and events landing behind its dispatch still owe their trailing
        // refresh — retiring it would silently swallow exactly one update.
        if var reads = workerRowReadTasks[sessionId] {
            for (taskId, _) in reads where !idSet.contains(taskId) {
                reads.removeValue(forKey: taskId)
            }
            workerWindows[sessionId]?.rowReads = reads
        }

        // The window's own scan IS the server truth for every id it
        // positioned: optimistic head marks retire, positions freeze.
        // Survivor additions the scan never knew stay optimistic.
        let scanPositioned = Set(read.ids)
        if var optimistic = workerWindowOptimisticHeadIds[sessionId] {
            for confirmed in scanPositioned where optimistic.contains(confirmed) {
                optimistic.remove(confirmed)
            }
            workerWindows[sessionId]?.optimisticHeadIds = optimistic.isEmpty ? nil : optimistic
        }
        let priorMembership = workerWindowOrderMembership[sessionId] ?? Set(orderBefore)
        let orderingChanged = ids != orderBefore
        workerWindows[sessionId]?.order = ids
        workerWindowOrdersWriteSignal.send()
        workerWindows[sessionId]?.orderMembership = idSet
        // Evict only the ids this window actually removed — never a
        // cross-session scan. Late replies for them find no membership.
        let removedIds = priorMembership.subtracting(idSet)
        if !removedIds.isEmpty {
            var sessionRows = workerWindowRows[sessionId] ?? [:]
            var bodyOrdersNow = workerRowBodyOrders[sessionId] ?? [:]
            for evictId in removedIds {
                sessionRows.removeValue(forKey: evictId)
                bodyOrdersNow.removeValue(forKey: evictId)
                clearWorkerRowError(sessionId: sessionId, taskId: evictId)
            }
            workerWindows[sessionId]?.rows = sessionRows
            workerWindowRowsWriteSignal.send()
            workerWindows[sessionId]?.rowBodyOrders = bodyOrdersNow
        }
        // Row errors of ids no longer in the ordering die with it.
        if var failed = workerWindowRowFailedIds[sessionId] {
            for failedId in failed where !idSet.contains(failedId) {
                failed.remove(failedId)
                clearWorkerRowError(sessionId: sessionId, taskId: failedId)
            }
            workerWindows[sessionId]?.rowFailedIds = failed.isEmpty ? nil : failed
        }
        // A successful authoritative window resolves every outstanding
        // page failure it covers: ids it supplied are no longer missing.
        if var outstanding = workerWindowPageFailed[sessionId] {
            outstanding.removeAll { !idSet.contains($0) || workerWindowRows[sessionId]?[$0] != nil }
            if outstanding.isEmpty {
                workerWindows[sessionId]?.pageFailed = nil
                clearWorkerWindowPageError(sessionId: sessionId)
            } else {
                workerWindows[sessionId]?.pageFailed = outstanding
            }
        }
        // Layout stamps track only ordering arrangements and the loaded
        // prefix's boundary movement — a routine body replacement changes
        // no geometry contract, so it must NOT invalidate measured input
        // or an in-flight gesture's read.
        let geometryChanged = publishWorkerWindowProjection(sessionId: sessionId)
        if orderingChanged || geometryChanged {
            advanceWorkerWindowLayoutStamp(sessionId: sessionId)
        }

        // Membership uncertainty verdicts. Contained ids are proven
        // members regardless of scan timing; ids a post-recording scan
        // omits are proven absent. Everything else — an id absent from a
        // scan that may predate its event — owes the coalesced zero-row
        // membership check once.
        if var uncertain = workerWindowUncertainIds[sessionId], !uncertain.isEmpty {
            var needsReconcile = false
            for (uncertainId, recordedClock) in uncertain {
                if idSet.contains(uncertainId) {
                    uncertain.removeValue(forKey: uncertainId)
                } else if read.windowOrder > recordedClock {
                    uncertain.removeValue(forKey: uncertainId)
                } else {
                    needsReconcile = true
                }
            }
            workerWindows[sessionId]?.uncertainIds = uncertain.isEmpty ? nil : uncertain
            if needsReconcile {
                reconcileWorkerWindowMembership(sessionId: sessionId)
            }
        }

        // Trailing point reads: member tasks whose lifecycle serial
        // advanced while this window was on the wire — its scan may
        // predate those events, cold first windows included. A read
        // already dispatched after the event covers it; failed rows stay
        // frozen. Coverage defers the obligation, it never drops it.
        let currentSerials = workerWindowEventSerials[sessionId] ?? [:]
        let coveredSerials = workerWindowCoveredEventSerials[sessionId] ?? [:]
        let failedNow = workerWindowRowFailedIds[sessionId] ?? []
        var trailing: [String] = []
        for (taskId, serial) in currentSerials {
            guard serial > (read.eventWatermarks[taskId] ?? 0),
                  serial > (coveredSerials[taskId] ?? 0),
                  idSet.contains(taskId),
                  !failedNow.contains(taskId) else { continue }
            trailing.append(taskId)
        }
        if !trailing.isEmpty {
            if workerPanelVisible(sessionId: sessionId), let client {
                // Beyond 50 targets the offer chunks into consecutive
                // batches — the 51st lifecycle update is never lost.
                startWorkerRowReads(sessionId: sessionId,
                                    requestedIds: trailing.sorted(),
                                    client: client)
            } else if workerPanelMounted(sessionId: sessionId) {
                workerWindows[sessionId]?.recordOccludedReads(trailing)
            }
        }

        // A pass now exists: reconcile demand recorded while the cold
        // window was in flight (undo/snapshot/unknown-id) becomes
        // servable — the kick is the single funnel's own gate.
        kickWorkerReconcileService(sessionId: sessionId)
    }

    /// Merge one targeted `worker/rows` answer. Requested ids absent from a
    /// SUCCESS reply are proven removals (the server omits non-members):
    /// they leave the ordering and their rows are evicted, stamped so an
    /// older in-flight window cannot resurrect them. Everything else
    /// updates in place — ids never move.
    private func applyWorkerRowsPage(sessionId: String,
                                     requestedIds: [String],
                                     rows: [Wire.WorkerRow],
                                     bodyOrder: Int? = nil) {
        let requestedSet = Set(requestedIds)
        let membership = workerWindowOrderMembership[sessionId]
            ?? Set(workerWindowOrders[sessionId] ?? [])
        var rowById: [String: Wire.WorkerRow] = [:]
        var returnedIds = Set<String>()
        var bodyOrders = workerRowBodyOrders[sessionId] ?? [:]
        var sessionRows = workerWindowRows[sessionId] ?? [:]
        var rowsChanged = false
        for row in rows where requestedSet.contains(row.taskId)
            && membership.contains(row.taskId) {
            returnedIds.insert(row.taskId)
            let existingBodyOrder = bodyOrders[row.taskId] ?? 0
            if let bodyOrder, existingBodyOrder > bodyOrder { continue }
            if rowById[row.taskId] == nil {
                rowById[row.taskId] = row
            }
            sessionRows[row.taskId] = row
            if let bodyOrder {
                bodyOrders[row.taskId] = bodyOrder
            }
            rowsChanged = true
        }
        if rowsChanged {
            workerWindows[sessionId]?.rows = sessionRows
            workerWindowRowsWriteSignal.send()
            workerWindows[sessionId]?.rowBodyOrders = bodyOrders
        }
        // Installed bodies resolve their row failures.
        var failed = workerWindowRowFailedIds[sessionId] ?? []
        for taskId in returnedIds where failed.remove(taskId) != nil {
            clearWorkerRowError(sessionId: sessionId, taskId: taskId)
        }
        workerWindows[sessionId]?.rowFailedIds = failed.isEmpty ? nil : failed
        // Proven removals: evicted from ordering, rows and body orders.
        let missing = requestedSet.subtracting(returnedIds)
        var orderingChanged = false
        if !missing.isEmpty {
            workerWindowFactClock += 1
            let omissionStamp = workerWindowFactClock
            var omissions = workerWindowOmissionSerials[sessionId] ?? [:]
            var order = workerWindowOrders[sessionId] ?? []
            for taskId in missing {
                omissions[taskId] = omissionStamp
                if order.contains(taskId) {
                    orderingChanged = true
                }
            }
            workerWindows[sessionId]?.omissionSerials = omissions
            order.removeAll { missing.contains($0) }
            workerWindows[sessionId]?.order = order
            workerWindowOrdersWriteSignal.send()
            var membershipNow = workerWindowOrderMembership[sessionId] ?? Set(order)
            membershipNow.subtract(missing)
            workerWindows[sessionId]?.orderMembership = membershipNow
            var rowsNow = workerWindowRows[sessionId] ?? [:]
            var bodyOrdersNow = workerRowBodyOrders[sessionId] ?? [:]
            for taskId in missing {
                rowsNow.removeValue(forKey: taskId)
                bodyOrdersNow.removeValue(forKey: taskId)
                clearWorkerRowError(sessionId: sessionId, taskId: taskId)
            }
            workerWindows[sessionId]?.rows = rowsNow
            workerWindowRowsWriteSignal.send()
            workerWindows[sessionId]?.rowBodyOrders = bodyOrdersNow
        }
        // Optimistic head correction: only tasks whose position no server
        // window ever confirmed may move, and only once their REAL
        // createdAtMs is known. The correction sinks the task past each
        // following row that provably precedes it in server order
        // (createdAtMs desc, taskId desc); rows without timestamps are
        // conservative barriers — the pass never reorders across the
        // unknown. Window-confirmed rows never move at all.
        if let optimistic = workerWindowOptimisticHeadIds[sessionId],
           !optimistic.isEmpty,
           var order = workerWindowOrders[sessionId] {
            let rowsNow = workerWindowRows[sessionId] ?? [:]
            // Order-independent adjacent correction: any inverted pair of
            // adjacent LOADED rows swaps exactly when at least one side is
            // optimistic — the fixpoint of the server's total order within
            // the loaded region. Rows without timestamps are conservative
            // barriers (a swap never crosses the unknown), and a pair of
            // two window-confirmed rows never moves: positions the server
            // itself placed are frozen. Iterating adjacent pairs to a full
            // no-swap round converges regardless of how many same-
            // millisecond tasks arrived, in which order they were queued,
            // or which batch installed their bodies; a placeholder that
            // blocks the pass dissolves on the next page or window.
            func precedes(_ lhs: Wire.WorkerRow, _ rhs: Wire.WorkerRow) -> Bool {
                lhs.createdAtMs > rhs.createdAtMs
                    || (lhs.createdAtMs == rhs.createdAtMs && lhs.taskId > rhs.taskId)
            }
            var moved = false
            var swapped = true
            while swapped {
                swapped = false
                for index in 0..<max(order.count - 1, 0) {
                    let leftId = order[index]
                    let rightId = order[index + 1]
                    guard optimistic.contains(leftId) || optimistic.contains(rightId),
                          let leftRow = rowsNow[leftId],
                          let rightRow = rowsNow[rightId],
                          !precedes(leftRow, rightRow) else { continue }
                    order.swapAt(index, index + 1)
                    swapped = true
                    moved = true
                }
            }
            if moved {
                workerWindows[sessionId]?.order = order
                workerWindowOrdersWriteSignal.send()
                publishWorkerWindowProjection(sessionId: sessionId)
                advanceWorkerWindowLayoutStamp(sessionId: sessionId)
            }
        }
        // Resolved ids shrink any outstanding page failure; when none
        // remain the page error is obsolete.
        if var outstanding = workerWindowPageFailed[sessionId] {
            outstanding.removeAll { id in
                requestedSet.contains(id)
                    || !(workerWindowOrderMembership[sessionId] ?? []).contains(id)
                    || workerWindowRows[sessionId]?[id] != nil
            }
            if outstanding.isEmpty {
                workerWindows[sessionId]?.pageFailed = nil
                clearWorkerWindowPageError(sessionId: sessionId)
            } else {
                workerWindows[sessionId]?.pageFailed = outstanding
            }
        }
        let geometryChanged = publishWorkerWindowProjection(sessionId: sessionId)
        if orderingChanged || geometryChanged {
            advanceWorkerWindowLayoutStamp(sessionId: sessionId)
        }
    }

    private func clearWorkerRowError(sessionId: String, taskId: String) {
        let key = "workerRow:" + taskId
        guard panelErrors[sessionId]?[key] != nil else { return }
        var errors = panelErrors[sessionId] ?? [:]
        errors.removeValue(forKey: key)
        panelErrors[sessionId] = errors
    }

    private func setWorkerRowError(sessionId: String, taskId: String, text: String) {
        var errors = panelErrors[sessionId] ?? [:]
        errors["workerRow:" + taskId] = text
        panelErrors[sessionId] = errors
    }

    /// The pagination failure owns the panel-level workers error slot;
    /// a fresh window failure supersedes it and vice versa — the slot
    /// always names the operation whose retry the user actually means.
    private func setWorkerWindowPageError(sessionId: String, text: String) {
        var errors = panelErrors[sessionId] ?? [:]
        errors["workers"] = text
        panelErrors[sessionId] = errors
    }

    private func clearWorkerWindowPageError(sessionId: String) {
        guard workerWindowPageFailed[sessionId] == nil else { return }
        var errors = panelErrors[sessionId] ?? [:]
        errors.removeValue(forKey: "workers")
        panelErrors[sessionId] = errors
    }

    private func workerWindowFailureText(title: String, error: Error) -> String {
        directoryFailureText(title: title, error: error)
    }

    /// The shared single-flight starter of every worker-window read —
    /// entry, pull-to-refresh and the zero-row membership reconcile all
    /// dispatch through here, so one session never carries two windows.
    /// The whole read — request, completion funnel and authoritative
    /// install — runs as one task: a joiner resumes only after the
    /// install has landed.
    @discardableResult
    private func startWorkerWindowRead(sessionId: String,
                                       rows: UInt32 = 30,
                                       client: any ServerConnection) -> Task<Void, Never>? {
        guard workerWindowInFlight[sessionId] == nil else { return nil }
        guard workerDetailAuthorized(sessionId: sessionId) else { return nil }
        let token = UUID()
        let additionWatermark = workerWindowFactClock
        let eventWatermarks = workerWindowEventSerials[sessionId] ?? [:]
        workerWindowReadClock += 1
        let windowOrder = workerWindowReadClock
        _ = ensureWorkerWindowUnit(sessionId)
        workerWindows[sessionId]?.tickPagePass()
        let generation = { _ = ensureWorkerWindowUnit(sessionId); return workerWindowGenerations[sessionId] ?? 0 }()
        var loading = panelLoading[sessionId] ?? []
        loading.insert("workers")
        panelLoading[sessionId] = loading
        let readTask = Task<Void, Never> { [self] in
            do {
                let window = try await client.request(
                    method: "worker/window",
                    params: Wire.WorkerWindowParams(sessionId: sessionId, rows: rows),
                    as: Wire.WorkerWindowResult.self)
                // Test-only interleaving gate (audit M4 final-review
                // round-2 blocker 3): the decoded success data pauses
                // HERE — after the request genuinely completed and
                // decoded, before the completion funnel — so a teardown
                // test can prove decoded rows of a dead generation are
                // dropped by `finishWorkerWindowRead`'s own fencing
                // rather than never arriving. Production never installs
                // the hook: nil means zero overhead and zero behavior.
                if let gate = workerWindowDecodedGateForTesting {
                    await gate(sessionId)
                }
                finishWorkerWindowRead(sessionId: sessionId,
                                       token: token,
                                       generation: generation,
                                       client: client,
                                       outcome: .success(WorkerWindowRead(
                                        ids: window.ids,
                                        rows: window.rows,
                                        additionWatermark: additionWatermark,
                                        windowOrder: windowOrder,
                                        eventWatermarks: eventWatermarks)))
            } catch {
                finishWorkerWindowRead(sessionId: sessionId,
                                       token: token,
                                       generation: generation,
                                       client: client,
                                       outcome: .failure(error))
            }
        }
        workerWindows[sessionId]?.windowRead = (token: token, task: readTask, rows: rows)
        return readTask
    }

    /// The single completion funnel of every worker-window read: the slot
    /// clears only for the exact token; the write lands only while the
    /// connection, the grant and the read generation still hold.
    private func finishWorkerWindowRead(sessionId: String,
                                        token: UUID,
                                        generation: Int,
                                        client: any ServerConnection,
                                        outcome: Result<WorkerWindowRead, Error>) {
        guard workerWindowInFlight[sessionId]?.token == token else { return }
        workerWindows[sessionId]?.windowRead = nil
        var loading = panelLoading[sessionId] ?? []
        loading.remove("workers")
        panelLoading[sessionId] = loading
        guard self.client === client,
              (workerWindowGenerations[sessionId] ?? 0) == generation,
              workerDetailAuthorized(sessionId: sessionId) else { return }
        switch outcome {
        case let .success(read):
            // The error slot clears eagerly only when no page failure is
            // outstanding: a zero-row membership check that merely
            // re-confirms the same members must not erase the original
            // pagination error and its retry — applyWorkerWindow resolves
            // it only when the failed ids are genuinely superseded.
            if workerWindowPageFailed[sessionId]?.isEmpty != false {
                var errors = panelErrors[sessionId] ?? [:]
                errors.removeValue(forKey: "workers")
                panelErrors[sessionId] = errors
            }
            applyWorkerWindow(sessionId: sessionId, read: read)
        case let .failure(error):
            if error is CancellationError { return }
            var transportDead = false
            if case KernelError.disconnected = error { transportDead = true }
            if case KernelError.timedOut = error { transportDead = true }
            if transportDead {
                socketDropped(client)
            } else {
                // A window failure is the NEWEST visible operation failure:
                // a page-failure retry of an earlier operation must never
                // redirect the user's retry away from what failed last.
                workerWindows[sessionId]?.pageFailed = nil
                setWorkerWindowPageError(sessionId: sessionId,
                                         text: workerWindowFailureText(
                                            title: "Workers 读取失败", error: error))
            }
        }
    }

    /// Offer every requested id to consecutive batches of at most 50 —
    /// the wire maximum per `worker/rows` request. Pre-chunking the offer
    /// means no id is ever silently truncated: each chunk's own
    /// membership/ticket filtering decides billability, and ids already
    /// covered in flight coalesce exactly as before.
    private func startWorkerRowReads(sessionId: String,
                                     requestedIds: [String],
                                     client: any ServerConnection) {
        var start = 0
        while start < requestedIds.count {
            let end = min(start + 50, requestedIds.count)
            _ = startWorkerRowRead(sessionId: sessionId,
                                   requestedIds: Array(requestedIds[start..<end]),
                                   client: client)
            start = end
        }
    }

    /// Start one targeted `worker/rows` read. Every requested id is covered
    /// by at most one batch; absent members are proven removals on success,
    /// business errors bind their batch to the sticky row failure, and the
    /// transport-drop path is the real socket-drop rather than a row error.
    @discardableResult
    private func startWorkerRowRead(sessionId: String,
                                    requestedIds: [String],
                                    client: any ServerConnection) -> Task<[Wire.WorkerRow], Error>? {
        guard workerDetailAuthorized(sessionId: sessionId) else { return nil }
        let membership = workerWindowOrderMembership[sessionId]
            ?? Set(workerWindowOrders[sessionId] ?? [])
        var reads = workerRowReadTasks[sessionId] ?? [:]
        var ids: [String] = []
        var seen = Set<String>()
        for taskId in requestedIds {
            guard seen.insert(taskId).inserted,
                  membership.contains(taskId),
                  reads[taskId] == nil else { continue }
            ids.append(taskId)
            if ids.count == 50 { break }
        }
        guard !ids.isEmpty else { return nil }
        workerWindowReadClock += 1
        let readOrder = workerWindowReadClock
        let token = UUID()
        let generation = { _ = ensureWorkerWindowUnit(sessionId); return workerWindowGenerations[sessionId] ?? 0 }()
        let pagePass = workerWindowPagePass[sessionId] ?? 0
        let eventWatermarks = workerWindowEventSerials[sessionId] ?? [:]
        // Coverage bookkeeping: this read's scan postdates every event
        // serial stamped so far, so no later trailing refresh may
        // duplicate what it already bills for these ids.
        var covered = workerWindowCoveredEventSerials[sessionId] ?? [:]
        for taskId in ids {
            covered[taskId] = max(covered[taskId] ?? 0, eventWatermarks[taskId] ?? 0)
        }
        workerWindows[sessionId]?.coveredEventSerials = covered
        let task = Task<[Wire.WorkerRow], Error> { [self] in
            do {
                let rows = try await client.workerRows(sessionId: sessionId, taskIds: ids)
                await finishWorkerRowRead(sessionId: sessionId,
                                          requestedIds: ids,
                                          token: token,
                                          generation: generation,
                                          pagePass: pagePass,
                                          readOrder: readOrder,
                                          eventWatermarks: eventWatermarks,
                                          client: client,
                                          outcome: .success(rows))
                return rows
            } catch {
                await finishWorkerRowRead(sessionId: sessionId,
                                          requestedIds: ids,
                                          token: token,
                                          generation: generation,
                                          pagePass: pagePass,
                                          readOrder: readOrder,
                                          eventWatermarks: eventWatermarks,
                                          client: client,
                                          outcome: .failure(error))
                throw error
            }
        }
        for taskId in ids {
            reads[taskId] = (token: token, task: task, ids: ids, readOrder: readOrder)
        }
        workerWindows[sessionId]?.rowReads = reads
        return task
    }

    /// Complete one targeted row read once. The per-id ticket is the
    /// installation authority: a newer window or an eviction retires it
    /// exactly there, and a late completion of the old ticket can neither
    /// install nor re-arm the row. A lifecycle event of the task landing
    /// behind this dispatch owes exactly one trailing refresh — the read's
    /// own content predates it.
    private func finishWorkerRowRead(sessionId: String,
                                     requestedIds: [String],
                                     token: UUID,
                                     generation: Int,
                                     pagePass: Int,
                                     readOrder: Int,
                                     eventWatermarks: [String: Int],
                                     client: any ServerConnection,
                                     outcome: Result<[Wire.WorkerRow], Error>) async {
        var coveredIds: [String] = []
        var reads = workerRowReadTasks[sessionId] ?? [:]
        for taskId in requestedIds where reads[taskId]?.token == token {
            coveredIds.append(taskId)
            reads.removeValue(forKey: taskId)
        }
        workerWindows[sessionId]?.rowReads = reads
        guard self.client === client,
              workerDetailAuthorized(sessionId: sessionId),
              (workerWindowGenerations[sessionId] ?? 0) == generation else { return }
        let membership = workerWindowOrderMembership[sessionId]
            ?? Set(workerWindowOrders[sessionId] ?? [])
        let bodyOrders = workerRowBodyOrders[sessionId] ?? [:]
        let installable = coveredIds.filter { taskId in
            guard membership.contains(taskId) else { return false }
            if let newerRead = workerRowReadTasks[sessionId]?[taskId],
               newerRead.readOrder > readOrder { return false }
            return (bodyOrders[taskId] ?? 0) <= readOrder
        }
        switch outcome {
        case let .success(rows):
            if !installable.isEmpty {
                applyWorkerRowsPage(sessionId: sessionId,
                                    requestedIds: installable,
                                    rows: rows,
                                    bodyOrder: readOrder)
            }
            // A lifecycle event of the task arrived while this read was on
            // the wire: exactly one trailing refresh of the still-member
            // id — owed by EVERY covered id, including one whose own body
            // was superseded (the superseding body can predate the event).
            // Failed rows stay frozen: only the explicit row retry reads
            // them again.
            let currentSerials = workerWindowEventSerials[sessionId] ?? [:]
            let liveMembership = workerWindowOrderMembership[sessionId] ?? []
            for taskId in coveredIds {
                let watermark = eventWatermarks[taskId] ?? 0
                guard (currentSerials[taskId] ?? 0) > watermark,
                      liveMembership.contains(taskId),
                      workerWindowRowFailedIds[sessionId]?.contains(taskId) != true
                else { continue }
                // The obligation survives coverage: a panel that went
                // covered mid-flight records it for the re-exposure
                // replay instead of reading while hidden.
                if workerPanelVisible(sessionId: sessionId), let client = self.client {
                    _ = startWorkerRowRead(sessionId: sessionId,
                                           requestedIds: [taskId],
                                           client: client)
                } else if workerPanelMounted(sessionId: sessionId) {
                    workerWindows[sessionId]?.recordOccludedReads([taskId])
                }
            }
        case let .failure(error):
            if error is CancellationError { return }
            var transportDead = false
            if case KernelError.disconnected = error { transportDead = true }
            if case KernelError.timedOut = error { transportDead = true }
            if transportDead {
                socketDropped(client)
                return
            }
            guard !installable.isEmpty else { return }
            var failedOrders = workerRowBodyOrders[sessionId] ?? [:]
            for taskId in installable {
                failedOrders[taskId] = readOrder
            }
            workerWindows[sessionId]?.rowBodyOrders = failedOrders
            workerWindows[sessionId]?.markRowsFailed(installable)
            let text = workerWindowFailureText(title: "任务读取失败", error: error)
            for taskId in installable {
                setWorkerRowError(sessionId: sessionId, taskId: taskId, text: text)
            }
        }
    }

    /// One in-flight point read of the row, for the focus handler to join
    /// instead of duplicating. Joining never cancels the shared read.
    public func workerRowReadTask(sessionId: String, taskId: String) -> Task<[Wire.WorkerRow], Error>? {
        workerRowReadTasks[sessionId]?[taskId]?.task
    }

    public func workerWindowPageReadTask(sessionId: String) -> Task<[Wire.WorkerRow], Error>? {
        guard workerWindowPageInFlight[sessionId] != nil else { return nil }
        return workerWindowPageReadTasks[sessionId]?.task
    }

    public func workerWindowReadTask(sessionId: String) -> Task<Void, Never>? {
        workerWindowInFlight[sessionId]?.task
    }

    /// The coalesced membership-reconcile loop of this session, while it
    /// is alive. Tests join its completion to observe a full round's
    /// dispatch decisions causally instead of inferring them through
    /// timing-sensitive side effects.
    internal func workerWindowReconcileTask(sessionId: String) -> Task<Void, Never>? {
        workerWindowReconcileTasks[sessionId]?.task
    }

    /// True when an in-flight page or point read already bills this task id.
    public func workerWindowReadCovers(sessionId: String, taskId: String) -> Bool {
        workerWindowPageReadTasks[sessionId]?.ids.contains(taskId) == true
            || workerRowReadTasks[sessionId]?[taskId] != nil
    }

    /// Automatic bottom-edge demand, narrower than the manual button: the
    /// exact current boundary, no panel error, no page failure, nothing in
    /// flight — a failed row is skipped by the selection rather than
    /// retried by scrolling.
    public func canAutomaticallyPageWorkerRows(sessionId: String, boundaryId: String) -> Bool {
        guard client != nil,
              workerPanelVisible(sessionId: sessionId),
              workerDetailAuthorized(sessionId: sessionId),
              panelErrors[sessionId]?["workers"] == nil,
              workerWindowInFlight[sessionId] == nil,
              workerWindowPageInFlight[sessionId] == nil,
              workerWindowPageFailed[sessionId] == nil,
              workerWindowComplete[sessionId] == false,
              workerWindowBoundaries[sessionId]?.rowId == boundaryId else { return false }
        return true
    }

    /// Exact ordered automatic page chosen at dispatch time, mirroring the
    /// session directory: selection starts at the authoritative boundary,
    /// or at a witnessed missing row only when that row lies beyond the
    /// boundary's own 30-row page. Loaded, failed and in-flight rows are
    /// skipped rather than billed.
    public func prepareAutomaticWorkerRowPage(sessionId: String,
                                              boundaryId: String,
                                              targetMissingId: String?,
                                              targetOrdinalHint: Int? = nil) -> AutomaticPageSelection? {
        guard canAutomaticallyPageWorkerRows(sessionId: sessionId, boundaryId: boundaryId),
              let order = workerWindowOrders[sessionId],
              let boundary = workerWindowBoundaries[sessionId] else { return nil }
        let rows = workerWindowRows[sessionId] ?? [:]
        let failed = workerWindowRowFailedIds[sessionId] ?? []
        let reads = workerRowReadTasks[sessionId] ?? [:]
        // The eligibility predicate is the panel's own: a row is
        // selectable only while it has no body, no sticky failure and no
        // read ticket of this session covering it.
        let selection = selectMissingRows(
            order: order,
            boundary: MissingRowBoundary(rowId: boundary.rowId, ordinal: boundary.ordinal),
            target: targetMissingId.map { (id: $0, ordinal: targetOrdinalHint ?? -1) },
            isEligible: { taskId in
                rows[taskId] == nil
                    && !failed.contains(taskId)
                    && reads[taskId] == nil
            })
        guard let selection else { return nil }
        return (selection.ordinals.map { order[$0] },
                selection.ordinals,
                selection.startOrdinal,
                selection.endOrdinal,
                selection.targetOrdinal)
    }

    /// Dispatch one automatic bottom-edge page after mutation-time
    /// validation. Never retries a failed page; the same single-flight
    /// token/generation fencing as the manual batch applies.
    @discardableResult
    public func loadAutomaticWorkerRows(sessionId: String,
                                        boundaryId: String,
                                        preparedIds: [String],
                                        admission: (@MainActor ([String]) -> Bool)? = nil) async -> Bool {
        guard canAutomaticallyPageWorkerRows(sessionId: sessionId, boundaryId: boundaryId),
              !preparedIds.isEmpty,
              Set(preparedIds).count <= 30 else { return false }
        return await loadWorkerRowBatch(sessionId: sessionId,
                                        automatic: true,
                                        preparedIds: preparedIds,
                                        admission: admission)
    }

    /// The placeholder-row load button: one tap is exactly one batch — the
    /// next 30 missing ids in window order, the final tap the partial
    /// remainder. The batch is single-flight, never auto-retried, and
    /// deliberately unrestricted by automatic edge-demand state, so the
    /// button alone walks the pass to the last row.
    public func loadMoreWorkerRows(sessionId: String) async {
        _ = await loadWorkerRowBatch(sessionId: sessionId)
    }

    /// Returns true only when an actual `worker/rows` RPC was issued on the
    /// wire, even if it failed as a business matter; false means the read
    /// was suppressed or never admitted and nothing was sent.
    @discardableResult
    private func loadWorkerRowBatch(sessionId: String,
                                    automatic: Bool = false,
                                    preparedIds: [String]? = nil,
                                    admission: (@MainActor ([String]) -> Bool)? = nil) async -> Bool {
        guard !Task.isCancelled,
              let client,
              workerDetailAuthorized(sessionId: sessionId),
              workerWindowPageInFlight[sessionId] == nil,
              let order = workerWindowOrders[sessionId] else { return false }
        if automatic {
            guard panelErrors[sessionId]?["workers"] == nil,
                  workerWindowInFlight[sessionId] == nil else { return false }
        }
        workerWindowReadClock += 1
        let readOrder = workerWindowReadClock
        let generation = { _ = ensureWorkerWindowUnit(sessionId); return workerWindowGenerations[sessionId] ?? 0 }()
        let pagePass = workerWindowPagePass[sessionId] ?? 0
        let candidateIds = workerWindowPageFailed[sessionId] ?? order
        let membership = workerWindowOrderMembership[sessionId] ?? Set(order)
        let rows = workerWindowRows[sessionId] ?? [:]
        let failed = workerWindowRowFailedIds[sessionId] ?? []
        let reads = workerRowReadTasks[sessionId] ?? [:]
        var nextIds: [String] = []
        if automatic {
            guard let preparedIds else { return false }
            nextIds = preparedIds.filter {
                guard membership.contains($0),
                      rows[$0] == nil,
                      !failed.contains($0),
                      reads[$0] == nil else { return false }
                return true
            }
        } else {
            for taskId in candidateIds
            where rows[taskId] == nil
                && membership.contains(taskId)
                && !failed.contains(taskId)
                && reads[taskId] == nil {
                nextIds.append(taskId)
                if nextIds.count == 30 { break }
            }
        }
        guard !nextIds.isEmpty else { return false }
        let token = UUID()
        var issuedToWire = false
        workerWindows[sessionId]?.pageInFlight = token
        let eventWatermarks = workerWindowEventSerials[sessionId] ?? [:]
        var covered = workerWindowCoveredEventSerials[sessionId] ?? [:]
        for taskId in nextIds {
            covered[taskId] = max(covered[taskId] ?? 0, eventWatermarks[taskId] ?? 0)
        }
        workerWindows[sessionId]?.coveredEventSerials = covered
        let task = Task<[Wire.WorkerRow], Error> { [self] in
            // The read is often queued behind other panel traffic: re-check
            // every mutation-time precondition immediately before the RPC.
            let automaticPreconditionsValid = !automatic || (
                panelErrors[sessionId]?["workers"] == nil &&
                workerWindowInFlight[sessionId] == nil &&
                workerPanelVisible(sessionId: sessionId)
            )
            let currentClientMatches: Bool
            if let currentClient = self.client {
                currentClientMatches =
                    ObjectIdentifier(currentClient as AnyObject) ==
                    ObjectIdentifier(client as AnyObject)
            } else {
                currentClientMatches = false
            }
            guard !Task.isCancelled,
                  currentClientMatches,
                  workerDetailAuthorized(sessionId: sessionId),
                  workerWindowPageInFlight[sessionId] == token,
                  (workerWindowGenerations[sessionId] ?? 0) == generation,
                  (workerWindowPagePass[sessionId] ?? 0) == pagePass,
                  automaticPreconditionsValid else {
                await finishWorkerRowBatch(sessionId: sessionId,
                                           requestedIds: nextIds,
                                           token: token,
                                           generation: generation,
                                           pagePass: pagePass,
                                           readOrder: readOrder,
                                           eventWatermarks: eventWatermarks,
                                           client: client,
                                           outcome: .failure(CancellationError()))
                return []
            }
            if let admission, !admission(nextIds) {
                await finishWorkerRowBatch(sessionId: sessionId,
                                           requestedIds: nextIds,
                                           token: token,
                                           generation: generation,
                                           pagePass: pagePass,
                                           readOrder: readOrder,
                                           eventWatermarks: eventWatermarks,
                                           client: client,
                                           outcome: .failure(CancellationError()))
                return []
            }
            issuedToWire = true
            do {
                let rows = try await client.workerRows(sessionId: sessionId, taskIds: nextIds)
                await finishWorkerRowBatch(sessionId: sessionId,
                                           requestedIds: nextIds,
                                           token: token,
                                           generation: generation,
                                           pagePass: pagePass,
                                           readOrder: readOrder,
                                           eventWatermarks: eventWatermarks,
                                           client: client,
                                           outcome: .success(rows))
                return rows
            } catch {
                await finishWorkerRowBatch(sessionId: sessionId,
                                           requestedIds: nextIds,
                                           token: token,
                                           generation: generation,
                                           pagePass: pagePass,
                                           readOrder: readOrder,
                                           eventWatermarks: eventWatermarks,
                                           client: client,
                                           outcome: .failure(error))
                throw error
            }
        }
        workerWindows[sessionId]?.pageRead = (token: token, task: task,
                                                ids: nextIds, pagePass: pagePass)
        _ = try? await task.value
        return issuedToWire
    }

    /// Complete one pagination batch once, fenced by connection, pagination
    /// pass and read generation — never by exact ordering equality, so an
    /// independent eviction cannot swallow disjoint successful rows, while
    /// resurrection of the evicted id itself is fenced per-id inside
    /// `applyWorkerRowsPage` through live ordering membership.
    private func finishWorkerRowBatch(sessionId: String,
                                      requestedIds: [String],
                                      token: UUID,
                                      generation: Int,
                                      pagePass: Int,
                                      readOrder: Int,
                                      eventWatermarks: [String: Int],
                                      client: any ServerConnection,
                                      outcome: Result<[Wire.WorkerRow], Error>) async {
        if workerWindowPageReadTasks[sessionId]?.token == token {
            workerWindows[sessionId]?.pageRead = nil
        }
        if workerWindowPageInFlight[sessionId] == token {
            workerWindows[sessionId]?.pageInFlight = nil
        }
        guard self.client === client,
              workerDetailAuthorized(sessionId: sessionId),
              (workerWindowGenerations[sessionId] ?? 0) == generation,
              (workerWindowPagePass[sessionId] ?? 0) == pagePass else { return }
        switch outcome {
        case let .success(rows):
            applyWorkerRowsPage(sessionId: sessionId,
                                requestedIds: requestedIds,
                                rows: rows,
                                bodyOrder: readOrder)
            // Events landing behind this dispatch owe exactly one trailing
            // refresh per still-member covered id, read after the apply so
            // proven removals of this very reply are already honored.
            let currentSerials = workerWindowEventSerials[sessionId] ?? [:]
            let membership = workerWindowOrderMembership[sessionId] ?? []
            for taskId in requestedIds {
                let watermark = eventWatermarks[taskId] ?? 0
                guard (currentSerials[taskId] ?? 0) > watermark,
                      membership.contains(taskId),
                      workerWindowRowFailedIds[sessionId]?.contains(taskId) != true
                else { continue }
                if workerPanelVisible(sessionId: sessionId), let client = self.client {
                    _ = startWorkerRowRead(sessionId: sessionId,
                                           requestedIds: [taskId],
                                           client: client)
                } else if workerPanelMounted(sessionId: sessionId) {
                    workerWindows[sessionId]?.recordOccludedReads([taskId])
                }
            }
        case let .failure(error):
            if error is CancellationError { return }
            var transportDead = false
            if case KernelError.disconnected = error { transportDead = true }
            if case KernelError.timedOut = error { transportDead = true }
            if transportDead {
                socketDropped(client)
                return
            }
            let membership = workerWindowOrderMembership[sessionId] ?? []
            var outstanding = workerWindowPageFailed[sessionId] ?? []
            for taskId in requestedIds where !outstanding.contains(taskId) {
                outstanding.append(taskId)
            }
            outstanding.removeAll {
                !membership.contains($0) || workerWindowRows[sessionId]?[$0] != nil
            }
            if outstanding.isEmpty {
                workerWindows[sessionId]?.pageFailed = nil
                clearWorkerWindowPageError(sessionId: sessionId)
            } else {
                workerWindows[sessionId]?.pageFailed = outstanding
                setWorkerWindowPageError(sessionId: sessionId,
                                         text: workerWindowFailureText(
                                            title: "Workers 分页读取失败", error: error))
            }
        }
    }

    /// Placeholder tap on exactly one row: the read carries this id itself
    /// and never degenerates into the next sequential batch — the distant
    /// VoiceOver focus point read shares this funnel.
    public func loadWorkerRow(sessionId: String, taskId: String) async {
        guard !Task.isCancelled,
              let client,
              workerDetailAuthorized(sessionId: sessionId),
              workerWindowOrderMembership[sessionId]?.contains(taskId) == true else { return }
        if let pending = workerRowReadTasks[sessionId]?[taskId] {
            _ = try? await pending.task.value
            return
        }
        if let read = startWorkerRowRead(sessionId: sessionId,
                                         requestedIds: [taskId],
                                         client: client) {
            _ = try? await read.value
        }
    }

    /// Explicit retry of the latest failed workers-panel operation: a
    /// failed pagination batch re-reads exactly its outstanding ids, a
    /// failed window re-reads the window — never both, never implicit.
    public func retryWorkersPanelRead(sessionId: String) async {
        guard let client,
              workerDetailAuthorized(sessionId: sessionId) else { return }
        if workerWindowPageFailed[sessionId]?.isEmpty == false {
            await loadMoreWorkerRows(sessionId: sessionId)
            return
        }
        if let inFlight = workerWindowInFlight[sessionId] {
            await inFlight.task.value
            return
        }
        if let read = startWorkerWindowRead(sessionId: sessionId, client: client) {
            await read.value
        }
    }

    /// Explicit retry of one row's sticky read failure — the only way a
    /// failed row is ever re-read.
    public func retryWorkerRow(sessionId: String, taskId: String) async {
        guard workerWindowRowFailedIds[sessionId]?.contains(taskId) == true,
              let client,
              workerDetailAuthorized(sessionId: sessionId) else { return }
        await loadWorkerRow(sessionId: sessionId, taskId: taskId)
    }

    /// Entry and pull-to-refresh are ONE `worker/window(rows:30)` through
    /// the single-flight funnel: repeated callers coalesce into the
    /// in-flight read, and a completed pass re-reads on the next genuine
    /// entry — the pass's truth is the server's complete ordering plus
    /// its leading rows, never the whole `worker/list` table. `force` is
    /// the pull-to-refresh spelling of the same entry read.
    public func loadWorkersPanel(sessionId: String, force: Bool = false) async {
        guard let client,
              workerDetailAuthorized(sessionId: sessionId),
              // A covered-but-mounted panel reads nothing: the re-exposure
              // replay is its only way back in. Unmounted callers (tests,
              // the pre-mount cold open) keep the established entry path.
              workerPanelVisible(sessionId: sessionId)
                  || !workerPanelMounted(sessionId: sessionId) else { return }
        // An in-flight read satisfies this demand only when it carries
        // content itself: a zero-row membership check in flight answers
        // nothing about row bodies, so the refresh waits it out and then
        // issues its own window(rows:30) — a pull-to-refresh is never
        // silently absorbed by a reconcile.
        _ = ensureWorkerWindowUnit(sessionId)
        let callGeneration = workerWindowGenerations[sessionId] ?? 0
        let startedMounted = workerPanelMounted(sessionId: sessionId)
        if let inFlight = workerWindowInFlight[sessionId] {
            await inFlight.task.value
            if inFlight.rows > 0 { return }
            // The wait may span the panel's death: a caller whose surface
            // was unmounted mid-wait — or whose pass generation turned —
            // owes nothing and must never fire the window after the fact.
            if startedMounted, !workerPanelMounted(sessionId: sessionId) { return }
            if (workerWindowGenerations[sessionId] ?? 0) != callGeneration { return }
        }
        guard let client = self.client,
              workerDetailAuthorized(sessionId: sessionId),
              workerPanelVisible(sessionId: sessionId)
                  || !workerPanelMounted(sessionId: sessionId) else { return }
        if let read = startWorkerWindowRead(sessionId: sessionId, client: client) {
            await read.value
        }
    }

    /// worker/queued|started|finished|failed accepted as new, while the
    /// panel surface is live. The pass's ordering is immutable: a genuinely
    /// new task id joins at the head and is point-read once; everything
    /// else refreshes its row in place. Hidden panels do nothing — their
    /// closed pass is superseded by the next entry's fresh window anyway.
    /// An id the ordering cannot know at all (a non-queued event of an
    /// unlisted task) is membership uncertainty: it owes the one coalesced
    /// zero-row reconcile instead of a blind head insertion.
    func workerWindowLifecycle(sessionId: String, taskId: String, kind: String) {
        workerWindows[sessionId]?.tickEventClock()
        let serial = workerWindowEventClocks[sessionId] ?? 0
        var serials = workerWindowEventSerials[sessionId] ?? [:]
        serials[taskId] = serial
        workerWindows[sessionId]?.eventSerials = serials
        // Serials above already stamped: they are the trailing-refresh
        // watermarks of every in-flight and future read, even while the
        // panel is covered or the first window has not landed yet.
        guard workerPanelMounted(sessionId: sessionId),
              workerDetailAuthorized(sessionId: sessionId),
              client != nil else { return }
        let exposed = workerPanelVisible(sessionId: sessionId)
        let membership = workerWindowOrderMembership[sessionId]
            ?? Set(workerWindowOrders[sessionId] ?? [])
        if !membership.contains(taskId) {
            if kind == "worker/queued" {
                // New ids are newest by definition: head insertion of the
                // pass is the only permitted ordering mutation, and the
                // row is point-read exactly once. The addition stamp lands
                // even while the entry window is still on the wire: that
                // window was dispatched before this fact, so its otherwise
                // authoritative ordering must not swallow the new task.
                // Coverage suppresses only the READ, never the bookkeeping.
                workerWindowFactClock += 1
                var additions = workerWindowAdditionSerials[sessionId] ?? [:]
                additions[taskId] = workerWindowFactClock
                workerWindows[sessionId]?.additionSerials = additions
                var order = workerWindowOrders[sessionId] ?? []
                if !order.contains(taskId) {
                    order.insert(taskId, at: 0)
                    workerWindows[sessionId]?.order = order
                    workerWindowOrdersWriteSignal.send()
                    var membershipNow = workerWindowOrderMembership[sessionId] ?? Set(order)
                    membershipNow.insert(taskId)
                    workerWindows[sessionId]?.orderMembership = membershipNow
                }
                publishWorkerWindowProjection(sessionId: sessionId)
                advanceWorkerWindowLayoutStamp(sessionId: sessionId)
                workerWindows[sessionId]?.markOptimisticHead(taskId)
                if exposed, let client {
                    _ = startWorkerRowRead(sessionId: sessionId,
                                           requestedIds: [taskId],
                                           client: client)
                } else {
                    workerWindows[sessionId]?.recordOccludedReads([taskId])
                }
            } else {
                // Non-queued unknown id: durable membership uncertainty.
                // The read clock of this recording is the verdict clock —
                // a window containing the id proves membership, a window
                // dispatched after the recording proves absence, and
                // anything else owes the one coalesced zero-row check.
                // This fires even with NO established ordering: the cold
                // entry window in flight is exactly the case the verdict
                // must survive.
                var uncertain = workerWindowUncertainIds[sessionId] ?? [:]
                uncertain[taskId] = max(uncertain[taskId] ?? 0, workerWindowReadClock)
                workerWindows[sessionId]?.uncertainIds = uncertain
                // With an established pass no window need be imminent:
                // the demand itself is the resolution path. During the
                // cold first window the install-time verdict decides —
                // a window containing the id proves membership without
                // spending the zero-row check.
                if workerWindowOrders[sessionId] != nil {
                    reconcileWorkerWindowMembership(sessionId: sessionId)
                }
            }
            return
        }
        // A member's lifecycle never moves it: one in-place targeted
        // update, coalescing into any read already covering the id — a
        // covering page bills it and owes the trailing refresh on its own
        // completion. A failed row is frozen: the event serials still
        // stamp, but only the row's explicit retry ever reads it again.
        // While covered the read is a recorded obligation instead.
        guard workerWindowRowFailedIds[sessionId]?.contains(taskId) != true,
              !workerWindowReadCovers(sessionId: sessionId, taskId: taskId) else { return }
        if exposed, let client {
            _ = startWorkerRowRead(sessionId: sessionId,
                                   requestedIds: [taskId],
                                   client: client)
        } else {
            workerWindows[sessionId]?.recordOccludedReads([taskId])
        }
    }

    /// undo/replacement snapshot boundary and the unknown-id membership
    /// uncertainty share one demand record: a mounted panel — exposed or
    /// covered, with or without an established pass — owes exactly one
    /// coalesced zero-row membership check once it CAN be served, then
    /// targeted re-reads of the visible rows, open tasks and discoveries.
    /// The demand is durable: a cold entry window in flight never makes
    /// it vanish, occlusion only defers the service, and a fully hidden
    /// panel records nothing because its re-entry re-reads the pass whole.
    func reconcileWorkerWindowMembership(sessionId: String) {
        guard workerPanelMounted(sessionId: sessionId),
              workerDetailAuthorized(sessionId: sessionId) else { return }
        workerWindows[sessionId]?.tickReconcileDemand()
        kickWorkerReconcileService(sessionId: sessionId)
    }

    /// Starts the coalesced reconcile loop when every service precondition
    /// holds — exposed surface, established pass, live grant. Window
    /// completion and re-exposure are the other two kick sites: demand
    /// recorded before them is served exactly here, never dropped.
    private func kickWorkerReconcileService(sessionId: String) {
        guard workerPanelVisible(sessionId: sessionId),
              workerWindowOrders[sessionId] != nil,
              workerDetailAuthorized(sessionId: sessionId),
              client != nil,
              workerWindowReconcileTasks[sessionId] == nil else { return }
        // The slot carries a NON-REUSABLE token (§5.5.3): the loop
        // re-validates unit existence and token ownership after EVERY
        // await, so a cancelled teardown loop can neither write into the
        // scope again nor clear a replacement reconcile's slot.
        let token = UUID()
        let task = Task { [weak self] in
            guard let self else { return }
            defer {
                if self.workerWindows[sessionId]?.reconcile?.token == token {
                    self.workerWindows[sessionId]?.reconcile = nil
                }
            }
            while true {
                guard !Task.isCancelled,
                      self.workerWindows[sessionId]?.reconcile?.token == token else { return }
                let demand = self.workerWindowReconcileDemands[sessionId] ?? 0
                let covered = self.workerWindowReconcileCovered[sessionId] ?? 0
                guard demand > covered,
                      self.workerPanelVisible(sessionId: sessionId),
                      self.workerWindowOrders[sessionId] != nil,
                      self.workerDetailAuthorized(sessionId: sessionId),
                      let client = self.client else { return }
                if let windowRead = self.workerWindowInFlight[sessionId] {
                    await windowRead.task.value
                }
                // The demand is consumed ONLY here — after the wait, with
                // exposure and authorization re-proven, immediately before
                // the zero-row window actually dispatches. Advancing the
                // cover mark any earlier would let an occlusion during the
                // joined window swallow the reconcile entirely.
                guard !Task.isCancelled,
                      self.workerWindows[sessionId]?.reconcile?.token == token,
                      self.workerPanelVisible(sessionId: sessionId),
                      self.workerDetailAuthorized(sessionId: sessionId),
                      (self.workerWindowReconcileDemands[sessionId] ?? 0) == demand else { continue }
                workerWindows[sessionId]?.reconcileCovered = demand
                // Membership truth BEFORE this reconcile's zero-row window:
                // members the window introduces are newly discovered and
                // join the targeted reads exactly like the visible ones —
                // a placeholder never lingers for a row the reconcile
                // itself proved to exist.
                let priorMembership = self.workerWindowOrderMembership[sessionId]
                    ?? Set(self.workerWindowOrders[sessionId] ?? [])
                if let read = self.startWorkerWindowRead(sessionId: sessionId, rows: 0, client: client) {
                    await read.value
                }
                guard !Task.isCancelled,
                      self.workerWindows[sessionId]?.reconcile?.token == token else { return }
                // The reconcile is one zero-row membership check followed by
                // targeted re-reads of exactly the visible rows, the open
                // tasks and the newly discovered members — deduped against
                // anything already in flight, in consecutive batches of at
                // most 50. If coverage began while the check was on the
                // wire the reads do NOT fire hidden: the targets join the
                // occluded backlog and replay on re-exposure.
                var targets: [String] = []
                var seen = Set<String>()
                let membership = self.workerWindowOrderMembership[sessionId] ?? []
                let failedRows = self.workerWindowRowFailedIds[sessionId] ?? []
                let newlyDiscovered = membership.subtracting(priorMembership)
                for taskId in (self.workerWindowVisibleRows[sessionId] ?? [])
                    .union(self.openWorkerTasks[sessionId] ?? [])
                    .union(newlyDiscovered)
                where membership.contains(taskId)
                    && !failedRows.contains(taskId)
                    && seen.insert(taskId).inserted {
                    targets.append(taskId)
                }
                targets.sort()
                guard !targets.isEmpty else { continue }
                guard self.workerPanelVisible(sessionId: sessionId) else {
                    if self.workerPanelMounted(sessionId: sessionId) {
                        workerWindows[sessionId]?.recordOccludedReads(targets)
                    }
                    continue
                }
                self.startWorkerRowReads(sessionId: sessionId,
                                         requestedIds: targets,
                                         client: client)
            }
        }
        workerWindows[sessionId]?.reconcile = (token: token, task: task)
    }

    /// Drop every worker-window fact of these sessions: revocation,
    /// identity teardown and connection loss paths. Nothing of the old
    /// scope may survive into a re-grant.
    /// Drop every worker-window fact of these sessions: revocation,
    /// identity teardown and connection loss paths. Nothing of the old
    /// scope may survive into a re-grant. The order is the fixed unit
    /// teardown (§5.5.1/§5.5.3): the unit leaves the dictionary FIRST —
    /// no re-entrant code and no late reply can observe or satisfy it
    /// from then on — and only then is every Task it held cancelled:
    /// the window read, every targeted row read, the pagination batch
    /// AND the reconcile loop, which the baseline dropped without
    /// cancelling, letting a dead scope's loop keep writing.
    private func dropWorkerWindowState(sessions ids: some Collection<String>) {
        var touched = false
        for sessionId in ids {
            guard let unit = workerWindows.removeValue(forKey: sessionId) else { continue }
            touched = true
            for cancel in unit.teardownTasks() {
                cancel()
            }
        }
        if touched {
            workerWindowOrdersWriteSignal.send()
            workerWindowRowsWriteSignal.send()
        }
    }

    // MARK: read-only inspector panels (iphone-chat-mac-parity-1126)

    /// Panel data is real RPC data only. Empty/null values are meaningful
    /// answers; errors are exposed in panelErrors instead of substituting
    /// demo rows.
    @Published public var panelData: [String: [String: JSONValue]] = [:]
    @Published public var panelErrors: [String: [String: String]] = [:]
    @Published public var panelLoading: [String: Set<String>] = [:]
    private var panelRequests: [String: PanelOperation] = [:]

    /// Every panel request carries a NON-REUSABLE operation token:
    /// dropProject/re-grant clears the token map, and a pre-revocation
    /// reply can never match a post-regrant request even when both are
    /// the first request of their generation (generation counters alone
    /// restart at 1 and are ABA-unsafe — the UUID can never repeat).
    private struct PanelOperation: Equatable {
        var generation: Int
        var token: UUID
    }

    private func panelBegin(_ sessionId: String, _ panel: String) -> PanelOperation {
        let key = sessionId + ":" + panel
        let operation = PanelOperation(
            generation: (panelRequests[key]?.generation ?? 0) + 1,
            token: UUID())
        panelRequests[key] = operation
        var loading = panelLoading[sessionId] ?? []
        loading.insert(panel)
        panelLoading[sessionId] = loading
        return operation
    }

    private func panelEnd(_ sessionId: String, _ panel: String,
                          generation: PanelOperation, value: JSONValue?, error: String?) {
        let key = sessionId + ":" + panel
        guard panelRequests[key] == generation else { return }
        var loading = panelLoading[sessionId] ?? []
        loading.remove(panel)
        panelLoading[sessionId] = loading
        var data = panelData[sessionId] ?? [:]
        var errors = panelErrors[sessionId] ?? [:]
        if let value { data[panel] = value; errors.removeValue(forKey: panel) }
        if let error { errors[panel] = error }
        panelData[sessionId] = data
        panelErrors[sessionId] = errors
    }

    private func requestPanel(_ client: any ServerConnection,
                              method: String, params: JSONValue?) async throws -> JSONValue {
        try await client.request(method: method, params: params)
    }

    public func loadWorkerDetail(sessionId: String, taskId: String, force: Bool = false) async {
        guard let client else { return }
        let panel = "worker:" + taskId
        // Same-key sharing: repeated taps/collapse-expand never issue a
        // second in-flight RPC, and an unstaled cached detail re-opens
        // with zero requests (§1.3/§6).
        if panelLoading[sessionId]?.contains(panel) == true { return }
        let detailStale = staleWorkerCache.contains(sessionId)
            || staleWorkerDetails[sessionId]?.contains(taskId) == true
        if !force, !detailStale, panelData[sessionId]?[panel] != nil { return }
        let generation = panelBegin(sessionId, panel)
        do {
            let value = try await requestPanel(
                client, method: "worker/get",
                params: JSONValue.object([
                    "sessionId": .string(sessionId),
                    "taskId": .string(taskId)
                ]))
            guard self.client === client else { return }
            panelEnd(sessionId, panel, generation: generation, value: value, error: nil)
            staleWorkerDetails[sessionId]?.remove(taskId)
        } catch {
            guard self.client === client else { return }
            panelEnd(sessionId, panel, generation: generation, value: nil,
                     error: error.localizedDescription)
        }
    }

    public func loadPlansPanel(sessionId: String, force: Bool = false) async {
        guard let client, let projectKey = projectOf[sessionId] else { return }
        if panelLoading[sessionId]?.contains("plans") == true { return }
        // Entering the panel or a manual refresh ALWAYS revalidates the
        // manifest in the background (single-flight) — the cached list
        // keeps rendering meanwhile; only body READS are stamp-gated.
        // `force` additionally bypasses nothing here because the list
        // itself is what revalidates (body force is per-plan).
        let generation = panelBegin(sessionId, "plans")
        do {
            let value = try await requestPanel(
                client, method: "plans/list",
                params: JSONValue(encoding: Wire.PlansListParams(projectKey: projectKey)))
            guard self.client === client else { return }
            panelEnd(sessionId, "plans", generation: generation, value: value, error: nil)
            // Deleted plans lose their body caches and stamps; changed
            // ones keep the OLD stamp so the next expansion refetches
            // exactly once against the new list truth.
            let listed = Set((value.array ?? []).compactMap { $0["name"]?.string })
            if var stamps = planBodyStamps[sessionId] {
                for name in stamps.keys where !listed.contains(name) {
                    stamps.removeValue(forKey: name)
                    var data = panelData[sessionId] ?? [:]
                    data.removeValue(forKey: "plan:" + name)
                    panelData[sessionId] = data
                }
                planBodyStamps[sessionId] = stamps
            }
        } catch {
            guard self.client === client else { return }
            panelEnd(sessionId, "plans", generation: generation, value: nil,
                     error: error.localizedDescription)
        }
    }

    /// Manifest stamp (modifiedMs, bytes) the cached plan BODY was
    /// fetched under — comparing the body against the newest list is
    /// only meaningful when the body's own version is recorded; a
    /// changed stamp refetches expanded bodies exactly once, and a
    /// deleted entry drops its cache (review §5).
    private var planBodyStamps: [String: [String: (Double, Double)]] = [:]
    /// Worker detail ids whose cached body predates the last
    /// subscription break: they refetch once on the next expansion.
    private var staleWorkerDetails: [String: Set<String>] = [:]
    /// Stamp of the newest list generation per session — replies of a
    /// superseded list never rewrite body stamps (ABA guard).
    private var planListGeneration: [String: Int] = [:]

    public func loadPlanText(sessionId: String, name: String, force: Bool = false) async {
        guard let client, let projectKey = projectOf[sessionId] else { return }
        let panel = "plan:" + name
        if panelLoading[sessionId]?.contains(panel) == true { return }
        // Manifest gate: an unchanged stamp + cached body means ZERO
        // body RPCs (§6.1); the stamp revalidates when the plans list
        // refreshes (panel entry/manual refresh), not on every collapse.
        let currentEntry = (panelData[sessionId]?["plans"]?.array ?? [])
            .first(where: { $0["name"]?.string == name })
        if !force,
           let entry = currentEntry,
           let modified = entry["modifiedMs"]?.number,
           let bytes = entry["bytes"]?.number,
           planBodyStamps[sessionId]?[name]?.0 == modified,
           planBodyStamps[sessionId]?[name]?.1 == bytes,
           panelData[sessionId]?[panel] != nil { return }
        let generation = panelBegin(sessionId, panel)
        do {
            let value = try await requestPanel(
                client, method: "plans/read",
                params: JSONValue(encoding: Wire.PlansReadParams(projectKey: projectKey, name: name)))
            guard self.client === client else { return }
            panelEnd(sessionId, panel, generation: generation, value: value, error: nil)
            if let entry = currentEntry,
               let modified = entry["modifiedMs"]?.number,
               let bytes = entry["bytes"]?.number {
                var stamps = planBodyStamps[sessionId] ?? [:]
                stamps[name] = (modified, bytes)
                planBodyStamps[sessionId] = stamps
            }
        } catch {
            guard self.client === client else { return }
            panelEnd(sessionId, panel, generation: generation, value: nil,
                     error: error.localizedDescription)
        }
    }

    public func loadContextPanel(sessionId: String, force: Bool = false) async {
        // `context/summary` is the only read (v8: the report is a local
        // document; remote clients read the summary). Todos are NOT an RPC — the
        // desktop reads them from the snapshot + workingState/changed
        // events the engine already holds; `context/workingState` is
        // local-only by design (iphone-chat-mac-parity-1126 errata).
        guard let client else { return }
        if panelLoading[sessionId]?.contains("context") == true { return }
        // Visibility triggers always fetch once (panel entry, one
        // turn/finished, manual refresh): the report is never an
        // always-valid cache. The old data keeps RENDERING while this
        // refresh is in flight — loading never hides it.
        let generation = panelBegin(sessionId, "context")
        do {
            let report = try await requestPanel(
                client, method: "context/summary",
                params: JSONValue(encoding: Wire.ContextReportParams(sessionId: sessionId)))
            guard self.client === client else { return }
            panelEnd(sessionId, "context", generation: generation, value: report, error: nil)
        } catch {
            guard self.client === client else { return }
            panelEnd(sessionId, "context", generation: generation, value: nil,
                     error: error.localizedDescription)
        }
    }

    /// Panel state lifetime is the CONNECTION and the PROJECT (errata):
    /// a dropped socket, unpairing or a revoked project invalidates every
    /// in-flight request generation and drops cached data — a late reply
    /// can never land in a newer connection's panel.
    private func clearPanelState() {
        panelRequests = [:]
        panelData = [:]
        panelErrors = [:]
        panelLoading = [:]
        workerDetailRevisionsInFlight = [:]
    }

    private func clearPanelState(sessions droppedSessions: [String]) {
        for sessionId in droppedSessions {
            panelData.removeValue(forKey: sessionId)
            panelErrors.removeValue(forKey: sessionId)
            panelLoading.removeValue(forKey: sessionId)
            for key in panelRequests.keys where key.hasPrefix(sessionId + ":") {
                panelRequests.removeValue(forKey: key)
            }
            workerDetailRevisionsInFlight = workerDetailRevisionsInFlight.filter {
                !$0.key.hasPrefix(sessionId + "/")
            }
        }
    }

    public func loadMemoryPanel(sessionId: String, force: Bool = false) async {
        guard let client else { return }
        if panelLoading[sessionId]?.contains("memory") == true { return }
        if !force, !staleMemoryCache.contains(sessionId),
           panelData[sessionId]?["memory"] != nil { return }
        staleMemoryCache.remove(sessionId)
        let generation = panelBegin(sessionId, "memory")
        do {
            let value = try await requestPanel(
                client, method: "memory/list",
                params: JSONValue(encoding: Wire.MemoryListParams(sessionId: sessionId)))
            guard self.client === client else { return }
            panelEnd(sessionId, "memory", generation: generation, value: value, error: nil)
        } catch {
            guard self.client === client else { return }
            panelEnd(sessionId, "memory", generation: generation, value: nil,
                     error: error.localizedDescription)
        }
    }

    public func loadMemoryEntry(sessionId: String, ref: String, force: Bool = false) async {
        guard let client else { return }
        let panel = "memory:" + ref
        if panelLoading[sessionId]?.contains(panel) == true { return }
        if !force, !staleMemoryCache.contains(sessionId),
           panelData[sessionId]?[panel] != nil { return }
        let generation = panelBegin(sessionId, panel)
        do {
            let value = try await requestPanel(
                client, method: "memory/show",
                params: JSONValue(encoding: Wire.MemoryShowParams(sessionId: sessionId, id: ref)))
            guard self.client === client else { return }
            panelEnd(sessionId, panel, generation: generation, value: value, error: nil)
        } catch {
            guard self.client === client else { return }
            panelEnd(sessionId, panel, generation: generation, value: nil,
                     error: error.localizedDescription)
        }
    }

    public func searchMemoryPanel(sessionId: String, query: String) async {
        guard let client else { return }
        let trimmed = query.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else {
            await loadMemoryPanel(sessionId: sessionId)
            return
        }
        // Search results are keyed BY QUERY and never overwrite the
        // plain list cache (§6.2) — going back to the list is zero-RPC.
        let panel = "memory:search:" + trimmed
        if panelLoading[sessionId]?.contains(panel) == true { return }
        let generation = panelBegin(sessionId, panel)
        do {
            let value = try await requestPanel(
                client, method: "memory/search",
                params: JSONValue(encoding: Wire.MemorySearchParams(sessionId: sessionId, query: trimmed)))
            guard self.client === client else { return }
            panelEnd(sessionId, panel, generation: generation, value: value, error: nil)
        } catch {
            guard self.client === client else { return }
            panelEnd(sessionId, panel, generation: generation, value: nil,
                     error: error.localizedDescription)
        }
    }

    /// Leaving the chat / backgrounding only detaches (§8.2): the daemon
    /// keeps the session and its turn running.
    public func detach() {
        notifyTask?.cancel()
        client?.detach()
        client = nil
        phase = .unreachable("已断开")
    }
}

extension Wire.QuestionKey {
    /// A `taskId|generation|requestId` string for PendingOp records.
    var storageId: String { "\(taskId)|\(generation)|\(requestId)" }
    /// When the engine lacks the address (e.g. pending resend after a
    /// fresh attach), the key itself carries it.
    var addressIfSelf: Wire.WorkerAddress {
        Wire.WorkerAddress(taskId: taskId, generation: generation)
    }
}

public struct OlderInputTicket: Sendable {
    public enum Kind: Sendable {
        case touch, voScroll, voFocus
    }
    public let surface: AppModel.TranscriptSurfaceToken
    public let generation: Int
    public let kind: Kind

    public init(surface: AppModel.TranscriptSurfaceToken,
                generation: Int, kind: Kind) {
        self.surface = surface
        self.generation = generation
        self.kind = kind
    }
}

/// Cold-start notification tap staging (library, headless-testable).
/// A tap can arrive in the same runloop turn as process start, before
/// ANY model exists; the delegate must never depend on the model being
/// installed. Taps cache HERE until `install` replays them into the
/// model — the validation/consumption rules are identical for cold and
/// warm taps (project-list then session-list verification, at most one
/// navigation per tap).
public enum NotificationTapBus {
    private static var cached: [(projectKey: String, sessionId: String)] = []
    private static let lock = NSLock()

    /// Stages a tap: handed to the live model when one exists, cached
    /// otherwise. Never dropped silently.
    public static func stage(projectKey: String, sessionId: String, model: AppModel?) {
        lock.lock()
        if let model {
            lock.unlock()
            Task { @MainActor in
                model.stageNotificationTap(projectKey: projectKey, sessionId: sessionId)
            }
            return
        }
        cached.append((projectKey, sessionId))
        lock.unlock()
    }

    /// Replays every cached tap into the freshly installed model —
    /// exactly once, in arrival order.
    public static func install(model: AppModel) {
        lock.lock()
        let replay = cached
        cached.removeAll()
        lock.unlock()
        for tap in replay {
            Task { @MainActor in
                model.stageNotificationTap(projectKey: tap.projectKey, sessionId: tap.sessionId)
            }
        }
    }

    /// Test-only: taps absorbed while no model existed.
    public static var pendingCount: Int {
        lock.lock()
        defer { lock.unlock() }
        return cached.count
    }
}

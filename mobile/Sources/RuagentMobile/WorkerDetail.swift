import Foundation
import RuagentCore

/// Worker fullscreen detail state (iphone-loading-design-20261203 §5/§6,
/// step §8.2). Everything here is pure data + pure transitions so the
/// interleavings (in-flight get vs. lifecycle events, A→B fast switch,
/// non-terminal late replies) are direct unit-test targets; the AppModel
/// extension in AppModel.swift wires them to the real connection.

/// The fullscreen's three fixed pages.
public enum WorkerDetailTab: String, Sendable, Equatable {
    case delegation
    case activity
    case result

    public var title: String {
        switch self {
        case .delegation: return "委派"
        case .activity: return "活动"
        case .result: return "结果"
        }
    }
}

/// Where the fullscreen's initial page stands for one task.
public enum WorkerTabSelection: Equatable, Sendable {
    /// No successful detail read yet and no status evidence: render
    /// 委派 without committing — the FIRST successful get performs the
    /// initial pick (unless the user already chose manually).
    case unset
    /// The automatic initial pick ran (or is running) and selected
    /// this page.
    case auto(WorkerDetailTab)
    /// The user chose this page: status changes and late detail reads
    /// never move it again.
    case manual(WorkerDetailTab)

    public var tab: WorkerDetailTab? {
        switch self {
        case .unset: return nil
        case let .auto(tab), let .manual(tab): return tab
        }
    }
}

/// Pure page logic (§5 选页).
public enum WorkerDetailLogic {
    /// Terminal in every vocabulary the wire uses: the record's
    /// TaskStatus (camelCase) and the embedded work_agent result
    /// (snake_case). Sources never disagree once mapped through here;
    /// an unknown value is NOT terminal — guessing terminal on unknown
    /// input would hide a running worker forever.
    public static func isTerminalStatus(_ status: String?) -> Bool {
        guard let status, !status.isEmpty else { return false }
        switch status {
        case "completed", "failed", "needsReview", "needs_review",
             "interrupted", "abandoned", "cancelled", "finished",
             "unknown", "error":
            return true
        default:
            return false
        }
    }

    /// Queued/pending is NOT yet running: its first page is the
    /// delegation. Anything actually producing output — running /
    /// working / waiting — opens on the activity page.
    public static func isRunningStatus(_ status: String?) -> Bool {
        guard let status, !status.isEmpty else { return false }
        return ["running", "working", "waiting for your input"].contains(status)
    }

    /// First-open page from the best available status evidence and the
    /// question state. nil/unknown status means "no evidence": the
    /// caller leaves the selection unset and waits for the first
    /// successful detail read instead of guessing.
    public static func initialTab(
        hasPendingQuestion: Bool,
        status: String?
    ) -> WorkerDetailTab? {
        if hasPendingQuestion { return .activity }
        if isTerminalStatus(status) { return .result }
        if isRunningStatus(status) { return .activity }
        if status == "queued" || status == "pending" { return .delegation }
        return nil
    }
}

/// One closed activity segment (§6 分段，不清除). Rows are identified by
/// (segment id, index inside it); segments only ever append.
public struct WorkerActivitySegment: Equatable, Sendable {
    public enum Kind: String, Equatable, Sendable {
        /// A new round (`worker/queued`) of the SAME taskId started: the
        /// previous round's already-received entries close as 上一轮.
        case previousRound
        /// The subscription broke or the engine died (reconnect, drop,
        /// leave): the entries received before the break close as
        /// 重连前. The breakpoint says the two sides may overlap or
        /// have a gap.
        case reconnect
    }

    public var id: Int
    /// The stream identity the rows carried while they were LIVE:
    /// allocated when the stream opened, stamped here at close — a row
    /// is the same `s<streamId>:<index>` across the boundary.
    public var streamId: Int
    public var kind: Kind
    public var entries: [Wire.WorkerActivityEntry]
    /// The segment's own truncation fact, captured when it CLOSED:
    /// true = the host said this stream was cut to its in-memory bound;
    /// nil = the daemon never sent the flag (unknown, not false).
    public var truncated: Bool?

    public init(id: Int, streamId: Int? = nil, kind: Kind,
                entries: [Wire.WorkerActivityEntry],
                truncated: Bool? = nil) {
        self.id = id
        self.streamId = streamId ?? id
        self.kind = kind
        self.entries = entries
        self.truncated = truncated
    }

    public var title: String {
        switch kind {
        case .previousRound: return "上一轮"
        case .reconnect: return "重连前"
        }
    }
}

/// Per-(session, task) closed-segment archive. The OPEN segment is never
/// stored here — it is the live engine's entries rendered directly, so
/// nothing is ever copied twice or dropped. Archive entries close ONLY
/// through the honest boundaries: re-queue (accepted event), reconnect/
/// resync, engine discard.
public struct WorkerArchive: Equatable, Sendable {
    public private(set) var segments: [WorkerActivitySegment] = []
    private var nextId = 1

    public init() {}

    /// Close `entries` (non-empty) as a new segment at the end. Empty
    /// content closes nothing — an empty segment would be a false claim
    /// that something was received.
    public mutating func close(kind: WorkerActivitySegment.Kind,
                               entries: [Wire.WorkerActivityEntry],
                               truncated: Bool? = nil,
                               streamId: Int? = nil) {
        guard !entries.isEmpty else { return }
        segments.append(WorkerActivitySegment(
            id: nextId, streamId: streamId, kind: kind,
            entries: entries, truncated: truncated))
        nextId += 1
    }
}

/// The decoded `worker/get` reply, installed ONCE at receive time
/// (never re-decoded per render): typed detail plus the raw value for
/// the backend record. A reply that does not decode is an ERROR, never
/// an empty task.
public struct WorkerDetailData: Equatable, Sendable {
    public var detail: Wire.TaskDetail
    public var raw: JSONValue

    public static func == (lhs: WorkerDetailData, rhs: WorkerDetailData) -> Bool {
        lhs.raw == rhs.raw
    }

    public init(detail: Wire.TaskDetail, raw: JSONValue) {
        self.detail = detail
        self.raw = raw
    }

    public static func decode(_ raw: JSONValue) throws -> WorkerDetailData {
        struct ShapeError: Error, LocalizedError {
            var errorDescription: String? { "回复缺少任务记录主体" }
        }
        let detail = try raw.decode(Wire.TaskDetail.self)
        // `TaskDetail`'s fields are lenient-optional in the wire type,
        // so a malformed or foreign reply can decode to an all-nil
        // shell — indistinguishable from "no content" unless validated.
        // The summary+taskId is the record's identity; its absence is
        // a DECODE failure and must surface as one.
        guard detail.summary?.taskId != nil else { throw ShapeError() }
        return WorkerDetailData(detail: detail, raw: raw)
    }
}

/// Per-task fullscreen detail entry.
public struct WorkerDetailEntry: Equatable, Sendable {
    /// The decoded worker/get last installed. Never overwritten by a
    /// NON-terminal reply once a terminal fact is observed anywhere
    /// (live event or installed detail).
    public var data: WorkerDetailData?
    /// RPC/decode failure of the last completed fetch. A decode failure
    /// is shown as an error with the server's answer summarized — it is
    /// never rendered as "no content".
    public var error: String?
    /// Data exists but a lifecycle event dirtied it mid-flight and the
    /// trailing read has not caught up yet.
    public var stale: Bool = false
    public var loading = false
    /// Revision this entry is dispensed at: +1 on every ACCEPTED
    /// lifecycle event of THIS task and on snapshot reinstalls. A reply
    /// captured at revision N landing at a different revision is saved
    /// but marked stale, followed by a trailing read — the loop ends
    /// exactly when a reply matches, never at an arbitrary count.
    public var revision: UInt64 = 0
    /// Revision of the installed `data` — what the data proves, as
    /// opposed to what the events have since invalidated.
    public var installedRevision: UInt64 = 0
    /// A terminal fact was OBSERVED: the live finished/failed event of
    /// this task arrived (the terminal vocabulary of live events), or a
    /// terminal detail installed. Once true it never goes back — a
    /// worker never un-completes — so no non-terminal reply may cover
    /// the terminal state.
    public var observedTerminal = false
    /// The initial-page state machine: unset until evidence exists,
    /// manual once the user picks.
    public var tabSelection: WorkerTabSelection = .unset
    /// The task reached a terminal state while the user was not on the
    /// result page: the tab carries a badge and the activity page a
    /// bottom line until the user opens 结果.
    public var resultUnread = false

    public init() {}

    public var tab: WorkerDetailTab? { tabSelection.tab }

    /// Whether the currently installed detail itself is terminal.
    public var detailTerminal: Bool {
        WorkerDetailLogic.isTerminalStatus(data?.detail.summary?.status)
    }

    /// Install a reply. Returns false when the reply was refused: a
    /// non-terminal answer can never cover an observed terminal fact.
    @discardableResult
    public mutating func install(reply raw: JSONValue) -> Bool {
        let decoded: WorkerDetailData
        do {
            decoded = try WorkerDetailData.decode(raw)
        } catch let failure {
            self.error = "任务记录无法解析（\(failure.localizedDescription)）"
            return true
        }
        let incomingTerminal = WorkerDetailLogic.isTerminalStatus(decoded.detail.summary?.status)
        if observedTerminal && !incomingTerminal {
            return false
        }
        data = decoded
        error = nil
        if incomingTerminal { observedTerminal = true }
        return true
    }
}

/// Scroll/reading memory of one task's fullscreen pages, keyed
/// (sessionId, taskId, tab). Positions are BLOCK anchors — the stable
/// key of the topmost visible content block — never pixel offsets:
/// content can grow above or below and the anchor still names the same
/// block. The activity page additionally remembers whether the reader
/// was pinned to the bottom (following) or reading above.
public struct WorkerPageMemory: Equatable, Sendable {
    /// Anchor key of the block at the top of the viewport when the page
    /// was left; nil = never recorded (first visit). Secondary
    /// identity information — the POSITION itself is `offsetY`.
    public var anchorKey: String?
    /// The exact pixel offset inside the scroll document when the
    /// page was left — mid-block included (submit-review ③). nil =
    /// never recorded.
    public var offsetY: Double?
    /// Activity page only: the anchor row's distance below the
    /// viewport top when it was captured — the in-row/in-screen
    /// displacement used to calibrate the restore to the exact
    /// reading position rather than the row's top edge.
    public var rowViewportY: Double?
    /// Activity page: still following the bottom. A pinned reader
    /// returns to the bottom; an unpinned reader returns to the saved
    /// offset.
    public var following: Bool = true

    public init(anchorKey: String? = nil, offsetY: Double? = nil,
                rowViewportY: Double? = nil, following: Bool = true) {
        self.anchorKey = anchorKey
        self.offsetY = offsetY
        self.rowViewportY = rowViewportY
        self.following = following
    }
}

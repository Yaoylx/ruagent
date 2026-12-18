import Combine
import Foundation
import RuagentCore

/// Per-project session-directory state unit (M4 §5.5.2).
///
/// Every fact the session directory machine keeps about one project
/// lives inside this value: the published ordering projections, the
/// single-flight reads, the pagination pass, the freshness facts, the
/// surface lifecycle and the per-row read/waiter slots. The unit is
/// created once per activated project scope, minting its `generation`
/// and `writeGeneration` from AppModel-wide clocks that never reset,
/// so a unit destroyed and re-created can never satisfy a reply
/// captured under the dead unit's generation.
///
/// Teardown follows one fixed order everywhere (§5.5.1): the unit is
/// first REMOVED from `projectDirectories` — no re-entrant code can
/// observe it from then on — then every Task it holds is cancelled,
/// then every continuation it holds is resumed, and only then are the
/// outer projections cleaned.
struct ProjectDirectoryState {
    /// Identity of this unit lifetime, minted once from the global
    /// `directoryGenerationClock` at creation. Never reused.
    var generation: Int

    // MARK: published projections

    /// Complete server ordering as proven by session/window.
    var order: [String]?
    /// Number of ordering ids whose rows are currently loaded.
    var loadedCount: Int?
    /// True when every ordering id carries a loaded row.
    var complete: Bool?
    /// First row without a body after the loaded contiguous prefix.
    var boundary: SessionDirectoryBoundary?

    // MARK: list-read machinery

    /// Dense positions of rows currently published in `sessions[projectKey]`.
    var publishedIndices: [String: Int]?
    /// One in-flight list read: non-reusable token, catalog stamp and the
    /// joinable task whose completion includes the authoritative install.
    var listRead: (token: UUID, catalogStamp: Int, task: Task<Void, Never>)?
    /// Catalog generation of the latest completed list read.
    var listCompleted: Int?
    /// Trailing read demand carrying the ORIGINAL visibility generation.
    var trailingDemand: Int?
    /// Read generation, minted from the global directory clock: a reply is
    /// valid only for the exact generation it was issued at.
    var readGeneration: Int
    /// Write authorization generation, minted from the global directory
    /// clock and re-minted ONLY at the revocation boundary.
    var writeGeneration: Int

    // MARK: pagination machinery

    /// Token of the one in-flight pagination request.
    var pageInFlight: UUID?
    /// In-flight bottom-page task parallel to the token slot.
    var pageRead: (token: UUID, task: Task<[Wire.SessionSummary], Error>, ids: [String], generation: Int, pagePass: Int)?
    /// Monotonic pagination pass: a fresh window/pull bumps it.
    var pagePass: Int?
    /// Outstanding ids of the latest failed explicit pagination request.
    var pageFailed: [String]?

    // MARK: freshness and ordering facts

    /// Ids whose cached bodies are current navigation authority.
    var freshIds: Set<String>?
    /// O(1) membership in the latest authoritative ordering.
    var orderMembership: Set<String>?
    /// Session ids reported by rows actually mounted in the visible list.
    var visibleRows: Set<String>?
    /// Serial of the latest installed authoritative window.
    var windowSerial: Int?
    /// Latest layout stamp — geometry of a dead arrangement never matches
    /// a fresh arrangement because the stamp comes from a global clock.
    var layoutStamp: Int?
    /// Stale mounted rows awaiting the end-of-turn aggregation pass.
    var revalidationPending: Set<String>?
    /// Whether the aggregation pass is already scheduled.
    var revalidationScheduled: Bool
    /// Ids whose latest targeted read ended in a business error.
    var rowFailedIds: Set<String>?
    /// Confirmation serials of creates per session id.
    var createSerials: [String: Int]?
    /// Dispatch order of the newest accepted window.
    var windowAcceptedOrder: Int?
    /// Per-id monotonic body order.
    var rowBodyOrders: [String: Int]?
    /// Compact omission watermarks per session id.
    var catalogOmittedSerials: [String: Int]?

    // MARK: per-row read and waiter slots (keyed by session id)

    /// Single-flight targeted row reads. Task slot: cancelled during
    /// teardown, after the unit has already left the dictionary.
    var rowReads: [String: (token: UUID, task: Task<[Wire.SessionSummary], Error>, generation: Int, windowSerial: Int, readOrder: Int, explicit: Bool, ids: [String])] = [:]
    /// Transient per-id demand waiters. Continuation slot: every
    /// continuation is resumed during teardown so navigation never
    /// remains suspended on a dead unit.
    var rowWaiters: [String: [UUID: CheckedContinuation<Void, Never>]] = [:]

    // MARK: surface lifecycle

    /// Current synchronous owner of the project-list surface.
    var surfaceOwner: String?
    /// Whether the session-list screen is visible right now.
    var visible: Bool = false
    /// Whether the visible list error is owned by the window(30) entry/retry read.
    var windowError: Bool = false
    /// Outstanding entry read demand.
    var entryPending: Bool = false
    /// Whether the current visibility period already completed its entry read.
    var entryDone: Bool = false

    init(generation: Int, writeGeneration: Int) {
        self.generation = generation
        self.readGeneration = generation
        self.writeGeneration = writeGeneration
        self.order = nil
        self.loadedCount = nil
        self.complete = nil
        self.boundary = nil
        self.publishedIndices = nil
        self.listRead = nil
        self.listCompleted = nil
        self.trailingDemand = nil
        self.pageInFlight = nil
        self.pageRead = nil
        self.pagePass = nil
        self.pageFailed = nil
        self.freshIds = nil
        self.orderMembership = nil
        self.visibleRows = nil
        self.windowSerial = nil
        self.layoutStamp = nil
        self.revalidationPending = nil
        self.revalidationScheduled = false
        self.rowFailedIds = nil
        self.createSerials = nil
        self.windowAcceptedOrder = nil
        self.rowBodyOrders = nil
        self.catalogOmittedSerials = nil
        self.rowReads = [:]
        self.rowWaiters = [:]
        self.surfaceOwner = nil
        self.visible = false
        self.windowError = false
        self.entryPending = false
        self.entryDone = false
    }

    /// The window serial is a present-or-nil counter: ticking treats the
    /// absent state as zero and lands at 1, exactly like the erased flat
    /// table's `default: 0` increment did.
    mutating func tickWindowSerial() {
        windowSerial = (windowSerial ?? 0) + 1
    }

    mutating func tickPagePass() {
        pagePass = (pagePass ?? 0) + 1
    }

    /// Everything a connection switch voids, collected for the caller to
    /// cancel/resume AFTER the mutation: the unit never resumes or cancels
    /// inside the dictionary mutation itself. Read lifecycle demands that
    /// belong to the visible surface — `visible`, `entryPending`,
    /// `surfaceOwner` — and the already published ordering survive exactly
    /// like the baseline's same-identity reconnect.
    mutating func resetTransport() -> (cancellers: [() -> Void], waiters: [CheckedContinuation<Void, Never>]) {
        var tasks: [() -> Void] = []
        var waiters: [CheckedContinuation<Void, Never>] = []
        // The list read is per-connection: a read issued on the dead
        // connection can never reply here; the slot clears WITHOUT
        // cancelling (the baseline never cancelled it either — the ghost
        // completes into a dead client and is discarded).
        listRead = nil
        if let pageRead {
            tasks.append { pageRead.task.cancel() }
            self.pageRead = nil
        }
        pageInFlight = nil
        let reads = rowReads
        rowReads = [:]
        for (_, read) in reads {
            tasks.append { read.task.cancel() }
        }
        let pendingWaiters = rowWaiters
        rowWaiters = [:]
        for (_, byId) in pendingWaiters {
            for continuation in byId.values {
                waiters.append(continuation)
            }
        }
        freshIds = nil
        orderMembership = nil
        publishedIndices = nil
        windowSerial = nil
        layoutStamp = nil
        revalidationPending = nil
        revalidationScheduled = false
        rowFailedIds = nil
        windowAcceptedOrder = nil
        rowBodyOrders = nil
        catalogOmittedSerials = nil
        trailingDemand = nil
        entryDone = false
        return (cancellers: tasks, waiters: waiters)
    }

    /// Every Task and continuation this unit holds, for the fixed
    /// teardown order: remove the unit first, cancel these tasks second,
    /// resume these continuations third.
    func teardownWork() -> (cancellers: [() -> Void], waiters: [CheckedContinuation<Void, Never>]) {
        var tasks: [() -> Void] = []
        var waiters: [CheckedContinuation<Void, Never>] = []
        if let pageRead {
            tasks.append { pageRead.task.cancel() }
        }
        for (_, read) in rowReads {
            tasks.append { read.task.cancel() }
        }
        for (_, byId) in rowWaiters {
            for continuation in byId.values {
                waiters.append(continuation)
            }
        }
        return (cancellers: tasks, waiters: waiters)
    }
}

/// Per-session workers-panel window state unit (M4 §5.5.3).
///
/// One fixed-ordering pass of the session's member tasks: the published
/// ordering/row/boundary projections, the single-flight window read, the
/// per-row targeted reads, the pagination pass, the lifecycle event
/// facts, the surface lifecycle and the coalesced membership-reconcile
/// loop. `generation` is minted once per unit lifetime from the global
/// `workerWindowGenerationClock` and re-minted on every surface-scoped
/// invalidation, so a late reply of a dead generation can never land —
/// and a unit destroyed then re-created never collides with it.
struct WorkerWindowState {
    /// Identity of the current read generation of this unit, minted
    /// from the global `workerWindowGenerationClock`. Re-minted (never
    /// reused) when the panel surface invalidates its reads.
    var generation: Int

    // MARK: published projections

    /// Ordered ids of the current pass.
    var order: [String]?
    /// Light row bodies by task id.
    var rows: [String: Wire.WorkerRow]?
    /// First row without a body after the loaded contiguous prefix.
    var boundary: SessionDirectoryBoundary?
    /// Whether every id of the ordering carries a body.
    var complete: Bool?

    // MARK: ordering facts

    var orderMembership: Set<String>?
    /// Per-id monotonic body order.
    var rowBodyOrders: [String: Int]?
    /// Dispatch order of the newest accepted window.
    var acceptedOrder: Int?
    /// Watermark serials of locally observed additions.
    var additionSerials: [String: Int]?
    /// Watermark serials of proven omissions.
    var omissionSerials: [String: Int]?

    // MARK: read machinery

    /// One in-flight window read: token, completion task (including the
    /// authoritative install) and the rows parameter it carried.
    var windowRead: (token: UUID, task: Task<Void, Never>, rows: UInt32)?
    /// Per-id targeted row reads. Task slots.
    var rowReads: [String: (token: UUID, task: Task<[Wire.WorkerRow], Error>, ids: [String], readOrder: Int)] = [:]
    /// Pagination pass fencing older page completions.
    var pagePass: Int?
    /// Token of the in-flight pagination batch.
    var pageInFlight: UUID?
    /// In-flight pagination batch task. Task slot.
    var pageRead: (token: UUID, task: Task<[Wire.WorkerRow], Error>, ids: [String], pagePass: Int)?
    /// Outstanding ids of the latest failed pagination batch.
    var pageFailed: [String]?
    /// Ids whose latest targeted read ended in a business error.
    var rowFailedIds: Set<String>?

    // MARK: lifecycle and occlusion facts

    /// Lifecycle event serial per task.
    var eventSerials: [String: Int]?
    /// Monotonic event clock of this session.
    var eventClock: Int?
    /// Lifecycle point-read obligations recorded while covered.
    var occludedPendingReads: Set<String>?
    /// Unknown non-queued lifecycle ids with their recording clock.
    var uncertainIds: [String: Int]?
    /// Highest event serial per task already covered by a later read.
    var coveredEventSerials: [String: Int]?
    /// Tasks whose head position is optimistic.
    var optimisticHeadIds: Set<String>?

    // MARK: surface lifecycle

    /// Synchronous owner token of the panel surface.
    var surfaceOwner: String?
    /// Exposure of the mounted panel: nil means exposed, false means covered.
    var exposed: Bool?
    /// Visible row ids reported by the mounted panel.
    var visibleRows: Set<String>?
    /// Owner of the visible-row report.
    var visibleRowOwner: String?
    /// Latest layout stamp minted from the global layout clock.
    var layoutStamp: Int?

    // MARK: membership reconcile

    /// Demand serial of the coalesced membership reconcile.
    var reconcileDemand: Int?
    /// Highest demand serial already served.
    var reconcileCovered: Int?
    /// The reconcile loop itself: token plus task. Task slot — the
    /// baseline dropped this slot without cancelling it, letting a dead
    /// scope's loop keep writing after teardown; the slot now carries a
    /// non-reusable token and the loop re-checks it after every await.
    var reconcile: (token: UUID, task: Task<Void, Never>)?

    init(generation: Int) {
        self.generation = generation
        self.order = nil
        self.rows = nil
        self.boundary = nil
        self.complete = nil
        self.orderMembership = nil
        self.rowBodyOrders = nil
        self.acceptedOrder = nil
        self.additionSerials = nil
        self.omissionSerials = nil
        self.windowRead = nil
        self.rowReads = [:]
        self.pagePass = nil
        self.pageInFlight = nil
        self.pageRead = nil
        self.pageFailed = nil
        self.rowFailedIds = nil
        self.eventSerials = nil
        self.eventClock = nil
        self.occludedPendingReads = nil
        self.uncertainIds = nil
        self.coveredEventSerials = nil
        self.optimisticHeadIds = nil
        self.surfaceOwner = nil
        self.exposed = nil
        self.visibleRows = nil
        self.visibleRowOwner = nil
        self.layoutStamp = nil
        self.reconcileDemand = nil
        self.reconcileCovered = nil
        self.reconcile = nil
    }

    /// Counter ticks on present-or-nil fields, mirroring the erased flat
    /// tables' `default: 0` increments exactly.
    mutating func tickEventClock() {
        eventClock = (eventClock ?? 0) + 1
    }

    mutating func tickPagePass() {
        pagePass = (pagePass ?? 0) + 1
    }

    mutating func tickReconcileDemand() {
        reconcileDemand = (reconcileDemand ?? 0) + 1
    }

    /// Record lifecycle point-read obligations exactly like the erased
    /// flat table's `[sid, default: []].insert` — the nil set and the
    /// absent unit both start empty.
    mutating func recordOccludedReads(_ ids: some Collection<String>) {
        occludedPendingReads = (occludedPendingReads ?? []).union(ids)
    }

    mutating func markOptimisticHead(_ taskId: String) {
        optimisticHeadIds = (optimisticHeadIds ?? []).union([taskId])
    }

    mutating func markRowsFailed(_ ids: some Collection<String>) {
        rowFailedIds = (rowFailedIds ?? []).union(ids)
    }

    /// Cancel every read the surface invalidation voids, plus the
    /// reconcile loop: `endWorkerPanelSurface` previously cancelled the
    /// row and page reads but left the window read merely generation-
    /// voided and never touched the reconcile task. The tasks are
    /// returned, not cancelled inside the mutation.
    mutating func detachSurfaceReads() -> [() -> Void] {
        var tasks: [() -> Void] = []
        if let windowRead {
            tasks.append { windowRead.task.cancel() }
            self.windowRead = nil
        }
        let reads = rowReads
        rowReads = [:]
        for (_, read) in reads {
            tasks.append { read.task.cancel() }
        }
        if let pageRead {
            tasks.append { pageRead.task.cancel() }
            self.pageRead = nil
        }
        pageInFlight = nil
        if let reconcile {
            tasks.append { reconcile.task.cancel() }
            self.reconcile = nil
        }
        return tasks
    }

    /// Every Task this unit holds, for the fixed teardown order.
    func teardownTasks() -> [() -> Void] {
        var tasks: [() -> Void] = []
        if let windowRead {
            tasks.append { windowRead.task.cancel() }
        }
        for (_, read) in rowReads {
            tasks.append { read.task.cancel() }
        }
        if let pageRead {
            tasks.append { pageRead.task.cancel() }
        }
        if let reconcile {
            tasks.append { reconcile.task.cancel() }
        }
        return tasks
    }
}

// MARK: - Derived projections' publishers (§5.5.1)
//
// The published flat tables are read-only computed projections now, so
// they carry no `$`-publisher of their own. Tests that observed them
// subscribe to these derived publishers instead. Emission discipline
// mirrors the erased `@Published` tables exactly: one replay of the
// value current at subscription time, then one emission per WRITE of
// the projection — including rewrites of identical content — and never
// an emission for mutations of unrelated unit state.
extension AppModel {
    // Every replay is DEFERRED: the initial value is read inside the
    // subscription, not when the publisher object is formed. A caller
    // may therefore capture the publisher, let the model advance, and
    // still receive the value current at SUBSCRIPTION time as the first
    // emission (§M4-2: an eager `Just` replayed the formation-time
    // snapshot instead). The Deferred closure inherits this type's
    // MainActor isolation because Combine's closure parameter is not
    // @Sendable, so the model reads stay actor-correct.
    var sessionOrderPublisher: some Publisher<[String: [String]], Never> {
        Deferred { [self] in
            Just(sessionOrder)
                .append(sessionOrderWriteSignal.map { [self] in sessionOrder })
        }
    }

    var workerWindowOrdersPublisher: some Publisher<[String: [String]], Never> {
        Deferred { [self] in
            Just(workerWindowOrders)
                .append(workerWindowOrdersWriteSignal.map { [self] in workerWindowOrders })
        }
    }

    var workerWindowRowsPublisher: some Publisher<[String: [String: Wire.WorkerRow]], Never> {
        Deferred { [self] in
            Just(workerWindowRows)
                .append(workerWindowRowsWriteSignal.map { [self] in workerWindowRows })
        }
    }
}

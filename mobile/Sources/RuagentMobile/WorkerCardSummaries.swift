import Foundation
import SwiftUI
import RuagentCore
#if canImport(UIKit)
import UIKit
#endif

/// Per-task observable delegation-card summary. Cards observe exactly
/// this object — a single-row update never copies or republishes any
/// table. `missing` (the reply legally did not carry this member's id)
/// is a terminal, non-looping state distinct from `failed`.
@MainActor
public final class WorkerCardSummary: ObservableObject {
    public enum Phase: Equatable {
        case idle
        case queued
        case loading
        case loaded
        case missing
        case failed
    }
    @Published public private(set) var phase: Phase = .idle
    @Published public private(set) var profile: String?
    @Published public private(set) var createdAtMs: Int64?
    @Published public private(set) var status: String?
    @Published public private(set) var failure: String?

    /// Generation of the session state the installed fields belong to.
    /// undo/snapshot bumps the state's generation; a loaded card of an
    /// older generation re-reads when the NEW measurement re-demands
    /// it — no table scan anywhere, the stamp travels on the object.
    var readGeneration: Int = -1
    /// A lifecycle event arrived while this id was NOT visible: the
    /// cached fields are stale and exactly one re-read follows the
    /// next real demand after remount. Set on the cached object only —
    /// an unrelated id never allocates anything.
    var staleWhileOffscreen = false

    func reset() {
        phase = .idle
        failure = nil
        staleWhileOffscreen = false
    }
    func markQueued() {
        phase = .queued
        failure = nil
    }
    func markLoading() { phase = .loading }
    func install(row: Wire.WorkerRow, generation: Int) {
        profile = row.profile
        createdAtMs = row.createdAtMs
        status = row.status
        failure = nil
        readGeneration = generation
        staleWhileOffscreen = false
        phase = .loaded
    }
    /// Legal absence is terminal truth about THIS read: the previously
    /// installed fields are not the current member's and all three
    /// clear — nothing stale may keep rendering next to 缺少成员.
    func markMissing() {
        profile = nil
        createdAtMs = nil
        status = nil
        failure = nil
        phase = .missing
    }
    /// Failure preserves every installed field (the delegation body
    /// keeps rendering the last verified truth) and adds the original
    /// error underneath — never a hidden retry.
    func markFailed(_ message: String) {
        failure = message
        staleWhileOffscreen = false
        phase = .failed
    }
    /// Occlusion/invalidation of an in-flight or queued read: back to
    /// demanded-but-unsent, never a failure, never a retry.
    func releaseInFlight() {
        if phase == .loading { phase = .queued }
    }
}

/// State container only — no @Published tables. All logic lives in the
/// AppModel extension below; visibility occupancy is keyed by ROW key
/// so two rows of one task count as one demand and only the last
/// leaving row withdraws it.
@MainActor
public final class WorkerCardSummaryCenter {
    final class SessionState {
        /// rowKey -> taskId of the rows ACTUALLY intersecting the
        /// viewport right now (replaced wholesale per pass, diffed).
        var occupancy: [String: String] = [:]
        var summaries: [String: WorkerCardSummary] = [:]
        /// First-occurrence order of demanded ids awaiting the wire.
        /// Withdrawn ids are lazy tombstones (skipped by the pump) —
        /// never a per-id full-array removal; the pump rewrites the
        /// order wholesale after each drain.
        var pendingOrder: [String] = []
        var pending: Set<String> = []
        /// Per-batch nonce of every dispatched read. Invalidation never
        /// clears the set wholesale: every dispatch funnels back into
        /// `workerCardsDeliver`, which is the single place that releases
        /// phases — so no undo/hide/leave/reconnect path ever loops
        /// over the cumulative summaries. A nonce whose epoch/scope
        /// moved writes nothing and its ids are requeued or reset
        /// exactly there.
        var inFlight: Set<UUID> = []
        /// Currently accepted read ticket per task id. A stale reply for
        /// an id that has since entered a newer flight neither releases
        /// nor writes that newer flight.
        var flightTicketByTaskId: [String: UUID] = [:]
        /// Ids whose lifecycle moved while their read was in flight:
        /// exactly one targeted re-read after that read lands, only
        /// while still demanded, never after a failure.
        var refreshAfterFlight: Set<String> = []
        /// Bumped on occlusion, undo/snapshot invalidation, grant loss
        /// and connection replacement — old tickets die even if no
        /// SwiftUI callback ever arrives.
        var epoch: Int = 0
        /// Bumped ONLY on undo/snapshot invalidation: loaded fields of
        /// an older generation re-read once the NEW viewport
        /// measurement re-demands their id.
        var generation: Int = 0
    }
    var sessions: [String: SessionState] = [:]

    func state(for sessionId: String) -> SessionState {
        if let existing = sessions[sessionId] { return existing }
        let created = SessionState()
        sessions[sessionId] = created
        return created
    }

    public func summary(sessionId: String, taskId: String) -> WorkerCardSummary {
        let state = state(for: sessionId)
        if let existing = state.summaries[taskId] { return existing }
        let created = WorkerCardSummary()
        state.summaries[taskId] = created
        return created
    }
}

extension AppModel {

    // MARK: demand registration

    /// The transcript's measurement pass reports the exact set of
    /// currently intersecting (rowKey, taskId) pairs in visual order.
    /// Diffing against the stored occupancy is the ONLY mutation path —
    /// nothing scans rows or history anywhere. The pass is evidence
    /// only from the surface whose mount token is currently installed:
    /// a stale or never-mounted surface's callback is not exposure.
    func workerCardsApplyVisibility(sessionId: String,
                                    token: TranscriptSurfaceToken,
                                    pairs: [(String, String)]) {
        guard transcriptSurfaceTokenIsCurrent(sessionId: sessionId, token: token) else { return }
        // A measurement reported while the authoritative visibility
        // source says hidden is not evidence of exposure. Reject it
        // before occupancy is mutated: otherwise a hidden registration
        // would become the stored geometry and the identical fresh
        // measurement after reopening would compare equal and never
        // register its demand.
        guard isTranscriptSurfaceVisible(sessionId: sessionId) else { return }
        let state = workerCards.state(for: sessionId)
        var next: [String: String] = [:]
        for (rowKey, taskId) in pairs { next[rowKey] = taskId }
        let previous = state.occupancy
        guard next != previous else {
            // Geometry unchanged — but a reopen may have left a queued
            // card with no pending id behind, an undo/snapshot may have
            // moved the generation under a still-mounted loaded card,
            // and an offscreen lifecycle may have dirtied cached
            // fields. Heal exactly those; terminal states never heal.
            var healed = false
            var healedIds = Set<String>()
            for taskId in Set(next.values) {
                guard let summary = state.summaries[taskId] else { continue }
                switch summary.phase {
                case .queued:
                    if !state.pending.contains(taskId) {
                        state.pending.insert(taskId)
                        state.pendingOrder.append(taskId)
                        healed = true
                    }
                case .loading:
                    // A ticket whose completion can never arrive (dead
                    // connection dropped the continuations) strands the
                    // phase; with no in-flight ticket left the loading
                    // is provably stranded — requeue exactly once.
                    if state.inFlight.isEmpty {
                        summary.releaseInFlight()
                        state.pending.insert(taskId)
                        state.pendingOrder.append(taskId)
                        healed = true
                    }
                case .loaded:
                    if summary.readGeneration != state.generation || summary.staleWhileOffscreen {
                        if state.pending.insert(taskId).inserted {
                            state.pendingOrder.append(taskId)
                        }
                        summary.markQueued()
                        healed = true
                    }
                case .idle, .missing, .failed:
                    break
                }
                healedIds.insert(taskId)
            }
            if healed { pumpWorkerCards(sessionId: sessionId) }
            return
        }
        state.occupancy = next
        let nextIds = Set(next.values)
        let previousIds = Set(previous.values)
        for taskId in previousIds where !nextIds.contains(taskId) {
            // Only the LAST row of an id leaving the range withdraws.
            withdrawWorkerCardDemand(state: state, taskId: taskId)
        }
        // Demand order is the first occurrence per the supplied VISUAL
        // order — iterate the pairs, never the re-keyed dictionary.
        var idsToDemand: [String] = []
        var seen = Set<String>()
        for (rowKey, taskId) in pairs where previous[rowKey] != taskId {
            if !previousIds.contains(taskId), seen.insert(taskId).inserted {
                idsToDemand.append(taskId)
            }
        }
        for taskId in idsToDemand {
            registerWorkerCardDemand(state: state, sessionId: sessionId, taskId: taskId)
        }
        pumpWorkerCards(sessionId: sessionId)
    }

    private func withdrawWorkerCardDemand(state: WorkerCardSummaryCenter.SessionState, taskId: String) {
        // Lazy tombstone: the pending set is the truth, the order array
        // is rewritten wholesale by the next drain — no per-id scan.
        state.pending.remove(taskId)
        state.refreshAfterFlight.remove(taskId)
        // The last visible row leaving revokes THIS task's read ticket:
        // an old reply can no longer install absence/error over a later
        // re-entry. Other tasks sharing the batch keep the nonce alive.
        if let nonce = state.flightTicketByTaskId.removeValue(forKey: taskId),
           !state.flightTicketByTaskId.values.contains(nonce) {
            state.inFlight.remove(nonce)
        }
        if let summary = state.summaries[taskId],
           summary.phase == .queued || summary.phase == .loading {
            summary.reset()
        }
    }

    private func registerWorkerCardDemand(state: WorkerCardSummaryCenter.SessionState,
                                          sessionId: String, taskId: String) {
        let summary = workerCards.summary(sessionId: sessionId, taskId: taskId)
        switch summary.phase {
        case .loaded:
            // Satisfied — unless an undo/snapshot moved the generation
            // or an offscreen lifecycle dirtied the cached fields: then
            // this NEW measurement re-reads exactly this member once,
            // including a card that stayed mounted across the break.
            if summary.readGeneration == state.generation, !summary.staleWhileOffscreen {
                return
            }
            enqueueWorkerCard(state: state, taskId: taskId, summary: summary)
        case .missing:
            // Confirmed legal absence stays quiet while the same
            // generation re-demands it. A snapshot generation or an
            // offscreen lifecycle mark makes this measurement the one
            // permitted recheck.
            if summary.readGeneration == state.generation, !summary.staleWhileOffscreen {
                return
            }
            enqueueWorkerCard(state: state, taskId: taskId, summary: summary)
        case .loading:
            // In motion — unless the completion can never arrive (no
            // in-flight ticket remains): requeue the stranded demand.
            if state.inFlight.isEmpty {
                summary.releaseInFlight()
                if !state.pending.contains(taskId) {
                    state.pending.insert(taskId)
                    state.pendingOrder.append(taskId)
                }
            }
        case .queued:
            // A reopen can find .queued with no pending id (in-flight
            // released while occluded): re-enqueue exactly once.
            if !state.pending.contains(taskId) {
                state.pending.insert(taskId)
                state.pendingOrder.append(taskId)
            }
        case .idle:
            enqueueWorkerCard(state: state, taskId: taskId, summary: summary)
        case .failed:
            // A failed card is NOT re-registered implicitly (no hidden
            // retries) — only the explicit retry button reads it again.
            return
        }
    }

    private func enqueueWorkerCard(state: WorkerCardSummaryCenter.SessionState,
                                   taskId: String, summary: WorkerCardSummary) {
        guard !state.pending.contains(taskId) else { return }
        state.pending.insert(taskId)
        state.pendingOrder.append(taskId)
        summary.markQueued()
    }

    // MARK: lifecycle / revalidation triggers

    /// worker/queued|started|finished|failed of one task: refresh THAT
    /// id alone, and only while it is actually demanded. If the read
    /// is in flight, exactly one targeted update follows its landing —
    /// never an implicit retry of a failure. An OFFSCREEN id never
    /// allocates anything: the cached object — and only if it exists —
    /// is marked stale, re-read once after remount.
    func workerCardsLifecycle(sessionId: String, taskId: String) {
        guard let state = workerCards.sessions[sessionId] else { return }
        guard state.occupancy.values.contains(taskId) else {
            if let summary = state.summaries[taskId],
               summary.phase == .loaded || summary.phase == .missing {
                summary.staleWhileOffscreen = true
            }
            return
        }
        let summary = workerCards.summary(sessionId: sessionId, taskId: taskId)
        switch summary.phase {
        case .loading:
            state.refreshAfterFlight.insert(taskId)
        case .queued:
            if !state.pending.contains(taskId) {
                state.pending.insert(taskId)
                state.pendingOrder.append(taskId)
            }
        case .failed:
            // Failure waits for the explicit retry — lifecycle never
            // performs a hidden error retry.
            return
        case .idle, .loaded, .missing:
            enqueueWorkerCard(state: state, taskId: taskId, summary: summary)
        }
        pumpWorkerCards(sessionId: sessionId)
    }

    /// undo/snapshot: void every pending and in-flight ticket of the
    /// session and clear occupancy — the old geometry is invalid, so
    /// nothing re-reads until the NEW viewport measurement reports
    /// what is actually intersecting now. The generation bump is the
    /// invalidation of the loaded fields; in-flight tickets are left
    /// in place because their completions funnel into deliver, which
    /// is the single phase-release point — no loop over summaries.
    func workerCardsInvalidate(sessionId: String) {
        guard let state = workerCards.sessions[sessionId] else { return }
        state.epoch += 1
        state.generation += 1
        cancelWorkerCardActivity(state: state, taskIds: Set(state.occupancy.values), clearOccupancy: true)
    }

    /// Cancels exactly the currently active demands supplied by the
    /// caller. Loading and queued phases return to idle, their tickets
    /// and flight slots are released immediately, and late completions
    /// for the released nonces are discarded before they can pump newer
    /// demand. Loaded/missing/failed terminal or cache states are not
    /// rewritten here.
    private func cancelWorkerCardActivity(state: WorkerCardSummaryCenter.SessionState,
                                          taskIds: Set<String>,
                                          clearOccupancy: Bool) {
        state.pending = []
        state.pendingOrder = []
        state.refreshAfterFlight = []
        var referenced = Set(state.flightTicketByTaskId.values)
        for taskId in taskIds {
            guard let summary = state.summaries[taskId] else { continue }
            if let nonce = state.flightTicketByTaskId.removeValue(forKey: taskId) {
                referenced.remove(nonce)
                if !referenced.contains(nonce) {
                    state.inFlight.remove(nonce)
                }
            }
            if summary.phase == .loading || summary.phase == .queued {
                summary.reset()
            }
        }
        if clearOccupancy {
            state.occupancy = [:]
        }
    }

    /// A connection replacement voids every ticket of every session by
    /// epoch: still-demanded cards are requeued by their completions
    /// (or lazily healed when a completion can never arrive) — old
    /// replies can never write into new occupancy, and no path scans
    /// the cumulative summary tables.
    func workerCardsConnectionReplaced() {
        for (_, state) in workerCards.sessions {
            state.epoch += 1
        }
    }

    /// Grant revocation / scope drop / identity change: everything of
    /// the session dies — no cross-identity field may survive. Late
    /// completions find no state and write nothing.
    func workerCardsDropSession(_ sessionId: String) {
        workerCards.sessions.removeValue(forKey: sessionId)
    }

    /// Every session wiped (sign-out, unpairing, identity switch):
    /// no old-identity summary object may be republished.
    func workerCardsDropAll() {
        workerCards.sessions = [:]
    }

    /// Occlusion of the transcript surface: the epoch move voids every
    /// in-flight ticket. Completions still funnel through deliver —
    /// demanded ids return to pending exactly there, so reopening
    /// continues the same demands without any scan here.
    func workerCardsOccluded(sessionId: String) {
        guard let state = workerCards.sessions[sessionId] else { return }
        state.epoch += 1
        cancelWorkerCardActivity(state: state, taskIds: Set(state.occupancy.values), clearOccupancy: true)
    }

    // MARK: explicit retry — one id, once, never automatic

    public func retryWorkerCardSummary(sessionId: String, taskId: String) {
        let state = workerCards.state(for: sessionId)
        let summary = workerCards.summary(sessionId: sessionId, taskId: taskId)
        guard summary.phase == .failed || summary.phase == .missing else { return }
        enqueueWorkerCard(state: state, taskId: taskId, summary: summary)
        pumpWorkerCards(sessionId: sessionId)
    }

    // MARK: the pump — batching, nonce tickets, validation

    /// Drains currently pending ids of ONE session: first-occurrence
    /// order, at most 50 distinct ids per batch, one batch per chunk.
    private func pumpWorkerCards(sessionId: String) {
        let state = workerCards.state(for: sessionId)
        guard !state.pending.isEmpty else { return }
        guard let client = self.client else { return }
        let order = state.pendingOrder
        var chunks: [[String]] = []
        var current: [String] = []
        var seen = Set<String>()
        let occupiedIds = Set(state.occupancy.values)
        for taskId in order where state.pending.contains(taskId) && occupiedIds.contains(taskId) {
            guard seen.insert(taskId).inserted else { continue }
            current.append(taskId)
            if current.count == 50 {
                chunks.append(current)
                current = []
            }
        }
        if !current.isEmpty { chunks.append(current) }
        guard !chunks.isEmpty else {
            // Only withdrawn-id tombstones remained: rewrite the order wholesale.
            state.pendingOrder = []
            state.pending = state.pending.intersection(occupiedIds)
            return
        }
        // The drain consumes the whole order wholesale — withdrawn-id
        // tombstones die here, never by per-id removal anywhere.
        state.pendingOrder = []
        for chunk in chunks {
            let demanded = Set(chunk)
            guard workerCardsCoreValid(sessionId: sessionId,
                                       clientBox: client as AnyObject,
                                       demandedIds: demanded) else {
                for taskId in chunk {
                    state.pending.remove(taskId)
                    state.summaries[taskId]?.reset()
                }
                continue
            }
            for taskId in chunk {
                state.pending.remove(taskId)
                state.summaries[taskId]?.markLoading()
            }
            let nonce = UUID()
            state.inFlight.insert(nonce)
            for taskId in chunk {
                state.flightTicketByTaskId[taskId] = nonce
            }
            let epoch = state.epoch
            let clientBox = client as AnyObject
            Task { [weak self] in
                // The SEND gate lives INSIDE the task, not only
                // synchronously before scheduling: exact current
                // session + connection + grant + snapshot + nonce +
                // epoch + active demand, or the wire is never touched.
                let sendChunk = await MainActor.run { () -> [String]? in
                    guard let self, let state = self.workerCards.sessions[sessionId]
                    else { return nil }
                    // A task withdrawn after scheduling but before the
                    // send drops out of the wire list in its original
                    // position; surviving same-batch tasks keep both
                    // their relative order and their nonce ownership.
                    let current = chunk.filter { state.flightTicketByTaskId[$0] == nonce }
                    guard !current.isEmpty,
                          state.epoch == epoch,
                          state.inFlight.contains(nonce),
                          self.workerCardsCoreValid(sessionId: sessionId,
                                                    clientBox: clientBox,
                                                    demandedIds: Set(current))
                    else { return nil }
                    return current
                }
                guard let sendChunk else {
                    await MainActor.run {
                        self?.workerCardsDeliver(sessionId: sessionId, nonce: nonce,
                                                 epoch: epoch, clientBox: clientBox,
                                                 asked: chunk, rows: nil,
                                                 error: nil, voided: true)
                    }
                    return
                }
                do {
                    let rows = try await client.workerRows(sessionId: sessionId, taskIds: sendChunk)
                    await MainActor.run {
                        self?.workerCardsDeliver(sessionId: sessionId, nonce: nonce,
                                                 epoch: epoch, clientBox: clientBox,
                                                 asked: sendChunk, rows: rows,
                                                 error: nil, voided: false)
                    }
                } catch {
                    // A determinate rpc error keeps the server's original
                    // message and the bound data.taskId — never a dressed
                    // retry wording. Timeout/disconnected are unknown-outcome
                    // transport drops: use the real scoped socket-drop path so
                    // the demand is recovered by the replacement connection,
                    // rather than converting them into permanent card failure.
                    var text = error.localizedDescription
                    var transportDropped = false
                    if case let KernelError.rpc(_, message, data) = error {
                        text = message
                        if let boundTaskId = data?.taskId {
                            text += " [\(boundTaskId)]"
                        }
                    } else if case KernelError.disconnected = error {
                        transportDropped = true
                    } else if case KernelError.timedOut = error {
                        transportDropped = true
                    }
                    await MainActor.run {
                        guard let self else { return }
                        if transportDropped {
                            self.workerCardsDeliver(sessionId: sessionId, nonce: nonce,
                                                    epoch: epoch, clientBox: clientBox,
                                                    asked: sendChunk, rows: nil,
                                                    error: nil, voided: true)
                            self.socketDropped(client)
                        } else {
                            self.workerCardsDeliver(sessionId: sessionId, nonce: nonce,
                                                    epoch: epoch, clientBox: clientBox,
                                                    asked: sendChunk, rows: nil,
                                                    error: text,
                                                    voided: false)
                        }
                    }
                }
            }
        }
    }

    /// The core scope gate consulted before scheduling, immediately before
    /// the wire send, and before installing a completion. The fresh
    /// attachment, current client, verified grant, fresh snapshot engine,
    /// visible rows/surface and every still-active demand must all match;
    /// no prior engine or stale scope is accepted.
    private func workerCardsCoreValid(sessionId: String,
                                      clientBox: AnyObject,
                                      demandedIds: Set<String>) -> Bool {
        guard subs[sessionId]?.actual == .attached else { return false }
        guard (self.client as AnyObject?) === clientBox else { return false }
        guard engines[sessionId] != nil else { return false }
        guard projectOf[sessionId].map({ grantVerified.contains($0) }) == true else { return false }
        guard rowsVisible(sessionId: sessionId) else { return false }
        guard isTranscriptSurfaceVisible(sessionId: sessionId) else { return false }
        guard let state = workerCards.sessions[sessionId] else { return false }
        let occupied = Set(state.occupancy.values)
        return demandedIds.isSubset(of: occupied)
    }

    /// Post-reply validation THEN install. Any scope mismatch — dead
    /// connection, moved epoch, lost grant, replaced snapshot, occluded
    /// surface, unknown nonce — releases the in-flight slot and writes
    /// nothing; ids still demanded return to the pending queue exactly
    /// once. An id whose demand was LOST while in flight never accepts
    /// the stale reply, so a late completion of the old scope cannot
    /// match a same id newly re-entered under the fresh one.
    private func workerCardsDeliver(sessionId: String, nonce: UUID, epoch: Int,
                                    clientBox: AnyObject, asked: [String],
                                    rows: [Wire.WorkerRow]?, error: String?,
                                    voided: Bool) {
        guard let state = workerCards.sessions[sessionId] else { return }
        guard state.inFlight.remove(nonce) != nil else { return }
        let occupied = Set(state.occupancy.values)
        /// Only the ticket still installed for an id owns its phase. If a
        /// newer flight was started after invalidation/re-entry, this stale
        /// completion must neither clear nor rewrite that flight.
        func ownsTicket(_ taskId: String) -> Bool {
            state.flightTicketByTaskId[taskId] == nonce
        }
        func releaseTicket(_ taskId: String) {
            guard ownsTicket(taskId) else { return }
            state.flightTicketByTaskId.removeValue(forKey: taskId)
        }
        let valid = !voided
            && state.epoch == epoch
            && workerCardsCoreValid(sessionId: sessionId,
                                    clientBox: clientBox,
                                    demandedIds: Set(asked).intersection(occupied))
        if !valid {
            // Occlusion/undo/reconnect/grant loss voided the ticket:
            // not a failure — demanded ids continue when the surface
            // reopens, and none of them is ever stranded .queued with
            // no pending id.
            for taskId in asked {
                guard ownsTicket(taskId), let summary = state.summaries[taskId] else { continue }
                releaseTicket(taskId)
                summary.releaseInFlight()
                if occupied.contains(taskId), summary.phase == .queued {
                    if !state.pending.contains(taskId) {
                        state.pending.insert(taskId)
                        state.pendingOrder.append(taskId)
                    }
                } else if !occupied.contains(taskId), summary.phase == .queued {
                    summary.reset()
                }
            }
            pumpWorkerCards(sessionId: sessionId)
            return
        }
        var followUp: [String] = []
        if let rows {
            // Dedupe by first occurrence; asked-but-absent ids are the
            // legal-missing state, errors aside.
            var byId: [String: Wire.WorkerRow] = [:]
            for row in rows where byId[row.taskId] == nil {
                byId[row.taskId] = row
            }
            for taskId in asked {
                guard ownsTicket(taskId), let summary = state.summaries[taskId] else { continue }
                releaseTicket(taskId)
                // Lost demand while in flight: the reply is stale for
                // this id — nothing is written, the card goes idle.
                guard occupied.contains(taskId) else {
                    summary.reset()
                    state.refreshAfterFlight.remove(taskId)
                    continue
                }
                if let row = byId[taskId] {
                    summary.install(row: row, generation: state.generation)
                    // A lifecycle event arrived mid-flight: exactly one
                    // targeted update of the still-demanded id.
                    if state.refreshAfterFlight.remove(taskId) != nil {
                        followUp.append(taskId)
                    }
                } else {
                    summary.markMissing()
                    // The confirmed absence is truth about THIS
                    // generation's read: stamp it and clear any
                    // offscreen staleness this reply consumed, so an
                    // ordinary out/in re-demand of the same generation
                    // stays quiet instead of refetching nothing new.
                    summary.readGeneration = state.generation
                    summary.staleWhileOffscreen = false
                    // A lifecycle landing during this successful read is
                    // entitled to one recheck even when the reply legally
                    // omitted the member; removing the mark here caps it.
                    if state.refreshAfterFlight.remove(taskId) != nil {
                        followUp.append(taskId)
                    }
                }
            }
        } else {
            // Deterministic failure of the read: the card shows the
            // original error and NOTHING re-reads it automatically —
            // including a lifecycle event that arrived mid-flight.
            // Installed fields survive next to the error.
            let message = error ?? "读取失败"
            for taskId in asked {
                guard ownsTicket(taskId) else { continue }
                releaseTicket(taskId)
                guard occupied.contains(taskId) else {
                    state.summaries[taskId]?.reset()
                    continue
                }
                state.summaries[taskId]?.markFailed(message)
                state.refreshAfterFlight.remove(taskId)
            }
        }
        for taskId in followUp {
            guard let summary = state.summaries[taskId],
                  occupied.contains(taskId) else { continue }
            enqueueWorkerCard(state: state, taskId: taskId, summary: summary)
        }
        if !followUp.isEmpty { pumpWorkerCards(sessionId: sessionId) }
    }
}

/// Observes exactly one task's summary object and rebuilds only when
/// THAT object changes — no table publication anywhere.
public struct WorkerCardSummaryReading<Content: View>: View {
    @ObservedObject var summary: WorkerCardSummary
    let content: (WorkerCardSummary) -> Content
    public init(summary: WorkerCardSummary,
                @ViewBuilder content: @escaping (WorkerCardSummary) -> Content) {
        self.summary = summary
        self.content = content
    }
    public var body: some View { content(summary) }
}

#if canImport(UIKit)
/// Row-key → task-id registration at ACTUAL view mount/update/dismantle —
/// never inside a @ViewBuilder. The same lifecycle the measurement
/// probes live by, so registration and measurability agree exactly,
/// and every mount/update wakes one visibility pass (initial,
/// no-scroll entries included).
struct WorkerRowRegistrationView: UIViewRepresentable {
    let key: String
    let taskId: String
    weak var controller: ChatScrollController?

    func makeUIView(context: Context) -> WorkerRowRegistrationPoint {
        let view = WorkerRowRegistrationPoint()
        view.isUserInteractionEnabled = false
        view.backgroundColor = .clear
        view.apply(key: key, taskId: taskId, controller: controller)
        return view
    }

    func updateUIView(_ view: WorkerRowRegistrationPoint, context: Context) {
        view.apply(key: key, taskId: taskId, controller: controller)
    }

    static func dismantleUIView(_ view: WorkerRowRegistrationPoint, coordinator: ()) {
        view.withdraw()
    }
}

@MainActor
final class WorkerRowRegistrationPoint: UIView {
    private weak var controller: ChatScrollController?
    private var key: String?
    private var taskId: String?
    /// Whether the key→task claim is currently installed. The claim
    /// exists exactly while this view is inside a window — the same
    /// lifecycle truth the measurement probes register by — so
    /// registration and measurability agree, a culled row's claim
    /// leaves with it, and a hidden row never reports.
    private var claimed = false

    override func didMoveToWindow() {
        super.didMoveToWindow()
        if window == nil {
            unclaim()
        } else {
            claim()
        }
    }

    /// Body re-evaluation is NOT a mount: re-applying the identical
    /// key/task/controller triple changes nothing and wakes nothing.
    /// A genuine re-key of a reused cell retires the old row's claim
    /// in the same breath before the new one installs (A→A).
    func apply(key: String, taskId: String, controller: ChatScrollController?) {
        let changed = self.key != key || self.taskId != taskId
            || self.controller !== controller
        guard changed else { return }
        // Re-key: retire the old row's claim BEFORE overwriting the
        // identity, so unregister resolves the old key/task pair.
        if claimed {
            unclaim()
        }
        self.key = key
        self.taskId = taskId
        self.controller = controller
        claim()
    }

    private func claim() {
        guard !claimed, window != nil, let key, let taskId, let controller else { return }
        claimed = true
        // Actual mount is the wake-up of measurement: the very first
        // layout settles without any scrolling.
        controller.workerVisibilityRegister(key: key, taskId: taskId, owner: self)
    }

    private func unclaim() {
        guard claimed, let key else { return }
        claimed = false
        // Owner-based unregister: only the pair this view actually
        // installed is removed — a reused cell's newer claim survives.
        guard let controller, let taskId else { return }
        // Removal is a registry mutation: the measurement cadence
        // re-reads the world so stale visibility never lingers.
        controller.workerVisibilityUnregister(key: key, taskId: taskId, owner: self)
    }

    func withdraw() {
        unclaim()
        key = nil
        taskId = nil
    }
}
#else
/// Non-UIKit fallback: registration through view lifecycle events.
struct WorkerRowRegistrationView: View {
    let key: String
    let taskId: String
    weak var controller: ChatScrollController?
    var body: some View {
        Color.clear
            .onAppear {
                controller?.workerTaskByRowKey[key] = taskId
                controller?.workerVisibilityKick()
            }
            .onDisappear {
                controller?.workerTaskByRowKey.removeValue(forKey: key)
                controller?.workerVisibilityKick()
            }
    }
}
#endif

/// The deterministic-failure line under a delegation card: the original
/// error stays visible, the delegation body above stays readable, and
/// 重试 reads exactly this one id, exactly once per tap.
struct WorkerCardFailureLine: View {
    let summary: WorkerCardSummary
    let retry: () -> Void
    @Environment(\.colorScheme) private var scheme

    var body: some View {
        if summary.phase == .failed {
            HStack(spacing: 8) {
                Text(summary.failure ?? "读取失败")
                    .font(.system(size: DSTheme.Font.xs))
                    .foregroundStyle(DSTheme.error(scheme))
                    .lineLimit(2)
                Spacer()
                Button("重试", action: retry)
                    .font(.system(size: DSTheme.Font.xs))
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 4)
        } else if summary.phase == .missing {
            HStack(spacing: 8) {
                Text("此任务不在当前成员列表中")
                    .font(.system(size: DSTheme.Font.xs))
                    .foregroundStyle(DSTheme.ink4(scheme))
                Spacer()
                Button("重试", action: retry)
                    .font(.system(size: DSTheme.Font.xs))
            }
            .padding(.horizontal, 8)
            .padding(.vertical, 4)
        }
    }
}

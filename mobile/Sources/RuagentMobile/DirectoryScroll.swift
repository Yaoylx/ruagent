import SwiftUI

#if canImport(UIKit)
import UIKit
#endif

struct SessionDirectoryRowIdentity: Identifiable, Hashable {
    let id: String
    let ordinal: Int
}

/// Lazy O(1) projection over the existing ordering. It performs no copy and
/// exposes the ordinal needed to correlate a mounted UIKit cell with the
/// project ordering.
struct SessionDirectoryRows: RandomAccessCollection {
    typealias Element = SessionDirectoryRowIdentity
    typealias Index = Int

    let ids: [String]

    var startIndex: Int { ids.startIndex }
    var endIndex: Int { ids.endIndex }

    func index(after index: Int) -> Int { index + 1 }
    func index(before index: Int) -> Int { index - 1 }

    subscript(position: Int) -> SessionDirectoryRowIdentity {
        SessionDirectoryRowIdentity(id: ids[position], ordinal: position)
    }
}


/// First row without a body after the loaded contiguous prefix. The model
/// maintains this slot while applying ordering mutations; frame-time code
/// only reads it and never scans the ordering.
/// Neutral naming (§5.5.6): the boundary row is a session id in the
/// project directory and a task id in the workers panel — the geometry
/// contract is identical, so the field names name the ROW, not one
/// consumer's id type.
public struct SessionDirectoryBoundary: Equatable {
    public let rowId: String
    public let precedingRowId: String?
    public let ordinal: Int

    public init(rowId: String, precedingRowId: String?, ordinal: Int) {
        self.rowId = rowId
        self.precedingRowId = precedingRowId
        self.ordinal = ordinal
    }
}

public enum DirectoryScrollEdge {
    case top
    case bottom
    case leading
    case trailing
}

public enum DirectoryScrollMovement {
    case none
    case towardEnd
    case awayFromEnd
}

/// Mounted layout measurement for the boundary row, with the immediate
/// predecessor as the only fallback. The predecessor fallback is used only
/// while that rendered row intersects the viewport; its bottom edge is the
/// adjacent position at which the missing boundary row begins.
public enum DirectoryScrollMeasurement {
    public static func measure(viewport: CGRect,
                               boundary: CGRect?,
                               preceding: CGRect?) -> (distance: Double?, isPast: Bool) {
        if let boundary {
            return (Double(boundary.minY - viewport.maxY),
                    boundary.maxY < viewport.minY)
        }
        guard let preceding else {
            return (nil, false)
        }
        let gap = preceding.maxY - viewport.maxY
        guard preceding.intersects(viewport)
                || (gap > 0 && gap <= viewport.height) else {
            return (nil, false)
        }
        return (max(0, Double(gap)), false)
    }
}

/// Platform-independent ordinal proof for the native boundary lookup. Session
/// rows occupy ordinals zero through `sessionCount - 1`; the single supported
/// non-session row is the trailing manually mounted footer. A shifted anchor,
/// short section, additional rows, or invalid ordinal fails closed so the
/// stamped SwiftUI preference geometry remains authoritative.
enum DirectoryScrollNativePath {
    static func boundaryItemIndex(anchorOrdinal: Int,
                                  anchorItem: Int,
                                  boundaryOrdinal: Int,
                                  sessionCount: Int,
                                  sectionItemCount: Int) -> Int? {
        guard sessionCount >= 0,
              sectionItemCount == sessionCount
                || sectionItemCount == sessionCount + 1,
              anchorOrdinal >= 0,
              anchorOrdinal < sessionCount,
              boundaryOrdinal >= 0,
              boundaryOrdinal < sessionCount,
              anchorItem == anchorOrdinal else {
            return nil
        }
        return boundaryOrdinal
    }
}

public struct DirectoryScrollReferenceRow: Equatable {
    public let id: String
    public let ordinal: Int
    public let minY: Double
    public let height: Double

    public init(id: String, ordinal: Int, minY: Double, height: Double) {
        self.id = id
        self.ordinal = ordinal
        self.minY = minY
        self.height = height
    }
}

public struct DirectoryScrollGeometry: Equatable {
    public let boundaryId: String
    public let distance: Double?
    public let isPast: Bool
    public let viewportLength: Double
    public let layoutSerial: Int
    /// Stable mounted row used only to distinguish content movement from a
    /// native offset correction. Older synthetic/host geometry remains valid
    /// without supplying it.
    public let referenceRowId: String?
    public let referenceMinY: Double?
    /// Same-identity mounted-row samples, already expressed in viewport
    /// coordinates. The plural samples are authoritative when present; the
    /// legacy pair above is retained for direct controller tests which mount
    /// no row samples.
    public let referenceRows: [DirectoryScrollReferenceRow]
    /// Foremost mounted missing row in the current viewport, when that row is
    /// the geometric evidence for the visible gap.
    public let visibleMissingId: String?
    public let visibleMissingOrdinal: Int?
    public let boundaryOrdinal: Int?

    public init(boundaryId: String,
                distance: Double?,
                isPast: Bool,
                viewportLength: Double,
                layoutSerial: Int,
                referenceRowId: String? = nil,
                referenceMinY: Double? = nil,
                referenceRows: [DirectoryScrollReferenceRow] = [],
                visibleMissingId: String? = nil,
                visibleMissingOrdinal: Int? = nil,
                boundaryOrdinal: Int? = nil) {
        self.boundaryId = boundaryId
        self.distance = distance
        self.isPast = isPast
        self.viewportLength = viewportLength
        self.layoutSerial = layoutSerial
        self.referenceRowId = referenceRowId
        self.referenceMinY = referenceMinY
        self.referenceRows = referenceRows
        self.visibleMissingId = visibleMissingId
        self.visibleMissingOrdinal = visibleMissingOrdinal
        self.boundaryOrdinal = boundaryOrdinal
    }

    public var isNearEnd: Bool {
        guard !isPast,
              viewportLength > 0,
              let distance else { return false }
        return distance < viewportLength
    }
}

/// Small host-testable input seam implementing the one-gesture budget. It
/// contains no UIKit state: the production controller below feeds it real
/// pan, native deceleration and accepted native-accessibility movement.
/// Geometry alone cannot consume demand; a second page requires continued
/// toward-end input and a boundary different from the one that consumed the
/// first page.
public struct DirectoryScrollDemandMachine {
    public private(set) var requestedPages = 0
    private var gestureOpen = false
    private var movementAfterRequest = false
    private var lastCoverageEndOrdinal: Int?

    public init() {}

    public mutating func beginGesture() {
        if gestureOpen {
            endGesture()
        }
        gestureOpen = true
        requestedPages = 0
        movementAfterRequest = false
        lastCoverageEndOrdinal = nil
    }

    public mutating func endGesture() {
        gestureOpen = false
        requestedPages = 0
        movementAfterRequest = false
        lastCoverageEndOrdinal = nil
    }

    public mutating func noteMovement(_ movement: DirectoryScrollMovement) {
        guard gestureOpen,
              movement == .towardEnd,
              requestedPages > 0 else { return }
        movementAfterRequest = true
    }

    /// Admits at most two real reads for one continuous touch/inertia input.
    /// The second read must address a missing row beyond the coverage actually
    /// billed to the first read, rather than merely observing that the global
    /// first gap has changed.
    /// Cheap non-mutating admission check performed before any ordered page
    /// is assembled, so an exhausted, unmoved or already-covered gesture never
    /// pays for the 30-row scan it would be denied anyway.
    public func hasRemainingDemand(targetOrdinal: Int? = nil) -> Bool {
        guard gestureOpen,
              requestedPages < 2,
              requestedPages == 0 || movementAfterRequest else { return false }
        if requestedPages == 1,
           let targetOrdinal,
           targetOrdinal <= (lastCoverageEndOrdinal ?? -1) {
            return false
        }
        return true
    }

    public mutating func consumeDemand(boundaryId: String,
                                       nearEnd: Bool,
                                       movement: DirectoryScrollMovement,
                                       coverageEndOrdinal: Int,
                                       targetOrdinal: Int) -> Bool {
        guard gestureOpen,
              nearEnd,
              movement == .towardEnd,
              requestedPages < 2 else { return false }
        if requestedPages == 1 {
            guard movementAfterRequest,
                  targetOrdinal > (lastCoverageEndOrdinal ?? -1) else { return false }
        }
        requestedPages += 1
        lastCoverageEndOrdinal = coverageEndOrdinal
        movementAfterRequest = false
        return true
    }
}

/// One ordered automatic page chosen at dispatch time: the exact ids and
/// their ordinals, the coverage span, and the target ordinal the demand was
/// admitted against. Shared by the session directory and the workers panel —
/// the shape is pure data, the ordering truth behind it stays with the model.
public typealias AutomaticPageSelection = (ids: [String], ordinals: [Int], startOrdinal: Int, endOrdinal: Int, targetOrdinal: Int)

/// The data surface a scrolling directory answers from. The input controller
/// and its bounded demand machine are shared verbatim between the session
/// directory and the workers panel; everything the controller needs to know
/// about ordering, rows and reads lives behind this one seam, so neither
/// surface copies the other's input machine and neither owns the other's
/// cache. The controller itself holds no ordering truth: it only witnesses
/// geometry, input and demand.
@MainActor
struct DirectoryScrollScope {
    /// Latest layout stamp of this surface's arrangement, or nil while no
    /// layout exists. Stamps are minted by one global clock, so a replay of
    /// a dead arrangement's serial never matches a fresh arrangement.
    var layoutStamp: () -> Int?
    /// The authoritative row ordering of the current pass, or nil before
    /// the first window.
    var ordering: () -> [String]?
    /// The model-maintained first row without a body after the loaded
    /// contiguous prefix — frame-time consumers never scan the ordering.
    var boundary: () -> SessionDirectoryBoundary?
    /// Whether this row already carries a loaded body.
    var rowLoaded: (String) -> Bool
    /// Whether this row is marked with a failed read (sticky, retried only
    /// by the explicit user retry).
    var rowErrored: (String) -> Bool
    /// Whether this exact surface token still owns the surface's demand.
    var surfaceOwnerValid: (String) -> Bool
    /// Automatic bottom-edge admission: narrower than the manual button —
    /// no page error outstanding, exact current boundary, single-flight.
    var canAutomaticallyPage: (String) -> Bool
    /// Exact ordered automatic page chosen at dispatch time.
    var prepareAutomaticPage: (String, String?, Int?) -> AutomaticPageSelection?
    /// Dispatch one automatic bottom-edge page after mutation-time
    /// validation. Returns true only when a real RPC was issued.
    var loadAutomatic: (String, [String], (@MainActor ([String]) -> Bool)?) async -> Bool
}


/// Session-directory surface of the shared input controller: every callback
/// forwards to the established project-scoped model machinery — no new cache
/// and no second ordering anywhere.
@MainActor
func sessionDirectoryScrollScope(model: AppModel, projectKey: String) -> DirectoryScrollScope {
    DirectoryScrollScope(
        layoutStamp: { model.directoryLayoutStamps[projectKey] },
        ordering: { model.sessionOrder[projectKey] },
        boundary: { model.sessionDirectoryBoundaries[projectKey] },
        rowLoaded: { model.sessionSummary(for: $0) != nil },
        rowErrored: { model.sessionRowError(projectKey: projectKey, sessionId: $0) != nil },
        surfaceOwnerValid: { model.isProjectSurfaceOwner(projectKey: projectKey, owner: $0) },
        canAutomaticallyPage: { model.canAutomaticallyPageSessions(projectKey: projectKey, boundaryId: $0) },
        prepareAutomaticPage: { boundaryId, targetMissingId, targetOrdinalHint in
            model.prepareAutomaticSessionPage(projectKey: projectKey,
                                              boundaryId: boundaryId,
                                              targetMissingId: targetMissingId,
                                              targetOrdinalHint: targetOrdinalHint)
        },
        loadAutomatic: { boundaryId, preparedIds, admission in
            await model.loadAutomaticSessions(projectKey: projectKey,
                                              boundaryId: boundaryId,
                                              preparedIds: preparedIds,
                                              admission: admission)
        })
}

/// Workers-panel surface of the same shared input controller: every
/// callback forwards to the session-scoped worker-window machinery — the
/// panel never carries a second copy of the input machine, and the worker
/// pass never borrows the session directory's cache.
@MainActor
func workerPanelScrollScope(model: AppModel, sessionId: String) -> DirectoryScrollScope {
    DirectoryScrollScope(
        layoutStamp: { model.workerWindowLayoutStamps[sessionId] },
        ordering: { model.workerWindowOrders[sessionId] },
        boundary: { model.workerWindowBoundaries[sessionId] },
        rowLoaded: { model.workerRow(sessionId: sessionId, taskId: $0) != nil },
        rowErrored: { model.workerRowError(sessionId: sessionId, taskId: $0) != nil },
        surfaceOwnerValid: { model.isWorkerPanelSurfaceOwner(sessionId: sessionId, owner: $0) },
        canAutomaticallyPage: { model.canAutomaticallyPageWorkerRows(sessionId: sessionId, boundaryId: $0) },
        prepareAutomaticPage: { boundaryId, targetMissingId, targetOrdinalHint in
            model.prepareAutomaticWorkerRowPage(sessionId: sessionId,
                                                boundaryId: boundaryId,
                                                targetMissingId: targetMissingId,
                                                targetOrdinalHint: targetOrdinalHint)
        },
        loadAutomatic: { boundaryId, preparedIds, admission in
            await model.loadAutomaticWorkerRows(sessionId: sessionId,
                                                boundaryId: boundaryId,
                                                preparedIds: preparedIds,
                                                admission: admission)
        })
}

/// Production input controller for the scrolling directory surfaces
/// (session list and workers panel). It attaches to the actual scroll
/// surface without replacing SwiftUI's delegate or swallowing native
/// scrolling. Offset samples are accepted only during a touch pan or after
/// UIKit has reported real deceleration; layout and row insertion by
/// themselves never become input.
@MainActor
final class DirectoryScrollController: ObservableObject {
    private let scope: DirectoryScrollScope
    private var machine = DirectoryScrollDemandMachine()
    private var geometry: DirectoryScrollGeometry?
    private var geometrySerial = -1
    private var interactionAllowed = false
    private var surfaceOwner: String?
    private var gestureOpen = false
    private var touching = false
    private var inertiaActive = false
    private var lastTranslation = 0.0
    private var unconsumedTranslation = 0.0
    private var lastInertiaOffset: Double?
    private var unconsumedInertiaOffset = 0.0
    private var lastInertiaReferenceY: Double?
    private var lastInertiaReferenceRows: [DirectoryScrollReferenceRow] = []
    private var lastInertiaReferenceLayoutSerial = -1
    private var lastInertiaReferenceViewportLength: Double?
    private var lastInertiaReferenceOwner: String?
    private var requestInFlight = false
    private var requestEpoch = 0
    private var inFlightCoverage: Set<String> = []
    private var pendingVoiceOverPage: VoiceOverPageAction?
    /// Latest synchronous focus demand: identity, input epoch, whether the
    /// row intersected the stamped viewport when focus arrived, that row's
    /// stamped ordinal, and whether later stamped geometry proved a visibly
    /// focused row departed. Departure is not rearmed by a later layout; only
    /// a fresh focus input can establish visibility again.
    private var latestFocus: (id: String, epoch: Int, visible: Bool, ordinal: Int, invalidated: Bool)?
    private(set) var focusEpoch = 0
    /// The actual task of the currently registered automatic page, exposed so
    /// a focus handler can join it instead of starting a duplicate read.
    private(set) var inFlightPageTask: Task<Bool, Never>?
    var nativeScrollPerformer: ((DirectoryScrollEdge) -> Bool)?

    /// Immutable pre-forward witness for one accepted native bottom action.
    /// It is deliberately not a completion callback: synchronous layout can
    /// consume it before `accessibilityScroll` returns, and the one later
    /// layout can consume it after that return.
    private struct VoiceOverPageAction {
        let id: Int
        let inputEpoch: Int
        let owner: String
        let layoutSerial: Int
        let viewportLength: Double
        let initialDistance: Double
        let samples: [DirectoryScrollReferenceRow]
        let initiallyNearEnd: Bool
        let nativeScrollBaseline: (ObjectIdentifier, Double, Double)?
    }

    private var voiceOverInputEpoch = 0
    private var nextVoiceOverActionId = 0

    private func voiceOverSamples(from geometry: DirectoryScrollGeometry?) -> [DirectoryScrollReferenceRow] {
        guard let geometry else { return [] }
        var rows = geometry.referenceRows
        // Keep the stable boundary/proxy pair as an additional same-identity
        // witness when no mounted row with that identity is available. This
        // remains useful when the visible gap row is outside the viewport or
        // when only preheated mounted rows overlap the movement.
        if let id = geometry.referenceRowId,
           let minY = geometry.referenceMinY,
           !rows.contains(where: { $0.id == id }) {
            rows.append(DirectoryScrollReferenceRow(id: id,
                                                    ordinal: -1,
                                                    minY: minY,
                                                    height: -1))
        }
        return rows
    }

    private func voiceOverTranslationIsForward(_ action: VoiceOverPageAction,
                                               geometry: DirectoryScrollGeometry,
                                               requirePageLikeDisplacement: Bool) -> Bool {
        guard action.owner == (surfaceOwner ?? ""),
              action.layoutSerial == geometry.layoutSerial,
              action.viewportLength == geometry.viewportLength else { return false }

        let rowTranslationThreshold = requirePageLikeDisplacement ? 8.0 : 0.5
        let expectedTravel: Double
        if action.initialDistance > 0 {
            expectedTravel = min(action.viewportLength, action.initialDistance)
        } else {
            expectedTravel = action.viewportLength
        }
        let pageLikeThreshold = max(8, expectedTravel * 0.45)

        let before = Dictionary(uniqueKeysWithValues: action.samples.map { ($0.id, $0) })
        var forwardTranslations: [Double] = []
        var compared = 0
        for current in geometry.referenceRows {
            guard let old = before[current.id] else { continue }
            // Row expansion above the viewport is not evidence of user travel.
            // Only equal-height samples may be compared for direction.
            guard old.height > 0,
                  current.height == old.height else { continue }
            compared += 1
            let translation = old.minY - current.minY
            guard translation > rowTranslationThreshold else { return false }
            forwardTranslations.append(translation)
        }
        if compared > 0 {
            // One shared stable-height row is sufficient. When several rows
            // overlap, require one coherent translation rather than accepting
            // unrelated relayout merely because a majority drifted upward.
            let average = forwardTranslations.reduce(0, +) / Double(forwardTranslations.count)
            guard !requirePageLikeDisplacement || average >= pageLikeThreshold else { return false }
            let tolerance = max(16, average * 0.35)
            return forwardTranslations.allSatisfy { abs($0 - average) <= tolerance }
        }
        // Legacy direct-controller geometry has only the anchor pair. Treat a
        // materially upward movement of that same identity as forward native
        // translation; an unchanged or downward-moving anchor is not demand.
        guard let rowId = geometry.referenceRowId,
              let currentY = geometry.referenceMinY,
              let old = before[rowId] else { return false }
        let translation = old.minY - currentY
        guard translation > rowTranslationThreshold else { return false }
        return !requirePageLikeDisplacement || translation >= pageLikeThreshold
    }

    private func dispatchVoiceOverPage() {
        pendingVoiceOverPage = nil
        touching = false
        inertiaActive = false
        _ = requestAutomaticPage(bypassDemandBudget: true)
    }

    #if canImport(UIKit)
    private let io = DirectoryScrollUIKitIO()
    #endif

    init(scope: DirectoryScrollScope) {
        self.scope = scope
    }

    /// Session-directory constructor, unchanged for the established
    /// surfaces: the scope forwards into the project-scoped model
    /// machinery with no second cache of any kind.
    convenience init(model: AppModel, projectKey: String) {
        self.init(scope: sessionDirectoryScrollScope(model: model, projectKey: projectKey))
    }

    func updateGeometry(_ next: DirectoryScrollGeometry?,
                        serial: Int,
                        interactionAllowed: Bool,
                        surfaceOwner: String) {
        self.surfaceOwner = surfaceOwner
        self.interactionAllowed = interactionAllowed
        if !interactionAllowed {
            voiceOverInputEpoch += 1
            latestFocus = nil
            finishGesture()
        }
        if serial != geometrySerial {
            geometrySerial = serial
            geometry = nil
        }
        geometry = next
        invalidateVisibleFocusIfDeparted()

        if !interactionAllowed {
            pendingVoiceOverPage = nil
        } else if let action = pendingVoiceOverPage {
            if action.owner != (surfaceOwner ?? "")
                || action.inputEpoch != voiceOverInputEpoch
                || action.layoutSerial != (next?.layoutSerial ?? action.layoutSerial) {
                pendingVoiceOverPage = nil
            } else {
                attemptVoiceOverPage()
            }
        }
    }

    func inputBegan() {
        if gestureOpen {
            finishGesture()
        }
        voiceOverInputEpoch += 1
        machine.beginGesture()
        gestureOpen = true
        touching = true
        inertiaActive = false
        lastTranslation = 0
        unconsumedTranslation = 0
        lastInertiaOffset = nil
        unconsumedInertiaOffset = 0
        lastInertiaReferenceY = nil
        lastInertiaReferenceRows = []
        lastInertiaReferenceLayoutSerial = -1
        lastInertiaReferenceViewportLength = nil
        lastInertiaReferenceOwner = nil
        pendingVoiceOverPage = nil
    }

    @discardableResult
    func inputChanged(translation: Double) -> Task<Bool, Never>? {
        guard gestureOpen, touching else { return nil }
        let delta = translation - lastTranslation
        lastTranslation = translation
        if unconsumedTranslation != 0,
           delta != 0,
           (unconsumedTranslation > 0) != (delta > 0) {
            unconsumedTranslation = delta
        } else {
            unconsumedTranslation += delta
        }
        let movement: DirectoryScrollMovement
        if unconsumedTranslation < -0.5 {
            movement = .towardEnd
            unconsumedTranslation = 0
        } else if unconsumedTranslation > 0.5 {
            movement = .awayFromEnd
            unconsumedTranslation = 0
        } else {
            movement = .none
        }
        return registerMovement(movement)
    }

    func inputEnded() {
        guard gestureOpen else { return }
        touching = false
        lastInertiaOffset = nil
        #if canImport(UIKit)
        io.beginInertiaDecision()
        #endif
    }

    func inputCancelled() {
        finishGesture()
    }

    func inertiaBegan(offsetY: Double) {
        guard gestureOpen, !touching else { return }
        inertiaActive = true
        lastInertiaOffset = offsetY
        unconsumedInertiaOffset = 0
        lastInertiaReferenceY = geometry?.referenceMinY
        lastInertiaReferenceRows = geometry?.referenceRows ?? []
        lastInertiaReferenceLayoutSerial = geometry?.layoutSerial ?? -1
        lastInertiaReferenceViewportLength = geometry?.viewportLength
        lastInertiaReferenceOwner = surfaceOwner
    }



    @discardableResult
    func inertiaFrame(offsetY: Double) -> Task<Bool, Never>? {
        guard gestureOpen, inertiaActive, !touching else { return nil }
        let previousRows = lastInertiaReferenceRows
        let currentRows = geometry?.referenceRows ?? []
        defer { lastInertiaOffset = offsetY }
        let currentLayoutSerial = geometry?.layoutSerial ?? -1
        let currentViewportLength = geometry?.viewportLength
        if currentLayoutSerial != lastInertiaReferenceLayoutSerial
            || currentViewportLength != lastInertiaReferenceViewportLength
            || (surfaceOwner ?? "") != (lastInertiaReferenceOwner ?? "") {
            unconsumedInertiaOffset = 0
            lastInertiaReferenceRows = currentRows
            lastInertiaReferenceY = geometry?.referenceMinY
            lastInertiaReferenceLayoutSerial = currentLayoutSerial
            lastInertiaReferenceViewportLength = currentViewportLength
            lastInertiaReferenceOwner = surfaceOwner
            return nil
        }
        guard let previous = lastInertiaOffset else { return nil }
        let delta = offsetY - previous
        if delta == 0 {
            unconsumedInertiaOffset = 0
            lastInertiaReferenceRows = currentRows
            lastInertiaReferenceY = geometry?.referenceMinY
            lastInertiaReferenceLayoutSerial = currentLayoutSerial
            lastInertiaReferenceViewportLength = currentViewportLength
            lastInertiaReferenceOwner = surfaceOwner
            return nil
        }
        var reanchored = false
        if unconsumedInertiaOffset != 0,
           delta != 0,
           (unconsumedInertiaOffset > 0) != (delta > 0) {
            unconsumedInertiaOffset = delta
            reanchored = true
        } else {
            unconsumedInertiaOffset += delta
        }
        if reanchored {
            lastInertiaReferenceRows = currentRows
            lastInertiaReferenceY = geometry?.referenceMinY
            lastInertiaReferenceLayoutSerial = currentLayoutSerial
            lastInertiaReferenceViewportLength = currentViewportLength
            lastInertiaReferenceOwner = surfaceOwner
            return nil
        }

        // Native offset direction is only a compensation hint. Actual demand is
        // the accumulated signed displacement of rows visible at both ends of
        // the interval. No comparable mounted row means no inferred movement,
        // including in empty synthetic geometry.
        let before = Dictionary(uniqueKeysWithValues: previousRows.map { ($0.id, $0) })
        let viewportLength = geometry?.viewportLength ?? 0
        var displacement: Double = 0
        var comparableCount = 0
        for current in currentRows {
            guard let old = before[current.id],
                  old.ordinal >= 0,
                  old.ordinal == current.ordinal,
                  old.height > 0,
                  current.height == old.height,
                  rowIntersectsViewport(old, viewportLength: viewportLength),
                  rowIntersectsViewport(current, viewportLength: viewportLength) else { continue }
            comparableCount += 1
            displacement += old.minY - current.minY
        }
        if comparableCount == 0,
           let corroborated = disjointScreenDisplacement(previousRows: previousRows,
                                                         currentRows: currentRows,
                                                         viewportLength: viewportLength,
                                                         nativeDelta: delta) {
            displacement = corroborated
            comparableCount = 1
        }
        guard comparableCount > 0 else {
            guard abs(unconsumedInertiaOffset) > 0.25 else { return nil }
            unconsumedInertiaOffset = 0
            lastInertiaReferenceRows = currentRows
            lastInertiaReferenceY = geometry?.referenceMinY
            lastInertiaReferenceLayoutSerial = currentLayoutSerial
            lastInertiaReferenceViewportLength = currentViewportLength
            lastInertiaReferenceOwner = surfaceOwner
            return nil
        }
        displacement /= Double(comparableCount)

        let movement: DirectoryScrollMovement
        if displacement > 0.01 {
            movement = .towardEnd
        } else if displacement < -0.01 {
            movement = .awayFromEnd
        } else {
            movement = .none
        }
        if movement != .none || abs(unconsumedInertiaOffset) > 0.25 {
            unconsumedInertiaOffset = 0
            lastInertiaReferenceRows = currentRows
            lastInertiaReferenceY = geometry?.referenceMinY
            lastInertiaReferenceLayoutSerial = currentLayoutSerial
            lastInertiaReferenceViewportLength = currentViewportLength
            lastInertiaReferenceOwner = surfaceOwner
        }
        return registerMovement(movement)
    }

    private func rowIntersectsViewport(_ row: DirectoryScrollReferenceRow,
                                       viewportLength: Double) -> Bool {
        row.height > 0 && row.minY < viewportLength && row.minY + row.height > 0
    }

    /// Corroborates one leap between disjoint visible screens. Common mounted
    /// rows must agree with each other and with the native offset; at least
    /// one of those rows must belong to each real visible screen so preheated
    /// geometry alone cannot manufacture the transition.
    private func disjointScreenDisplacement(previousRows: [DirectoryScrollReferenceRow],
                                            currentRows: [DirectoryScrollReferenceRow],
                                            viewportLength: Double,
                                            nativeDelta: Double) -> Double? {
        let epsilon = 0.000001
        guard viewportLength > 0 else { return nil }

        func visibleOrdinals(_ rows: [DirectoryScrollReferenceRow]) -> [Int] {
            rows.filter {
                $0.ordinal >= 0 && rowIntersectsViewport($0, viewportLength: viewportLength)
            }.map(\.ordinal).sorted()
        }

        let beforeVisible = visibleOrdinals(previousRows)
        let afterVisible = visibleOrdinals(currentRows)
        guard let beforeLow = beforeVisible.first,
              let beforeHigh = beforeVisible.last,
              let afterLow = afterVisible.first,
              let afterHigh = afterVisible.last,
              Set(beforeVisible).isDisjoint(with: afterVisible) else { return nil }

        let beforeById = Dictionary(uniqueKeysWithValues: previousRows.map { ($0.id, $0) })
        var travels: [Double] = []
        var beforeAnchored = false
        var afterAnchored = false
        for current in currentRows {
            guard let previous = beforeById[current.id] else { continue }
            guard previous.ordinal >= 0,
                  previous.ordinal == current.ordinal,
                  previous.height > 0,
                  current.height == previous.height else { return nil }
            beforeAnchored = beforeAnchored || rowIntersectsViewport(previous, viewportLength: viewportLength)
            afterAnchored = afterAnchored || rowIntersectsViewport(current, viewportLength: viewportLength)
            travels.append(previous.minY - current.minY)
        }
        guard travels.count >= 2,
              beforeAnchored,
              afterAnchored,
              let firstTravel = travels.first,
              abs(firstTravel) > epsilon else { return nil }

        var totalTravel = 0.0
        for travel in travels {
            guard abs(travel - firstTravel) <= epsilon else { return nil }
            totalTravel += travel
        }
        let measuredTravel = totalTravel / Double(travels.count)
        guard abs(nativeDelta) > epsilon,
              measuredTravel * nativeDelta > 0,
              abs(abs(nativeDelta) - abs(measuredTravel)) <= epsilon else { return nil }
        if measuredTravel > 0 {
            guard afterLow > beforeLow,
                  afterHigh > beforeHigh else { return nil }
        } else {
            guard afterLow < beforeLow,
                  afterHigh < beforeHigh else { return nil }
        }
        return measuredTravel
    }

    func inertiaEnded() {
        inertiaActive = false
        lastInertiaOffset = nil
        lastInertiaReferenceRows = []
        finishGesture()
    }

    func inertiaUnavailable() {
        inertiaActive = false
        lastInertiaOffset = nil
        lastInertiaReferenceRows = []
        finishGesture()
    }


    /// Forwards every native accessibility direction unconditionally. Only
    /// an accepted forward native action is input truth, and it receives at
    /// most this action's single batch; native animation is not turned into
    /// a continuing gesture or an automatic follow-up.
    @discardableResult
    func voiceOverScrollAction(_ edge: DirectoryScrollEdge) -> Bool {
        // Every native accessibility action is a new input epoch. Invalidate
        // an older deferred page before the performer runs, including when the
        // performer rejects the action or re-enters this controller.
        voiceOverInputEpoch += 1
        pendingVoiceOverPage = nil
        nextVoiceOverActionId += 1

        // Capture the immutable baseline before calling the native performer.
        // Layout caused synchronously by that call can then be recognized when
        // the performer returns, without treating a nested gesture, nested
        // VoiceOver action or occlusion as this action's evidence.
        let priorGeometry = geometry
        #if canImport(UIKit)
        let nativeScrollBaseline = nativeScrollPerformer == nil
            ? io.nativeForwardScrollSnapshot()
            : nil
        #else
        let nativeScrollBaseline: (ObjectIdentifier, Double, Double)? = nil
        #endif
        let action = VoiceOverPageAction(
            id: nextVoiceOverActionId,
            inputEpoch: voiceOverInputEpoch,
            owner: surfaceOwner ?? "",
            layoutSerial: priorGeometry?.layoutSerial
                ?? scope.layoutStamp() ?? -1,
            viewportLength: priorGeometry?.viewportLength ?? 0,
            initialDistance: priorGeometry?.distance ?? 0,
            samples: voiceOverSamples(from: priorGeometry),
            initiallyNearEnd: priorGeometry?.isNearEnd ?? false,
            nativeScrollBaseline: nativeScrollBaseline)

        #if canImport(UIKit)
        let accepted = nativeScrollPerformer?(edge) ?? io.performNativeScroll(edge)
        #else
        guard let nativeScrollPerformer else { return false }
        let accepted = nativeScrollPerformer(edge)
        #endif
        guard edge == .bottom else {
            // Any other native direction is fresh input and revokes a queued
            // bottom batch before it can consume unrelated later layout.
            if !requestInFlight {
                requestEpoch += 1
            }
            return accepted
        }
        guard accepted else { return false }
        guard action.inputEpoch == voiceOverInputEpoch,
              action.owner == (surfaceOwner ?? "") else { return true }

        // A visible-placeholder focus batch already owns this single page.
        // Preserve its in-flight or early queued RPC rather than revoking it
        // by closing an unrelated gesture first.
        guard !requestInFlight else { return true }
        if gestureOpen {
            finishGesture()
        }

        // At the end, the accepted forward native action is itself sufficient
        // input truth. Away from the end, dispatch synchronously only when the
        // native call has already produced matching forward movement;
        // otherwise arm exactly one deferred witness for the matching layout.
        if action.initiallyNearEnd {
            dispatchVoiceOverPage()
        } else {
            pendingVoiceOverPage = action
            attemptVoiceOverPage()
        }
        return true
    }

    private func attemptVoiceOverPage() {
        guard let action = pendingVoiceOverPage,
              interactionAllowed,
              action.inputEpoch == voiceOverInputEpoch,
              action.owner == (surfaceOwner ?? ""),
              !requestInFlight,
              let geometry,
              geometry.layoutSerial == scope.layoutStamp(),
              geometry.layoutSerial == action.layoutSerial,
              geometry.viewportLength == action.viewportLength else { return }

        #if canImport(UIKit)
        guard let baseline = action.nativeScrollBaseline else {
            pendingVoiceOverPage = nil
            return
        }
        guard let current = io.nativeContentOffsetSnapshot(),
              current.0 == baseline.0 else {
            pendingVoiceOverPage = nil
            return
        }
        let nativeTravel = current.1 - baseline.1
        let requiredTravel = baseline.2
        let completedExpectedTravel = requiredTravel > 0 &&
            nativeTravel.isFinite &&
            nativeTravel + max(1, requiredTravel * 0.05) >= requiredTravel
        let movedTowardEnd = nativeTravel.isFinite && nativeTravel > 0

        guard voiceOverTranslationIsForward(
            action,
            geometry: geometry,
            requirePageLikeDisplacement: false) else { return }

        guard geometry.isNearEnd else {
            // A completed forward page away from the boundary consumes this
            // witness, but opening native motion or unrelated small relayout
            // must not. Scope or input changes invalidate it separately.
            if completedExpectedTravel {
                pendingVoiceOverPage = nil
            }
            return
        }

        guard movedTowardEnd else { return }
        dispatchVoiceOverPage()
        #else
        guard voiceOverTranslationIsForward(
            action,
            geometry: geometry,
            requirePageLikeDisplacement: action.nativeScrollBaseline == nil) else { return }

        guard geometry.isNearEnd else {
            // A completed forward page away from the boundary consumes this
            // witness, but opening native motion or unrelated small relayout
            // must not. Scope or input changes invalidate it separately.
            pendingVoiceOverPage = nil
            return
        }
        dispatchVoiceOverPage()
        #endif
    }

    #if canImport(UIKit)
    func attach(scroll: UIScrollView) {
        io.attach(scroll: scroll, controller: self)
    }

    /// Row probes only register weakly. Registration is not measurement and
    /// therefore never publishes geometry or invalidates the list body.
    fileprivate func registerNativeRow(rowId: String,
                                       ordinal: Int,
                                       layoutSerial: Int,
                                       probe: DirectoryScrollProbeUIView) {
        io.registerNativeRow(rowId: rowId,
                             ordinal: ordinal,
                             layoutSerial: layoutSerial,
                             probe: probe,
                             controller: self)
    }


    /// Performs the single native boundary lookup only after accepted
    /// toward-end input has already occurred. The render-time stamp carried by
    /// the mounted probe must still be the model's current stamp; an old row
    /// callback is never restamped with a newer generation.
    private func refreshNativeGeometryForRealIntent() {
        guard let order = scope.ordering(),
              let boundary = scope.boundary(),
              let layoutSerial = scope.layoutStamp(),
              layoutSerial >= 0 else {
            return
        }
        guard let measured = io.measureBoundary(boundary: boundary,
                                                order: order,
                                                layoutSerial: layoutSerial) else {
            return
        }
        if let current = geometry {
            guard current.boundaryId == measured.boundaryId,
                  current.layoutSerial == measured.layoutSerial else {
                return
            }
            // Native measurement can prove `.isPast`, but it does not know the
            // richer mounted-row samples or visible-missing fallback collected
            // by SwiftUI preferences. Merge rather than overwrite them.
            let visibleMissingGeometry = current.visibleMissingId != nil
            geometry = DirectoryScrollGeometry(
                boundaryId: measured.boundaryId,
                distance: visibleMissingGeometry
                    ? current.distance
                    : measured.distance ?? current.distance,
                isPast: visibleMissingGeometry ? current.isPast : measured.isPast,
                viewportLength: measured.viewportLength,
                layoutSerial: measured.layoutSerial,
                referenceRowId: measured.referenceRowId ?? current.referenceRowId,
                referenceMinY: measured.referenceMinY ?? current.referenceMinY,
                referenceRows: measured.referenceRows.isEmpty
                    ? current.referenceRows
                    : measured.referenceRows,
                visibleMissingId: measured.visibleMissingId ?? current.visibleMissingId,
                visibleMissingOrdinal: measured.visibleMissingOrdinal ?? current.visibleMissingOrdinal,
                boundaryOrdinal: measured.boundaryOrdinal ?? current.boundaryOrdinal)
        } else {
            geometry = measured
        }
    }
    #endif

    func detach() {
        pendingVoiceOverPage = nil
        voiceOverInputEpoch += 1
        requestEpoch += 1
        requestInFlight = false
        inFlightCoverage = []
        latestFocus = nil
        inFlightPageTask = nil
        geometry = nil
        geometrySerial = -1
        finishGesture()
        #if canImport(UIKit)
        io.detach()
        #endif
    }

    @discardableResult
    private func registerMovement(_ movement: DirectoryScrollMovement) -> Task<Bool, Never>? {
        guard gestureOpen else { return nil }
        machine.noteMovement(movement)
        guard movement == .towardEnd else { return nil }
        #if canImport(UIKit)
        refreshNativeGeometryForRealIntent()
        #endif
        return requestAutomaticPage()
    }

    /// Synchronously records the latest focus identity and whether its row
    /// intersected the stamped viewport at input time. No work is started or
    /// consumed here: the view's async handler validates and serves this
    /// demand, so a repeated callback can never duplicate a read, and a nil,
    /// loaded, errored or obscured focus merely clears the record. Distant
    /// explicit focus is preserved with visible == false.
    func focusChanged(sessionId: String?) {
        guard interactionAllowed,
              let sessionId,
              rowIsMissing(sessionId),
              rowIsHealthy(sessionId) else {
            focusEpoch += 1
            latestFocus = nil
            return
        }
        guard latestFocus?.id != sessionId else { return }
        focusEpoch += 1
        latestFocus = (id: sessionId,
                       epoch: focusEpoch,
                       visible: focusIsCurrentlyVisible(sessionId),
                       ordinal: stampedOrdinal(for: sessionId),
                       invalidated: false)
    }

    /// Once stamped geometry proves that a focus visible at input departed,
    /// the pending visible demand is dead even if that row later re-enters.
    /// Absence from a fresh valid stamped row sample is such proof; distant
    /// explicit focus is unaffected because it was never a visible demand.
    private func invalidateVisibleFocusIfDeparted() {
        guard interactionAllowed,
              var focus = latestFocus,
              focus.visible,
              !focus.invalidated,
              let geometry,
              geometry.layoutSerial == scope.layoutStamp() else { return }
        guard let row = geometry.referenceRows.first(where: { $0.id == focus.id }),
              rowIntersectsViewport(row, viewportLength: geometry.viewportLength) else {
            focus.invalidated = true
            latestFocus = focus
            return
        }
    }

    private func stampedOrdinal(for sessionId: String) -> Int {
        guard let geometry,
              geometry.layoutSerial == scope.layoutStamp(),
              let row = geometry.referenceRows.first(where: { $0.id == sessionId }) else { return -1 }
        return row.ordinal
    }

    /// Snapshot of the current focus demand for the view's async handler.
    /// Returns nil once the focus has moved on, loaded, errored or been
    /// revoked since it was recorded.
    func focusDemand(for sessionId: String) -> (epoch: Int, visibleAtInput: Bool, ordinal: Int)? {
        guard let latestFocus,
              latestFocus.id == sessionId,
              latestFocus.epoch == focusEpoch,
              !latestFocus.invalidated,
              interactionAllowed,
              rowIsMissing(sessionId),
              rowIsHealthy(sessionId) else { return nil }
        return (latestFocus.epoch, latestFocus.visible, latestFocus.ordinal)
    }

    /// True when the in-flight automatic page already billed this row, so a
    /// focus handler must join that shared flight rather than duplicate it.
    func coversInFlight(_ sessionId: String) -> Bool {
        inFlightCoverage.contains(sessionId)
    }

    /// Scope-backed row facts, named for the guard clauses that consume
    /// them: a placeholder row is one with NO body, and a row is healthy
    /// only while no sticky read failure is recorded for it.
    private func rowIsMissing(_ rowId: String) -> Bool {
        !scope.rowLoaded(rowId)
    }

    private func rowIsHealthy(_ rowId: String) -> Bool {
        !scope.rowErrored(rowId)
    }

    private func focusIsCurrentlyVisible(_ sessionId: String) -> Bool {
        guard let geometry,
              geometry.layoutSerial == scope.layoutStamp(),
              let row = geometry.referenceRows.first(where: { $0.id == sessionId }) else { return false }
        return rowIntersectsViewport(row, viewportLength: geometry.viewportLength)
    }


    /// Dispatches the shared automatic batch for the latest validated focus.
    /// Uses the LIVE model boundary rather than the last geometry snapshot:
    /// the focus's stamped mounted id and ordinal already prove demand, so a
    /// lagging published boundary or stale isNearEnd must not veto it.
    /// Returns nil when another read is in flight (the caller joins that task
    /// instead) or when the demand is no longer valid; never retries a failed
    /// row or window. The returned task runs to completion so awaiting it
    /// witnesses the installed body.
    @discardableResult
    func requestFocusedAutomaticPage(sessionId: String) -> Task<Bool, Never>? {
        guard interactionAllowed,
              !requestInFlight,
              let owner = surfaceOwner,
              scope.surfaceOwnerValid(owner),
              let focus = latestFocus,
              focus.id == sessionId,
              focus.epoch == focusEpoch,
              !focus.invalidated,
              (!focus.visible || focusIsCurrentlyVisible(sessionId)),
              rowIsMissing(sessionId),
              rowIsHealthy(sessionId),
              let liveBoundary = scope.boundary(),
              scope.canAutomaticallyPage(liveBoundary.rowId),
              let selection = scope.prepareAutomaticPage(liveBoundary.rowId,
                                                     sessionId,
                                                     focus.ordinal >= 0 ? focus.ordinal : nil),
              !selection.ids.isEmpty else { return nil }
        voiceOverInputEpoch += 1
        pendingVoiceOverPage = nil
        requestEpoch += 1
        let epoch = requestEpoch
        requestInFlight = true
        inFlightCoverage = Set(selection.ids)
        let focusAdmission: (@MainActor ([String]) -> Bool)? = { [weak self] actualIds in
            guard let self,
                  epoch == self.requestEpoch,
                  self.interactionAllowed,
                  self.scope.surfaceOwnerValid(owner),
                  self.focusEpoch == focus.epoch,
                  let currentFocus = self.latestFocus,
                  currentFocus.id == sessionId,
                  currentFocus.epoch == focus.epoch,
                  !currentFocus.invalidated,
                  (!currentFocus.visible || self.focusIsCurrentlyVisible(sessionId)),
                  self.rowIsMissing(sessionId),
                  rowIsHealthy(sessionId),
                  self.scope.boundary()?.rowId == liveBoundary.rowId,
                  actualIds.contains(sessionId) else { return false }
            self.inFlightCoverage = Set(actualIds)
            return true
        }
        let task = Task { [weak self] in
            guard let self else { return false }
            guard epoch == self.requestEpoch,
                  self.interactionAllowed,
                  self.scope.surfaceOwnerValid(owner),
                  self.focusEpoch == focus.epoch,
                  self.latestFocus?.id == sessionId,
                  self.latestFocus?.epoch == focus.epoch,
                  self.latestFocus?.invalidated == false,
                  (!focus.visible || self.focusIsCurrentlyVisible(sessionId)),
                  self.rowIsMissing(sessionId),
                  rowIsHealthy(sessionId),
                  self.scope.canAutomaticallyPage(liveBoundary.rowId) else {
                self.releaseRequest(epoch: epoch)
                return false
            }
            let loaded = await self.scope.loadAutomatic(liveBoundary.rowId,
                                                     selection.ids,
                                                     focusAdmission)
            self.releaseRequest(epoch: epoch)
            return loaded
        }
        inFlightPageTask = task
        return task
    }

    /// Production bounded replay seam. The model chooses the actual ordered
    /// page once, immediately before dispatch; the controller consumes demand
    /// only after that non-empty real selection exists and records those exact
    /// identifiers as in-flight coverage.
    @discardableResult
    func requestAutomaticPage(preferredMissingId: String? = nil,
                              bypassDemandBudget: Bool = false) -> Task<Bool, Never>? {
        guard interactionAllowed,
              !requestInFlight,
              let owner = surfaceOwner,
              scope.surfaceOwnerValid(owner),
              let geometry,
              geometry.layoutSerial == scope.layoutStamp(),
              geometry.isNearEnd,
              scope.canAutomaticallyPage(geometry.boundaryId) else { return nil }
        let targetMissingId = preferredMissingId ?? geometry.visibleMissingId
        let boundaryId = geometry.boundaryId
        let layoutSerial = geometry.layoutSerial
        let targetOrdinalHint: Int?
        if let targetMissingId {
            if targetMissingId == geometry.visibleMissingId,
               let visibleMissingOrdinal = geometry.visibleMissingOrdinal,
               visibleMissingOrdinal >= 0 {
                targetOrdinalHint = visibleMissingOrdinal
            } else {
                targetOrdinalHint = nil
            }
        } else {
            targetOrdinalHint = scope.boundary()?.ordinal
        }
        guard bypassDemandBudget || machine.hasRemainingDemand(targetOrdinal: targetOrdinalHint) else { return nil }
        guard let selection = scope.prepareAutomaticPage(boundaryId,
                                                     targetMissingId,
                                                     targetOrdinalHint),
              !selection.ids.isEmpty else { return nil }
        // Touch budget is deliberately not spent at queuing time: a queued
        // automatic read can be superseded before its RPC and must then cost
        // nothing. Admission is re-checked and billed inside the model read,
        // immediately before the actual session/list hits the wire.
        requestEpoch += 1
        let epoch = requestEpoch
        requestInFlight = true
        inFlightCoverage = Set(selection.ids)
        let demandAdmission: (@MainActor ([String]) -> Bool)? = { [weak self] actualIds in
            guard let self,
                  epoch == self.requestEpoch,
                  self.interactionAllowed,
                  self.scope.surfaceOwnerValid(owner),
                  self.scope.layoutStamp() == layoutSerial,
                  self.scope.boundary()?.rowId == boundaryId else { return false }
            let actualSet = Set(actualIds)
            var actualEndOrdinal = selection.startOrdinal - 1
            for (id, ordinal) in zip(selection.ids, selection.ordinals)
            where actualSet.contains(id) {
                actualEndOrdinal = ordinal
            }
            if !bypassDemandBudget,
               !self.machine.consumeDemand(boundaryId: boundaryId,
                                           nearEnd: true,
                                           movement: .towardEnd,
                                           coverageEndOrdinal: actualEndOrdinal,
                                           targetOrdinal: selection.targetOrdinal) {
                return false
            }
            self.inFlightCoverage = actualSet
            return true
        }
        let task = Task { [weak self] in
            guard let self else { return false }
            guard epoch == self.requestEpoch,
                  self.interactionAllowed,
                  self.scope.surfaceOwnerValid(owner),
                  self.scope.layoutStamp() == layoutSerial,
                  self.scope.canAutomaticallyPage(boundaryId) else {
                self.releaseRequest(epoch: epoch)
                return false
            }
            let loaded = await self.scope.loadAutomatic(boundaryId,
                                                     selection.ids,
                                                     demandAdmission)
            self.releaseRequest(epoch: epoch)
            return loaded
        }
        inFlightPageTask = task
        return task
    }

    private func releaseRequest(epoch: Int) {
        guard epoch == requestEpoch else { return }
        requestInFlight = false
        inFlightCoverage = []
        inFlightPageTask = nil
    }

    private func finishGesture(revoke: Bool = true) {
        // Revocation is runtime surface truth, not gesture state: a queued
        // VoiceOver batch must not survive detach, occlusion or fresh input
        // merely because its own gesture already closed.
        if revoke {
            requestEpoch += 1
            requestInFlight = false
            inFlightCoverage = []
            // This controller's handle is admission state, not ownership of a
            // read already accepted by the model. Clearing it prevents joins of
            // revoked parked work while the shared model read remains on wire.
            inFlightPageTask = nil
        }
        guard gestureOpen else { return }
        gestureOpen = false
        touching = false
        inertiaActive = false
        machine.endGesture()
        lastInertiaOffset = nil
        unconsumedTranslation = 0
        unconsumedInertiaOffset = 0
        lastInertiaReferenceY = nil
        lastInertiaReferenceRows = []
        lastInertiaReferenceLayoutSerial = -1
        lastInertiaReferenceViewportLength = nil
        lastInertiaReferenceOwner = nil
    }
}

/// Row-local probe. Multiple mounted rows may discover the same actual List;
/// the UIKit IO deduplicates that surface so only one pan target and one
/// display-link decision exist for it. The probe does not replace or
/// intercept the list delegate.
struct DirectoryScrollProbe: View {
    let controller: DirectoryScrollController
    let rowId: String
    let ordinal: Int
    let layoutSerial: Int

    var body: some View {
        #if canImport(UIKit)
        DirectoryScrollNativeProbe(controller: controller,
                                   rowId: rowId,
                                   ordinal: ordinal,
                                   layoutSerial: layoutSerial)
            .frame(width: 0, height: 0)
        #else
        Color.clear
            .frame(width: 0, height: 0)
        #endif
    }
}

#if canImport(UIKit)
private struct DirectoryScrollNativeProbe: UIViewRepresentable {
    let controller: DirectoryScrollController
    let rowId: String
    let ordinal: Int
    let layoutSerial: Int

    func makeUIView(context: Context) -> DirectoryScrollProbeUIView {
        let view = DirectoryScrollProbeUIView()
        view.isUserInteractionEnabled = false
        view.isAccessibilityElement = false
        view.backgroundColor = .clear
        view.controller = controller
        view.rowId = rowId
        view.ordinal = ordinal
        view.layoutSerial = layoutSerial
        return view
    }

    func updateUIView(_ uiView: DirectoryScrollProbeUIView, context: Context) {
        uiView.controller = controller
        uiView.rowId = rowId
        uiView.ordinal = ordinal
        uiView.layoutSerial = layoutSerial
        uiView.reportNow()
    }
}

private final class DirectoryScrollProbeUIView: UIView {
    weak var controller: DirectoryScrollController?
    var rowId = ""
    var ordinal = -1
    var layoutSerial = -1

    override func didMoveToWindow() {
        super.didMoveToWindow()
        reportNow()
    }

    override func didMoveToSuperview() {
        super.didMoveToSuperview()
        reportNow()
    }

    override func layoutSubviews() {
        super.layoutSubviews()
        reportNow()
    }

    func reportNow() {
        guard window != nil,
              let controller else { return }
        controller.registerNativeRow(rowId: rowId,
                                     ordinal: ordinal,
                                     layoutSerial: layoutSerial,
                                     probe: self)
    }

    fileprivate func nearestSuperview<ViewType: UIView>(of type: ViewType.Type) -> ViewType? {
        var current = superview
        while let view = current {
            if let match = view as? ViewType {
                return match
            }
            current = view.superview
        }
        return nil
    }
}
#endif

#if canImport(UIKit)
@MainActor
private final class DirectoryScrollUIKitIO: NSObject {
    private weak var scroll: UIScrollView?
    private weak var controller: DirectoryScrollController?
    private weak var anchorProbe: DirectoryScrollProbeUIView?
    private weak var anchorCollection: UICollectionView?
    private var anchorRowId = ""
    private var anchorOrdinal = -1
    private var anchorLayoutSerial = -1

    private var frameLink: CADisplayLink?
    private var installed = false
    private var decidingInertia = false
    private var monitoringInertia = false

    func attach(scroll: UIScrollView, controller: DirectoryScrollController) {
        if self.scroll === scroll,
           self.controller === controller,
           installed {
            return
        }
        detach()
        self.scroll = scroll
        self.controller = controller
        scroll.panGestureRecognizer.addTarget(self, action: #selector(panEvent(_:)))
        installed = true
    }

    /// Keeps one weak mounted anchor. A visible anchor is never replaced by an
    /// offscreen preheated row; a visible candidate replaces an absent or
    /// no-longer-visible anchor. The enclosing scroll view is bound through a
    /// plain UIScrollView ancestor walk independently of collection-layout
    /// availability, preserving pan and native accessibility scrolling.
    func registerNativeRow(rowId: String,
                           ordinal: Int,
                           layoutSerial: Int,
                           probe: DirectoryScrollProbeUIView,
                           controller: DirectoryScrollController) {
        guard ordinal >= 0,
              layoutSerial >= 0,
              probe.window != nil,
              let enclosingScroll = probe.nearestSuperview(of: UIScrollView.self) else {
            return
        }

        attach(scroll: enclosingScroll, controller: controller)

        let collection = probe.nearestSuperview(of: UICollectionView.self)
        let candidateVisible: Bool
        if let collection,
           let cell = probe.nearestSuperview(of: UICollectionViewCell.self),
           collection.indexPath(for: cell) != nil {
            candidateVisible = isVisible(cell: cell, collection: collection)
        } else {
            candidateVisible = false
        }

        if anchorProbe === probe {
            anchorRowId = rowId
            anchorOrdinal = ordinal
            anchorLayoutSerial = layoutSerial
            anchorCollection = collection
            return
        }

        let hasAnchor = anchorProbe != nil
        let currentVisible = isAnchorVisible()
        guard !hasAnchor || (!currentVisible && candidateVisible) else {
            return
        }

        anchorProbe = probe
        anchorCollection = collection
        anchorRowId = rowId
        anchorOrdinal = ordinal
        anchorLayoutSerial = layoutSerial
    }

    /// Measures only at real toward-end intent. Exactly one collection-layout
    /// lookup is made, for the boundary row itself. The predecessor remains
    /// served by stamped SwiftUI preferences rather than a second native query.
    func measureBoundary(boundary: SessionDirectoryBoundary,
                         order: [String],
                         layoutSerial: Int) -> DirectoryScrollGeometry? {
        guard anchorLayoutSerial == layoutSerial,
              anchorOrdinal >= 0,
              anchorOrdinal < order.count,
              order[anchorOrdinal] == anchorRowId,
              boundary.ordinal >= 0,
              boundary.ordinal < order.count,
              order[boundary.ordinal] == boundary.rowId,
              let probe = anchorProbe,
              let collection = anchorCollection,
              let boundScroll = scroll,
              let probeWindow = probe.window,
              collection.window === probeWindow,
              boundScroll.window === probeWindow,
              probe.nearestSuperview(of: UIScrollView.self) === boundScroll,
              probe.nearestSuperview(of: UICollectionView.self) === collection,
              let cell = probe.nearestSuperview(of: UICollectionViewCell.self),
              let anchorIndexPath = collection.indexPath(for: cell),
              isVisible(cell: cell, collection: collection),
              anchorIndexPath.section < collection.numberOfSections else {
            return nil
        }

        let sectionItemCount = collection.numberOfItems(inSection: anchorIndexPath.section)
        guard anchorIndexPath.section >= 0,
              let boundaryItem = DirectoryScrollNativePath.boundaryItemIndex(
                anchorOrdinal: anchorOrdinal,
                anchorItem: anchorIndexPath.item,
                boundaryOrdinal: boundary.ordinal,
                sessionCount: order.count,
                sectionItemCount: sectionItemCount) else {
            return nil
        }
        let boundaryPath = IndexPath(item: boundaryItem,
                                     section: anchorIndexPath.section)

        guard let boundaryAttributes = collection.layoutAttributesForItem(at: boundaryPath),
              boundaryAttributes.indexPath == boundaryPath else {
            return nil
        }

        let boundaryFrame = boundaryAttributes.frame
        let viewportFrame = collection.bounds
        guard boundaryFrame.width > 0,
              boundaryFrame.height > 0,
              viewportFrame.width > 0,
              viewportFrame.height > 0 else {
            return nil
        }

        let measured = DirectoryScrollMeasurement.measure(viewport: viewportFrame,
                                                          boundary: boundaryFrame,
                                                          preceding: nil)
        return DirectoryScrollGeometry(boundaryId: boundary.rowId,
                                       distance: measured.distance,
                                       isPast: measured.isPast,
                                       viewportLength: viewportFrame.height,
                                       layoutSerial: layoutSerial,
                                       boundaryOrdinal: boundary.ordinal)
    }

    private func isAnchorVisible() -> Bool {
        guard let probe = anchorProbe,
              let collection = anchorCollection,
              let cell = probe.nearestSuperview(of: UICollectionViewCell.self),
              collection.indexPath(for: cell) != nil else {
            return false
        }
        return isVisible(cell: cell, collection: collection)
    }

    private func isVisible(cell: UICollectionViewCell,
                           collection: UICollectionView) -> Bool {
        let frame = cell.convert(cell.bounds, to: collection)
        let overlap = frame.intersection(collection.bounds)
        return overlap.width > 1 && overlap.height > 1
    }

    @objc private func panEvent(_ recognizer: UIPanGestureRecognizer) {
        guard let scroll,
              let controller else { return }
        let translation = Double(recognizer.translation(in: scroll).y)
        switch recognizer.state {
        case .began:
            invalidateFrameLink()
            controller.inputBegan()
            controller.inputChanged(translation: translation)
        case .changed:
            controller.inputChanged(translation: translation)
        case .ended:
            controller.inputEnded()
        case .cancelled, .failed:
            controller.inputCancelled()
        default:
            break
        }
    }

    /// UIKit commonly raises isDecelerating only after touch end. Inspect the
    /// actual flag on the next rendered frame: if it is present, that native
    /// inertia continues the same gesture; if absent, the gesture ends there.
    /// No wall-clock grace period is invented.
    func beginInertiaDecision() {
        guard installed, scroll != nil else {
            controller?.inertiaUnavailable()
            return
        }
        decidingInertia = true
        monitoringInertia = false
        installFrameLink()
    }

    private func installFrameLink() {
        frameLink?.invalidate()
        let link = CADisplayLink(target: self, selector: #selector(frameEvent(_:)))
        link.add(to: .main, forMode: .common)
        frameLink = link
    }

    @objc private func frameEvent(_ link: CADisplayLink) {
        guard let scroll,
              let controller else {
            invalidateFrameLink()
            return
        }
        let decelerating = scroll.isDecelerating
        if decelerating {
            let offsetY = Double(scroll.contentOffset.y)
            if !monitoringInertia {
                monitoringInertia = true
                decidingInertia = false
                controller.inertiaBegan(offsetY: offsetY)
            }
            controller.inertiaFrame(offsetY: offsetY)
            return
        }
        let wasMonitoring = monitoringInertia
        let wasDeciding = decidingInertia
        invalidateFrameLink()
        if wasMonitoring {
            controller.inertiaEnded()
        } else if wasDeciding {
            controller.inertiaUnavailable()
        }
    }

    private func invalidateFrameLink() {
        decidingInertia = false
        monitoringInertia = false
        frameLink?.invalidate()
        frameLink = nil
    }

    func performNativeScroll(_ edge: DirectoryScrollEdge) -> Bool {
        guard let scroll else { return false }
        let direction: UIAccessibilityScrollDirection
        switch edge {
        case .top: direction = .up
        case .bottom: direction = .down
        case .leading: direction = .left
        case .trailing: direction = .right
        }
        return scroll.accessibilityScroll(direction)
    }

    func nativeContentOffsetSnapshot() -> (ObjectIdentifier, Double)? {
        guard let scroll else { return nil }
        return (ObjectIdentifier(scroll), Double(scroll.contentOffset.y))
    }

    func nativeForwardScrollSnapshot() -> (ObjectIdentifier, Double, Double)? {
        guard let scroll else { return nil }
        let offset = Double(scroll.contentOffset.y)
        let maximumOffset = Double(scroll.contentSize.height +
                                   scroll.adjustedContentInset.bottom -
                                   scroll.bounds.height)
        let availableForward = max(0, maximumOffset - offset)
        let requiredTravel = min(Double(scroll.bounds.height), availableForward)
        return (ObjectIdentifier(scroll), offset, requiredTravel)
    }

    func detach() {
        invalidateFrameLink()
        if installed, let scroll {
            scroll.panGestureRecognizer.removeTarget(self, action: #selector(panEvent(_:)))
        }
        installed = false
        scroll = nil
        controller = nil
        anchorProbe = nil
        anchorCollection = nil
        anchorRowId = ""
        anchorOrdinal = -1
        anchorLayoutSerial = -1
    }
}
#endif

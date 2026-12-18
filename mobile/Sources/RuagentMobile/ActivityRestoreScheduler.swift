import Foundation

/// reader-s1-invariants-audit: the activity restore scheduler — the
/// SINGLE scheduling path for cross-snapshot anchor restores. Frames
/// and the saved displacement live in ONE coordinate space (the
/// activity viewport's named space); every effect is derived from
/// them differentially, so nothing depends on global/window geometry.
///
/// The invariants the machine enforces structurally:
/// 1. An anchor hit NEVER writes the stale full-page offset — the
///    machine has no access to it at all.
/// 2. The segment expands first; only once expansion is EFFECTIVE
///    (its rows report frames) may anything else happen.
/// 3. A target without a frame gets exactly ONE non-animated locate
///    (scrollTo of the stable row key) — never repeated, never a
///    timer.
/// 4. The calibration write happens exactly once, when the target
///    row's real frame exists, as a viewport-space differential.
/// 5. User scrolling or unmounting cancels everything — the machine
///    never writes again, and completed restores never fight the
///    reader either.
public struct ActivityRestoreScheduler: Equatable, Sendable {

    public enum Effect: Equatable, Sendable {
        /// Expand this closed segment so its rows can materialize.
        case expandSegment(Int)
        /// Bring this stable row key into layout — exactly once, no
        /// animation, only after expansion is effective.
        case locateRow(String)
        /// The one scroll-write of the whole restore, already the
        /// final scroll position.
        case calibrate(Double)
    }

    public enum State: Equatable, Sendable {
        /// Waiting for expansion to become effective.
        case awaitingExpansion
        /// Expansion effective; the target row has no frame yet and
        /// the single locate has not fired.
        case awaitingLocation
        /// The locate fired; waiting for the row's real frame.
        case awaitingFrame
        /// The calibration write fired — the restore is done.
        case done
        /// User scroll or unmount ended the restore.
        case cancelled
    }

    public let rowKey: String
    public let expandSegment: Int?
    public let savedViewportY: Double
    public private(set) var state: State

    public init(rowKey: String, expandSegment: Int?, savedViewportY: Double) {
        self.rowKey = rowKey
        self.expandSegment = expandSegment
        self.savedViewportY = savedViewportY
        self.state = expandSegment == nil ? .awaitingLocation : .awaitingExpansion
    }

    /// One layout pass: frames are viewport-space minY positions of
    /// currently rendered rows; `expansionEffective` means the
    /// expanded segment's rows are actually laid out. Returns the
    /// effects this pass must perform — at most one step at a time.
    public mutating func onFrames(
        _ frames: [String: Double],
        expansionEffective: Bool,
        currentOffset: Double
    ) -> [Effect] {
        switch state {
        case .awaitingExpansion:
            // Already-visible target rows never wait for expansion
            // bookkeeping — they calibrate directly.
            if let rowMinY = frames[rowKey] {
                return calibrate(rowMinY: rowMinY, currentOffset: currentOffset)
            }
            guard expansionEffective else {
                return expandSegment.map { [.expandSegment($0)] } ?? []
            }
            state = .awaitingLocation
            return locateIfNeeded(frames, currentOffset: currentOffset)
        case .awaitingLocation:
            if let rowMinY = frames[rowKey] {
                return calibrate(rowMinY: rowMinY, currentOffset: currentOffset)
            }
            return locateIfNeeded(frames, currentOffset: currentOffset)
        case .awaitingFrame:
            guard let rowMinY = frames[rowKey] else { return [] }
            return calibrate(rowMinY: rowMinY, currentOffset: currentOffset)
        case .done, .cancelled:
            return []
        }
    }

    private mutating func locateIfNeeded(
        _ frames: [String: Double], currentOffset: Double
    ) -> [Effect] {
        guard frames[rowKey] == nil else { return [] }
        state = .awaitingFrame
        return [.locateRow(rowKey)]
    }

    private mutating func calibrate(
        rowMinY: Double, currentOffset: Double
    ) -> [Effect] {
        state = .done
        // Frames are viewport-space: the row's document position is
        // frameMinY + currentOffset; writing (document position − the
        // saved viewport displacement) lands the row exactly where the
        // reader left it — in ONE write.
        let write = max(0, rowMinY + currentOffset - savedViewportY)
        return [.calibrate(write)]
    }

    /// Active user scrolling ends the restore — before OR after any
    /// step fired. Completed restores are already inert; cancelling
    /// them is a no-op either way.
    public mutating func userScrolled() {
        if state != .done { state = .cancelled }
    }

    /// Unmount/close cancellation — the same terminal state.
    public mutating func cancel() {
        if state != .done { state = .cancelled }
    }
}

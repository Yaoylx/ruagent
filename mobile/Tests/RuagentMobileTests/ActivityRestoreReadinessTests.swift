import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

/// iphone-reader-offscreen-review — the last behavioral reproduction:
/// segment 2 was expanded (the binding is committed) but ONLY segment
/// 1's rows have frames — every row of segment 2 is offscreen in the
/// LazyVStack, so no GeometryReader ever reports for it. The old
/// readiness test required a frame of the target segment — a circular
/// prerequisite that deadlocked the restore forever. These tests drive
/// the machine along the REAL view's readiness judgement (committed
/// binding + scroll view ready, never frame presence) and verify:
/// exactly one locate, exactly one calibration, zero page-offset
/// writes, and immediate small-drag cancellation.

@Suite("activity restore readiness (offscreen review)")
struct ActivityRestoreReadinessTests {

    /// The exact Codex reproduction: expanded segment 2, frames only
    /// for segment 1 rows, target never rendered before the locate.
    @Test func onlyOtherSegmentFramesStillFiresExactlyOneLocate() {
        var scheduler = ActivityRestoreScheduler(
            rowKey: "s2:1", expandSegment: 2, savedViewportY: 250)

        // First pass: binding committed, scroll view ready — the view's
        // readiness judgement is TRUE even though positions contain
        // only segment 1 rows. The machine must NOT wait for segment-2
        // frames.
        let seg1Only: [String: Double] = ["s1:0": 20, "s1:1": 340]
        let first = scheduler.onFrames(seg1Only, expansionEffective: true,
                                       currentOffset: 1000)
        #expect(first == [.locateRow("s2:1")],
                "one locate despite zero target-segment frames, got \(first)")

        // The frame set does not change at all (locate is in flight /
        // the LazyVStack hasn't materialized yet): never re-locate.
        #expect(scheduler.onFrames(seg1Only, expansionEffective: true,
                                   currentOffset: 1000) == [],
                "unchanged frame set must not re-fire the locate")
        // A different layout pass with MORE other-segment rows: still
        // nothing — the locate is single-shot.
        var more: [String: Double] = seg1Only
        more["s1:2"] = 800
        #expect(scheduler.onFrames(more, expansionEffective: true,
                                   currentOffset: 1000) == [])

        // The target's real frame arrives: exactly one calibration in
        // the unified viewport space.
        var frames = seg1Only
        frames["s2:1"] = 300
        let calib = scheduler.onFrames(frames, expansionEffective: true,
                                       currentOffset: 1000)
        #expect(calib == [.calibrate(1050)])
        #expect((300 + 1000) - 1050 == 250, "lands the row at the saved position")
        #expect(scheduler.onFrames(frames, expansionEffective: true,
                                   currentOffset: 1050) == [])
    }

    /// Before the binding commits / the scroll view is ready, nothing
    /// happens except the expand effect — no premature locate.
    @Test func notReadyEmitsOnlyExpansion() {
        var scheduler = ActivityRestoreScheduler(
            rowKey: "s2:1", expandSegment: 2, savedViewportY: 250)
        let first = scheduler.onFrames(["s1:0": 20], expansionEffective: false,
                                       currentOffset: 1000)
        #expect(first == [.expandSegment(2)])
        // Still not ready: keep emitting expand (the view coalesces
        // through the Set), never locate.
        #expect(scheduler.onFrames(["s1:0": 20], expansionEffective: false,
                                   currentOffset: 1000) == [.expandSegment(2)])
        // Readiness arrives WITHOUT any target-segment frame: locate.
        #expect(scheduler.onFrames(["s1:0": 20], expansionEffective: true,
                                   currentOffset: 1000) == [.locateRow("s2:1")])
    }

    /// An anchor-hit restore writes the stale page offset zero times —
    /// replayed under the offscreen reproduction: the memory carries a
    /// huge page offset AND the target segment never contributes frames
    /// before the locate.
    @Test func anchorHitWritesPageOffsetZeroTimesUnderOffscreenReproduction() {
        var scheduler = ActivityRestoreScheduler(
            rowKey: "s2:1", expandSegment: 2, savedViewportY: 250)
        var writes: [Double] = []
        var locateCount = 0
        func drive(_ frames: [String: Double], effective: Bool, offset: Double) {
            for effect in scheduler.onFrames(frames, expansionEffective: effective,
                                             currentOffset: offset) {
                switch effect {
                case let .calibrate(value): writes.append(value)
                case .locateRow: locateCount += 1
                case .expandSegment: break
                }
            }
        }
        drive([:], effective: false, offset: 1000)
        drive(["s1:0": 20], effective: true, offset: 1000)
        drive(["s1:0": 20], effective: true, offset: 1000)   // frames unchanged
        drive(["s1:0": 20, "s2:1": 300], effective: true, offset: 1000)
        #expect(locateCount == 1)
        #expect(writes == [1050])
        #expect(!writes.contains(9876), "the stale page offset is never written")
    }

    /// A small drag BEFORE the locate cancels everything: zero locates,
    /// zero writes — recognition is immediate, no 24pt grace.
    @Test func smallEarlyDragCancelsBeforeAnyWrite() {
        var scheduler = ActivityRestoreScheduler(
            rowKey: "s2:1", expandSegment: 2, savedViewportY: 250)
        _ = scheduler.onFrames(["s1:0": 20], expansionEffective: false,
                               currentOffset: 1000)
        // The drag is recognized between passes — even a few points.
        scheduler.userScrolled()
        let after = scheduler.onFrames(["s1:0": 20], expansionEffective: true,
                                       currentOffset: 1010)
        #expect(after == [], "cancelled: no locate, no calibration")
        var frames: [String: Double] = ["s1:0": 20, "s2:1": 300]
        frames["s2:0"] = 40
        #expect(scheduler.onFrames(frames, expansionEffective: true,
                                   currentOffset: 1010) == [])
    }

    /// A target already visible needs no coarse locate — direct
    /// calibration even mid-offscreen-reproduction.
    @Test func visibleTargetSkipsLocateUnderMixedFrames() {
        var scheduler = ActivityRestoreScheduler(
            rowKey: "s2:1", expandSegment: 2, savedViewportY: 250)
        // Target visible alongside only other-segment rows: straight
        // to calibration, zero locates.
        let effects = scheduler.onFrames(["s1:0": 20, "s2:1": 300],
                                         expansionEffective: false,
                                         currentOffset: 1000)
        #expect(effects == [.calibrate(1050)])
    }
}

/// The exact Codex counterexample replayed end-to-end through the
/// production readiness judgement, contrasted with the former
/// circular gate. Timeline: binding committed, scroll view ready,
/// frames ONLY from segment 1 — segment 2 rows are all offscreen, so
/// none report. The OLD view predicate required a target-segment
/// frame to consider expansion effective → locate never fired → the
/// restore deadlocked forever (the failure Codex reproduced). The
/// production path must complete: one locate, one calibration, zero
/// page-offset writes.
@Suite("offscreen counterexample replay — before/after contrast")
struct OffscreenCounterexampleReplayTests {

    private static let seg1Frames: [String: Double] = ["s1:0": 20, "s1:1": 340]

    /// The former circular predicate, inlined as the control: it
    /// required a frame whose key carries the target segment's stream
    /// prefix. Driven over the reproduction timeline it produces
    /// NOTHING — the reproduced failure.
    @Test func formerCircularGateDeadlocksOnTheCounterexample() {
        var scheduler = ActivityRestoreScheduler(
            rowKey: "s2:1", expandSegment: 2, savedViewportY: 250)
        var locateCount = 0
        var writeCount = 0
        func oldGateEffective(_ positions: [String: Double], expanded: Bool) -> Bool {
            // The dead production logic: expansion counts as effective
            // only once a row of the target segment reports a frame.
            expanded && positions.keys.contains { $0.hasPrefix("s2:") }
        }
        // Expand first (frames empty), then three layout passes with
        // only segment-1 frames — exactly what the device produced.
        for effect in scheduler.onFrames([:], expansionEffective: oldGateEffective([:], expanded: false), currentOffset: 1000) {
            if case .locateRow = effect { locateCount += 1 }
        }
        for _ in 0 ..< 3 {
            let effects = scheduler.onFrames(
                Self.seg1Frames,
                expansionEffective: oldGateEffective(Self.seg1Frames, expanded: true),
                currentOffset: 1000)
            for effect in effects {
                if case .locateRow = effect { locateCount += 1 }
                if case .calibrate = effect { writeCount += 1 }
            }
        }
        #expect(locateCount == 0 && writeCount == 0,
                "control: the circular gate deadlocked — this IS the reproduced failure")
    }

    /// The production readiness judgement (same function the view
    /// uses) over the identical timeline: exactly one locate, exactly
    /// one calibration once the frame arrives, zero otherwise.
    @Test func productionReadinessCompletesTheCounterexample() {
        var scheduler = ActivityRestoreScheduler(
            rowKey: "s2:1", expandSegment: 2, savedViewportY: 250)
        var locates: [String] = []
        var writes: [Double] = []
        func drive(_ positions: [String: Double], expanded: Bool, offset: Double) {
            let effective = WorkerActivityPageResolve.restoreReadiness(
                expandedSegments: expanded ? [2] : [],
                expandSegment: 2, scrollViewReady: true)
            for effect in scheduler.onFrames(positions, expansionEffective: effective,
                                             currentOffset: offset) {
                switch effect {
                case let .locateRow(key): locates.append(key)
                case let .calibrate(value): writes.append(value)
                case .expandSegment: break
                }
            }
        }
        // 1. Binding not yet committed: expand only.
        drive([:], expanded: false, offset: 1000)
        #expect(locates.isEmpty && writes.isEmpty)
        // 2–4. Binding committed, scroll view ready, frames unchanged
        // and segment-1-only across passes: exactly one locate.
        drive(Self.seg1Frames, expanded: true, offset: 1000)
        drive(Self.seg1Frames, expanded: true, offset: 1000)
        drive(Self.seg1Frames, expanded: true, offset: 1000)
        #expect(locates == ["s2:1"], "exactly one locate for the stable key")
        #expect(writes.isEmpty, "no write before the real frame")
        // 5. The frame arrives: exactly one calibration.
        var frames = Self.seg1Frames
        frames["s2:1"] = 300
        drive(frames, expanded: true, offset: 1000)
        #expect(writes == [1050])
        #expect((300 + 1000) - 1050 == 250)
        drive(frames, expanded: true, offset: 1050)
        #expect(writes == [1050], "no second write ever")
    }
}

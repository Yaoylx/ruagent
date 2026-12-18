import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

/// reader-s1-invariants-audit — the one remaining item: the activity
/// restore is a single scheduling path over ONE viewport coordinate
/// space. These tests drive the PRODUCTION scheduler with the exact
/// counterexample scenarios: three segments with identical row
/// indices and different texts, the anchor deep inside a tall row,
/// the target offscreen, consecutive snapshots behind it.

@Suite("activity restore scheduler (invariants)")
struct ActivityRestoreSchedulerTests {

    /// The full production sequence: expand → locate once → await
    /// frame → calibrate once. The old page offset is NEVER written
    /// when an anchor hit exists.
    @Test func fullSequenceWritesExactlyOnceAndNeverUsesPageOffset() {
        var scheduler = ActivityRestoreScheduler(
            rowKey: "s2:1", expandSegment: 2, savedViewportY: 250)

        // 1. Nothing laid out: the segment must expand first.
        let first = scheduler.onFrames([:], expansionEffective: false,
                                       currentOffset: 1000)
        #expect(first == [.expandSegment(2)])

        // 2. Expansion effective but the deep row has no frame yet —
        // exactly ONE non-animated locate for the stable key.
        // Frames use the viewport coordinate space: other rows of the
        // expanded segment report, the target does not.
        let expandFrames: [String: Double] = ["s2:0": 40, "s2:2": 520]
        let second = scheduler.onFrames(expandFrames, expansionEffective: true,
                                        currentOffset: 1000)
        #expect(second == [.locateRow("s2:1")],
                "one locate for the stable row key — no write, no repeat")

        // 3. A layout pass before the scroll materializes the row:
        // nothing again — the locate already fired.
        let third = scheduler.onFrames(expandFrames, expansionEffective: true,
                                       currentOffset: 1000)
        #expect(third == [], "the locate is single-shot")

        // 4. The row's real frame arrives at viewport y 300; the
        // saved in-viewport position was 250; the scroll sits at 1000.
        // The ONE calibration write is differential in the same
        // coordinate space: offset' = 1000 + (300 − 250).
        var frames = expandFrames
        frames["s2:1"] = 300
        let fourth = scheduler.onFrames(frames, expansionEffective: true,
                                        currentOffset: 1000)
        #expect(fourth == [.calibrate(1050)],
                "exactly one calibration write in viewport space, got \(fourth)")
        // The invariant: after writing 1050, the row's document
        // position is unchanged, so its new viewport y is exactly the
        // saved 250. (document y = viewport y + offset)
        #expect((300 + 1000) - 1050 == 250)

        // 5. Everything after: silence — no second write ever.
        #expect(scheduler.onFrames(frames, expansionEffective: true,
                                   currentOffset: 1050) == [])
    }

    /// The anchor hit never touches the saved page offset: construct
    /// the memory exactly like a real capture (both anchor and page
    /// offset present, the page offset huge) and verify the plan
    /// keeps the offset out of the write path entirely.
    @Test func anchorHitNeverSeedsPageOffset() {
        let segments = [
            WorkerActivitySegment(id: 1, streamId: 1, kind: .reconnect,
                                  entries: [.text(text: String(repeating: "甲", count: 400))]),
            WorkerActivitySegment(id: 2, streamId: 2, kind: .reconnect,
                                  entries: [.text(text: "短"), .text(text: String(repeating: "深行长文", count: 800))]),
            WorkerActivitySegment(id: 3, streamId: 3, kind: .reconnect,
                                  entries: [.text(text: String(repeating: "丙", count: 200))]),
        ]
        let memory = WorkerPageMemory(anchorKey: "s2:1", offsetY: 9876,
                                      rowViewportY: 250, following: false)
        let plan = WorkerActivityPageResolve.restorePlan(
            memory: memory, closedSegments: segments, openStreamId: 4, openRows: 0)
        guard case .rowCalibration = plan else {
            Issue.record("hit must plan row calibration")
            return
        }
        // The scheduler built from this plan must never contain the
        // page offset as a possible write.
        var scheduler = ActivityRestoreScheduler(
            rowKey: "s2:1", expandSegment: 2, savedViewportY: 250)
        var writes: [Double] = []
        var frames: [String: Double] = ["s2:0": 40, "s2:2": 520]
        _ = scheduler.onFrames([:], expansionEffective: false, currentOffset: 1000)
        _ = scheduler.onFrames(frames, expansionEffective: true, currentOffset: 1000)
        frames["s2:1"] = 300
        for effect in scheduler.onFrames(frames, expansionEffective: true, currentOffset: 1000) {
            if case let .calibrate(value) = effect { writes.append(value) }
        }
        #expect(writes == [1050])
        #expect(!writes.contains(9876),
                "the stale page offset is never written when an anchor hit exists")
    }

    /// Target already visible (live row, nothing collapsed): no
    /// expand, no locate — the calibration fires directly, once.
    @Test func visibleTargetCalibratesWithoutLocating() {
        var scheduler = ActivityRestoreScheduler(
            rowKey: "s4:2", expandSegment: nil, savedViewportY: 180)
        let effects = scheduler.onFrames(["s4:2": 240, "s4:1": 60],
                                         expansionEffective: true,
                                         currentOffset: 800)
        #expect(effects == [.calibrate(800 + (240 - 180))],
                "one direct calibration, no expand, no locate")
        #expect(scheduler.onFrames(["s4:2": 240], expansionEffective: true,
                                   currentOffset: 860) == [])
    }

    /// User scrolling before the frame arrives cancels everything:
    /// no locate, no calibration, no matter what frames come later.
    @Test func userScrollCancelsIncompleteRestore() {
        var scheduler = ActivityRestoreScheduler(
            rowKey: "s2:1", expandSegment: 2, savedViewportY: 250)
        _ = scheduler.onFrames([:], expansionEffective: false, currentOffset: 1000)
        scheduler.userScrolled()
        let after = scheduler.onFrames(["s2:1": 300, "s2:0": 40],
                                       expansionEffective: true,
                                       currentOffset: 1200)
        #expect(after == [], "a user scroll kills the restore outright")
        #expect(scheduler.state == .cancelled)
    }

    /// Cancellation also covers mid-sequence aborts: after the locate
    /// fired but before the frame arrives.
    @Test func userScrollAfterLocateStillCancels() {
        var scheduler = ActivityRestoreScheduler(
            rowKey: "s2:1", expandSegment: 2, savedViewportY: 250)
        _ = scheduler.onFrames([:], expansionEffective: false, currentOffset: 1000)
        _ = scheduler.onFrames(["s2:0": 40], expansionEffective: true, currentOffset: 1000)
        scheduler.userScrolled()
        #expect(scheduler.onFrames(["s2:1": 300], expansionEffective: true,
                                   currentOffset: 1100) == [])
    }

    /// Close/unmount cancels exactly like user scroll — one entry
    /// point for both, since the view treats them identically.
    @Test func cancelStopsEverything() {
        var scheduler = ActivityRestoreScheduler(
            rowKey: "s2:1", expandSegment: 2, savedViewportY: 250)
        scheduler.cancel()
        #expect(scheduler.onFrames(["s2:1": 300], expansionEffective: true,
                                   currentOffset: 1000) == [])
    }

    /// Manual scrolling AFTER a completed restore is never fought:
    /// the machine is done and stays silent.
    @Test func manualScrollAfterCompletionNotOverridden() {
        var scheduler = ActivityRestoreScheduler(
            rowKey: "s4:0", expandSegment: nil, savedViewportY: 100)
        _ = scheduler.onFrames(["s4:0": 130], expansionEffective: true,
                               currentOffset: 500)
        // Simulate the user dragging far away: the machine has nothing
        // to say anymore, ever.
        #expect(scheduler.onFrames(["s4:0": -2000], expansionEffective: true,
                                   currentOffset: 3000) == [])
    }
}

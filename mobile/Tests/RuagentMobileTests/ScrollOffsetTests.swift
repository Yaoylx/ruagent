import Foundation
import RuagentCore
import Testing
@testable import RuagentMobile

#if canImport(AppKit)
import AppKit
#endif

/// ③ submit-review: the fullscreen pages must save and restore the
/// EXACT scroll offset — mid-block included — never `scrollTo` the
/// block top dressed up as restoration. The pure machine is verified
/// directly; the platform bridge is verified against a REAL scroll
/// view with real content insets.

@Suite("scroll offset machine (③)")
struct ScrollOffsetMachineTests {

    /// A mid-block offset survives the save/restore round trip as a
    /// NUMBER — this is what `scrollTo(blockTop)` can never express.
    @Test func midBlockOffsetRoundTripsExactly() {
        var memory = WorkerPageMemory()
        ScrollRestore.capture(into: &memory, rawOffset: 1733.5,
                              maxOffset: 3200)
        #expect(memory.offsetY == 1733.5)
        let target = ScrollRestore.restoreTarget(from: memory, maxOffset: 3200)
        #expect(target == 1733.5, "the exact pixel is the restore target")
    }

    /// Content that shrank between visits clamps to the new maximum
    /// instead of aiming off-document; growth never disturbs the
    /// saved position.
    @Test func restoreClampsToShrunkenContent() {
        var memory = WorkerPageMemory()
        ScrollRestore.capture(into: &memory, rawOffset: 2000, maxOffset: 3200)
        #expect(ScrollRestore.restoreTarget(from: memory, maxOffset: 900) == 900)
        #expect(ScrollRestore.restoreTarget(from: memory, maxOffset: 5000) == 2000,
                "growth above or below never moves the saved position")
    }

    /// Negative overscroll and beyond-end drifts never persist.
    @Test func captureClampsIntoDocument() {
        var memory = WorkerPageMemory()
        ScrollRestore.capture(into: &memory, rawOffset: -40, maxOffset: 3200)
        #expect(memory.offsetY == 0)
        ScrollRestore.capture(into: &memory, rawOffset: 99999, maxOffset: 3200)
        #expect(memory.offsetY == 3200)
    }
}

#if canImport(AppKit)
@Suite("scroll offset platform bridge — real NSScrollView (③)")
struct ScrollOffsetBridgeTests {

    /// The SAME bridge code the fullscreen uses, driven against a real
    /// AppKit scroll view with a tall document: write a mid-document
    /// offset, read it back — proof the read/write pair is exact, not
    /// a block-top approximation.
    @Test func realScrollViewWriteThenReadIsExact() {
        let scrollView = NSScrollView(frame: NSRect(x: 0, y: 0, width: 300, height: 400))
        let document = NSView(frame: NSRect(x: 0, y: 0, width: 300, height: 4000))
        scrollView.documentView = document
        scrollView.hasVerticalScroller = true
        scrollView.layout()

        ScrollOffsetBridge.write(offset: 1733.5, to: scrollView)
        let readBack = ScrollOffsetBridge.read(from: scrollView)
        #expect(abs(readBack - 1733.5) < 0.5,
                "exact pixel round trip, got \(readBack)")

        ScrollOffsetBridge.write(offset: 0, to: scrollView)
        #expect(abs(ScrollOffsetBridge.read(from: scrollView)) < 0.5)
    }

    /// The max-offset calculation the machine consumes is the real
    /// document extent minus the viewport — measured, not guessed.
    @Test func maxOffsetMatchesDocumentGeometry() {
        let scrollView = NSScrollView(frame: NSRect(x: 0, y: 0, width: 300, height: 400))
        scrollView.documentView = NSView(frame: NSRect(x: 0, y: 0, width: 300, height: 4000))
        scrollView.layout()
        #expect(abs(ScrollOffsetBridge.maxOffset(of: scrollView) - 3600) < 1.0)
    }
}
#endif

// MARK: round-4 restore controller (③)

@Suite("scroll restore controller (③)")
struct ScrollRestoreControllerTests {

    /// The exact counterexample: the FIRST layout reports maxOffset = 0
    /// (document not laid out yet) — writing 1733.5 clamps to 0, and a
    /// naive read-back "confirms" success at the top of the document.
    /// The controller must keep the original target pending until the
    /// scroll range genuinely reaches it.
    @Test func zeroRangeNeverConfirmsTheTarget() {
        var controller = ScrollRestoreController(target: 1733.5)
        // First layout: empty range.
        let first = controller.onLayout(maxOffset: 0)
        #expect(controller.state == .pending, "still pending — 0 is not 1733.5")
        if case let .write(offset)? = first {
            #expect(offset <= 0, "an early write can only scroll within the real range")
        }
        // The user-visible trap: reading back after that write gives 0,
        // and 0 must never satisfy the 1733.5 target.
        controller.confirmOffset(0)
        #expect(controller.state == .pending,
                "a clamped write-back never counts as restored")
        // Content grows: 500, then enough.
        _ = controller.onLayout(maxOffset: 500)
        #expect(controller.state == .pending)
        let grown = controller.onLayout(maxOffset: 3200)
        if case let .write(offset)? = grown {
            #expect(offset == 1733.5, "once the range reaches it, the EXACT target is written")
        } else {
            Issue.record("no write issued once the range sufficed")
        }
        controller.confirmOffset(1733.5)
        #expect(controller.state == .applied)
    }

    /// A target inside an already-sufficient range applies once and
    /// never writes again.
    @Test func reachableTargetAppliesOnce() {
        var controller = ScrollRestoreController(target: 640)
        _ = controller.onLayout(maxOffset: 3200)
        controller.confirmOffset(640)
        #expect(controller.state == .applied)
        #expect(controller.onLayout(maxOffset: 3200) == .none)
    }
}

// MARK: round-4 activity anchor resolution (④)

@Suite("activity anchor resolution (④)")
struct ActivityAnchorResolutionTests {

    private func segment(_ streamId: Int, _ id: Int, text: String) -> WorkerActivitySegment {
        WorkerActivitySegment(id: id, streamId: streamId, kind: .reconnect,
                              entries: [.text(text: text)])
    }

    /// Three segments, SAME row indices, different text: the anchor
    /// resolves by stream identity — never by index, never by the
    /// numeric page offset. `s2:0` is the middle segment's first row.
    @Test func anchorResolvesByStreamIdentityNotIndex() {
        let segments = [segment(1, 1, text: "第一段文字"),
                        segment(2, 2, text: "第二段完全不同"),
                        segment(3, 3, text: "第三段又不同")]
        let resolved = WorkerActivityPageResolve.anchor(
            "s2:0", closedSegments: segments, openStreamId: 4, openRows: 2)
        guard case let .closedRow(segmentId, row)? = resolved else {
            Issue.record("anchor did not resolve into the closed segments")
            return
        }
        #expect(segmentId == 2, "the stream-2 segment — not whichever segment sits at index 0")
        #expect(row == 0)
        #expect(segments[1].entries[row] == .text(text: "第二段完全不同"),
                "the resolution names the original text's row")
    }

    /// Open-stream anchors resolve into the live rows; unknown streams
    /// are honestly missing (the round they belonged to is gone).
    @Test func openAndMissingAnchors() {
        let segments = [WorkerActivitySegment(id: 1, streamId: 1, kind: .reconnect,
                                              entries: [.text(text: "x")])]
        #expect(WorkerActivityPageResolve.anchor(
            "s9:3", closedSegments: segments, openStreamId: 9, openRows: 5)
            == .openRow(index: 3))
        #expect(WorkerActivityPageResolve.anchor(
            "s9:7", closedSegments: segments, openStreamId: 9, openRows: 5) == nil,
            "beyond the live rows is nothing")
        #expect(WorkerActivityPageResolve.anchor(
            "s77:0", closedSegments: segments, openStreamId: 9, openRows: 5) == nil,
            "a retired stream that never closed here is honestly missing")
    }
}

// MARK: round-4 result merge (⑤)

@Suite("terminal result merge (⑤)")
struct ResultMergeTests {

    private func result(status: String, summary: String,
                        issues: [String] = [], files: [String]? = nil) throws -> Wire.WorkResult {
        var fields = """
        "taskId":"t","status":"\(status)","summary":"\(summary)","sessionId":"s"
        """
        fields += ",\"remainingIssues\":[\(issues.map { "\"\($0)\"" }.joined(separator: ","))]"
        if let files {
            fields += ",\"changedFiles\":[\(files.map { "\"\($0)\"" }.joined(separator: ","))]"
        }
        return try JSONDecoder().decode(Wire.WorkResult.self,
                                        from: Data("{\(fields)}".utf8))
    }

    /// ⑤ The live terminal result carries a warning the backend added
    /// AFTER persisting the record: a successful worker/get must not
    /// overwrite it away. The merge keeps every issue from both sides,
    /// in order, without duplicates.
    @Test func liveWarningsSurviveSuccessfulGet() throws {
        let live = try result(status: "needsReview", summary: "直播版正文",
                              issues: ["后台落盘后追加的警告"])
        let record = try result(status: "needsReview", summary: "落盘版正文",
                                issues: ["落盘时的问题"])
        let merged = WorkerFullscreenOverlay.mergedResult(record: record, live: live)
        #expect(merged?.remainingIssues == ["落盘时的问题", "后台落盘后追加的警告"],
                "both sides' issues survive in order, got \(merged?.remainingIssues ?? [])")
    }

    /// Two genuinely different terminal contents: the record's fields
    /// lead (it is the durable truth), live fills what the record
    /// lacks — nothing is dropped, nothing duplicated.
    @Test func differingSidesMergeWithoutLossOrDuplication() throws {
        let live = try result(status: "completed", summary: "直播摘要",
                              issues: ["共同问题", "只有直播有"], files: ["live-only.swift"])
        let record = try result(status: "completed", summary: "落盘摘要",
                                issues: ["共同问题"], files: ["record-a.rs", "record-b.rs"])
        let merged = WorkerFullscreenOverlay.mergedResult(record: record, live: live)
        #expect(merged?.summary == "落盘摘要", "the durable record leads")
        #expect(merged?.changedFiles == ["record-a.rs", "record-b.rs"],
                "the record's file list is the authoritative one")
        #expect(merged?.remainingIssues == ["共同问题", "只有直播有"],
                "shared issues never duplicate; live-only issues survive")
        // A record that lacks files entirely inherits the live list.
        let bareRecord = try result(status: "completed", summary: "落盘摘要")
        let merged2 = WorkerFullscreenOverlay.mergedResult(record: bareRecord, live: live)
        #expect(merged2?.changedFiles == ["live-only.swift"])
        // No record at all: the live result IS the result.
        #expect(WorkerFullscreenOverlay.mergedResult(record: nil, live: live)?.summary == "直播摘要")
    }
}

// MARK: round-5 controller semantics (③)

@Suite("restore controller round-5 (③)")
struct ScrollRestoreControllerRound5Tests {

    /// Data-ready is NOT layout-complete: even when the content is
    /// fully known (data cached), a target beyond the CURRENT range
    /// stays pending — no unreachable verdict, no assumption of
    /// completion. The machine has no contentComplete input at all.
    @Test func targetBeyondRangeStaysPendingForeverWithoutUserInput() {
        var controller = ScrollRestoreController(target: 1733.5)
        // Repeated layouts at a short range — as many as they come:
        // the machine never gives up on its own.
        for _ in 0..<20 {
            _ = controller.onLayout(maxOffset: 500)
        }
        #expect(controller.state == .pending,
                "no unreachable verdict from repetition — growth facts alone decide")
    }

    /// Active user scrolling aborts the restore: after the user takes
    /// over, later layouts never write again — even when the range
    /// finally suffices.
    @Test func userScrollAbortsRestore() {
        var controller = ScrollRestoreController(target: 1733.5)
        _ = controller.onLayout(maxOffset: 500)
        controller.userScrolled()
        #expect(controller.state == .aborted)
        #expect(controller.onLayout(maxOffset: 4000) == .none,
                "no writes after the user took over")
    }

    /// ③ The REAL production control flow against a REAL scroll view:
    /// range grows 0 → 3200 while the machine's outputs are written
    /// into it and the read-backs fed back — the final write is
    /// exactly 1733.5 and the machine applies. Data is "ready" the
    /// whole time (nothing about content completeness is consulted).
    #if canImport(AppKit)
    @Test func realScrollViewGrowingRangeAppliesExactTarget() {
        let scrollView = NSScrollView(frame: NSRect(x: 0, y: 0, width: 300, height: 400))
        let document = NSView(frame: NSRect(x: 0, y: 0, width: 300, height: 1))
        scrollView.documentView = document
        scrollView.layout()

        var controller = ScrollRestoreController(target: 1733.5)
        var writes: [Double] = []
        // The production loop: layout reports the REAL range, the
        // machine decides, the bridge writes, the read-back confirms.
        func layoutPass() {
            scrollView.layout()
            if let effect = controller.onLayout(
                maxOffset: ScrollOffsetBridge.maxOffset(of: scrollView)),
               case let .write(offset) = effect {
                writes.append(offset)
                ScrollOffsetBridge.write(offset: offset, to: scrollView)
                scrollView.layout()
                controller.confirmOffset(ScrollOffsetBridge.read(from: scrollView))
            }
        }
        // Growth: 1pt → 800 → 2000 → 4000 of document height
        // (viewport 400 → ranges 0 → 400 → 1600 → 3600).
        for height in [1.0, 800.0, 2000.0, 4000.0] {
            document.frame = NSRect(x: 0, y: 0, width: 300, height: height)
            layoutPass()
        }
        // Range 3600 ≥ 1733.5 by now — the exact write must have
        // happened and confirmed.
        #expect(writes.contains(1733.5),
                "the exact target was written once the real range reached it, writes: \(writes)")
        #expect(controller.state == .applied)
        #expect(abs(ScrollOffsetBridge.read(from: scrollView) - 1733.5) < 1.0,
                "the scroll view really sits at the target")
        // And the ZERO-range phase never wrote anything pretending to
        // be the target: the first write can only be within range 0.
        if let first = writes.first {
            #expect(first == 0, "at range 0 the only honest write is 0, got \(first)")
        }
    }
    #endif
}

// MARK: round-5 activity single-writer restore (②)

@Suite("activity restore single writer (②)")
struct ActivityRestorePlannerTests {

    /// The planner decides EXACTLY ONE positioning mechanism: a hit
    /// anchor means the row-calibration path owns the write and the
    /// page-offset controller is never even constructed; a miss falls
    /// back to the page offset. Three segments, different heights,
    /// same row indices, different text — the hit is by identity.
    @Test func hitAnchorOwnsTheOnlyWrite() {
        let segments = [
            WorkerActivitySegment(id: 1, streamId: 1, kind: .reconnect,
                                  entries: [.text(text: String(repeating: "甲", count: 400))]),
            WorkerActivitySegment(id: 2, streamId: 2, kind: .reconnect,
                                  entries: [.text(text: String(repeating: "乙", count: 900)),
                                            .text(text: "目标行原文")]),
            WorkerActivitySegment(id: 3, streamId: 3, kind: .reconnect,
                                  entries: [.text(text: String(repeating: "丙", count: 200))]),
        ]
        let memory = WorkerPageMemory(anchorKey: "s2:1", offsetY: 1400,
                                      rowViewportY: 120, following: false)
        let plan = WorkerActivityPageResolve.restorePlan(
            memory: memory, closedSegments: segments,
            openStreamId: 4, openRows: 0)
        guard case let .rowCalibration(expandSegment: segmentId, rowKey: key, savedViewportY: savedY) = plan else {
            Issue.record("a hit anchor must plan the row-calibration path, got \(plan)")
            return
        }
        #expect(segmentId == 2, "only the owning segment expands")
        #expect(key == "s2:1")
        #expect(savedY == 120)
        #expect(segments[1].entries[1] == .text(text: "目标行原文"),
                "the planned row really is the original text — not whatever shares its index")
    }

    /// No hit (retired stream, missing anchor): the page offset is the
    /// only fallback — exactly one writer in that case too.
    @Test func missFallsBackToPageOffsetAlone() {
        let memory = WorkerPageMemory(anchorKey: "s77:0", offsetY: 1400,
                                      rowViewportY: nil, following: false)
        let plan = WorkerActivityPageResolve.restorePlan(
            memory: memory, closedSegments: [], openStreamId: 4, openRows: 0)
        #expect(plan == .pageOffset(target: 1400))
        let noAnchor = WorkerActivityPageResolve.restorePlan(
            memory: WorkerPageMemory(offsetY: 640, following: false),
            closedSegments: [], openStreamId: 4, openRows: 0)
        #expect(noAnchor == .pageOffset(target: 640))
        #expect(WorkerActivityPageResolve.restorePlan(
            memory: WorkerPageMemory(following: true),
            closedSegments: [], openStreamId: 4, openRows: 0) == .none,
            "a following reader needs no positioning at all")
    }

    /// The calibration write itself: frames are measured in the
    /// scroll view's own space (viewport-relative), so the row's
    /// document position is frameMinY + currentOffset. One write puts
    /// the row exactly at its saved screen position:
    /// offset' = frameMinY + currentOffset − savedViewportY.
    @Test func calibrationWriteLandsRowAtSavedViewportPosition() {
        // Row currently visible at viewport y=300 while offset=1000:
        // document position 1300. Saved screen position was y=120.
        let write = WorkerActivityPageResolve.calibrationWrite(
            currentOffset: 1000, rowFrameMinY: 300, savedRowViewportY: 120)
        #expect(write == 1180)
        // Verify the invariant: after writing, row screen position is
        // exactly the saved one (document position 1300 − new offset).
        if let write {
            #expect(1300 - write == 120, "the row lands exactly where it was")
        }
    }
}
